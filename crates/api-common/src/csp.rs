//! The Content-Security-Policy of the server's HTML (#1608).
//!
//! [`Policy`] is the one builder of a policy: every page's starts closed and
//! names what it loads. [`html_pages`] gives the workbench's policy to every
//! HTML answer that carries none, so a new page has one without asking.
//!
//! The pages build their markup with one escape function and run no request
//! data. The policy is the second line: a value that did get through unescaped
//! could not run, load or send anything.
use std::sync::LazyLock;

use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::middleware::{from_fn, Next};
use axum::response::Response;
use axum::Router;
use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::workbench;

/// A policy under construction: everything is refused until [`Self::allow`]
/// lists what a page needs.
#[derive(Clone, Debug)]
pub struct Policy(Vec<(&'static str, String)>);

impl Default for Policy {
    fn default() -> Self {
        Self::new()
    }
}

impl Policy {
    /// Nothing loads, no form submits, no `<base>` applies and no page may
    /// frame this one. `default-src` does not cover the last three, so they
    /// are named.
    pub fn new() -> Self {
        Self(vec![
            ("default-src", "'none'".into()),
            ("base-uri", "'none'".into()),
            ("form-action", "'none'".into()),
            ("frame-ancestors", "'none'".into()),
        ])
    }

    /// `directive` with exactly `sources`, in place of what it held.
    pub fn allow(mut self, directive: &'static str, sources: &[&str]) -> Self {
        let sources = sources.join(" ");
        match self.0.iter_mut().find(|(name, _)| *name == directive) {
            Some((_, held)) => *held = sources,
            None => self.0.push((directive, sources)),
        }
        self
    }

    /// Without `directive`: `frame-ancestors` for an answer other sites may
    /// embed.
    pub fn without(mut self, directive: &str) -> Self {
        self.0.retain(|(name, _)| *name != directive);
        self
    }

    /// The header's value.
    ///
    /// # Panics
    /// For a source that is not visible ASCII: a programming error. A source
    /// taken from a request or the configuration goes through [`origin_of`].
    pub fn header_value(&self) -> HeaderValue {
        let text: Vec<String> = self
            .0
            .iter()
            .map(|(name, sources)| format!("{name} {sources}"))
            .collect();
        HeaderValue::from_str(&text.join("; ")).expect("CSP sources are visible ASCII")
    }
}

/// The source that admits one inline script: `'sha256-…'` of the text between
/// its tags. Never `'unsafe-inline'`.
pub fn script_hash(script: &str) -> String {
    let digest = Sha256::digest(script.as_bytes());
    format!(
        "'sha256-{}'",
        base64::engine::general_purpose::STANDARD.encode(digest)
    )
}

/// The origin of an external base URL as a CSP source, `https://host[:port]`.
/// `None` for a base that is not http(s), and for a host CSP's grammar has no
/// form for (an IPv6 literal) or that would break out of the directive.
fn origin_of(base: &str) -> Option<&str> {
    let start = ["https://", "http://"]
        .into_iter()
        .find(|scheme| base.starts_with(scheme))?
        .len();
    let end = base[start..]
        .find(['/', '?', '#'])
        .map_or(base.len(), |at| start + at);
    let host = &base[start..end];
    (!host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':')))
    .then_some(&base[..end])
}

/// The workbench pages' policy, for links built from `base`.
///
/// - Scripts, styles, images, requests and forms are this server's own. Its
///   links are absolute, built from the external base URL, and that may name
///   another origin than the one the browser used (`base_url` set, the page
///   opened at `localhost`), so the base's origin is listed beside `'self'`.
/// - The one inline script, the theme's, runs by its hash.
/// - MapLibre starts its worker from a `blob:` URL and draws its controls'
///   icons, as the pages do theirs, from `data:` URLs.
fn workbench_policy(base: &str) -> Policy {
    static THEME_HASH: LazyLock<String> = LazyLock::new(|| script_hash(workbench::THEME));
    let mut own = vec!["'self'"];
    own.extend(origin_of(base));
    let own = own.join(" ");
    Policy::new()
        .allow("script-src", &[&own, &THEME_HASH])
        .allow("style-src", &[&own])
        .allow("img-src", &[&own, "data:", "blob:"])
        .allow("connect-src", &[&own])
        .allow("worker-src", &["blob:"])
        .allow("form-action", &[&own])
}

/// `router` with a policy and `nosniff` on every HTML answer: the workbench's
/// for one that names none, its own for one that does (the 3D Tiles viewer,
/// `/preview`, Swagger UI, a WMS feature info). `base_url` resolves a
/// request's external base URL, as the pages' links do.
///
/// A 304 has no media type and gets neither: the browser keeps the header it
/// stored with the page.
pub fn html_pages<B>(router: Router, base_url: B) -> Router
where
    B: Fn(&HeaderMap) -> String + Clone + Send + Sync + 'static,
{
    router.layer(from_fn(move |request: Request, next: Next| {
        let base = base_url(request.headers());
        async move {
            let mut response = next.run(request).await;
            protect(&mut response, &base);
            response
        }
    }))
}

fn protect(response: &mut Response, base: &str) {
    let headers = response.headers_mut();
    let html = headers
        .get(header::CONTENT_TYPE)
        .and_then(|media| media.to_str().ok())
        .and_then(|media| media.split(';').next())
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("text/html"));
    if !html {
        return;
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            workbench_policy(base).header_value(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::response::{Html, IntoResponse};
    use axum::routing::get;
    use tower::ServiceExt;

    /// The hash is the one browsers compute: the CSP specification's own
    /// example (CSP 3, 8.3).
    #[test]
    fn script_hash_matches_the_specification() {
        assert_eq!(
            script_hash("alert('Hello, world.');"),
            "'sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng='"
        );
    }

    #[test]
    fn a_policy_is_closed_until_it_allows() {
        let text = |p: Policy| p.header_value().to_str().unwrap().to_owned();
        assert_eq!(
            text(Policy::new()),
            "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
        );
        assert_eq!(
            text(
                Policy::new()
                    .allow("form-action", &["'self'"])
                    .allow("img-src", &["'self'", "data:"])
                    .without("frame-ancestors")
            ),
            "default-src 'none'; base-uri 'none'; form-action 'self'; img-src 'self' data:"
        );
    }

    /// Only a plain http(s) origin becomes a source; nothing in a base URL
    /// can end the directive or the header.
    #[test]
    fn only_a_plain_origin_becomes_a_source() {
        for (base, origin) in [
            (
                "https://api.example.org/open",
                Some("https://api.example.org"),
            ),
            ("http://127.0.0.1:8000", Some("http://127.0.0.1:8000")),
            ("https://x?y", Some("https://x")),
            ("http://[::1]:8000", None),
            ("https://x;script-src *", None),
            ("https://x *", None),
            ("https://*", None),
            ("https://", None),
            ("/base", None),
            ("", None),
        ] {
            assert_eq!(origin_of(base), origin, "{base}");
        }
    }

    #[tokio::test]
    async fn html_answers_get_a_policy_and_others_none() {
        let app = html_pages(
            Router::new()
                .route("/page", get(|| async { Html("x") }))
                .route("/json", get(|| async { axum::Json(1) }))
                .route(
                    "/own",
                    get(|| async {
                        ([(header::CONTENT_SECURITY_POLICY, "own")], Html("x")).into_response()
                    }),
                ),
            |_| "https://api.example.org/open".into(),
        );
        let fetch = |uri: &'static str| {
            let app = app.clone();
            async move {
                let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
                app.oneshot(request).await.unwrap().headers().clone()
            }
        };
        let page = fetch("/page").await;
        assert_eq!(page["x-content-type-options"], "nosniff");
        let csp = page["content-security-policy"].to_str().unwrap();
        assert!(csp.starts_with("default-src 'none'; base-uri 'none'; form-action 'self' https://api.example.org; frame-ancestors 'none'; script-src 'self' https://api.example.org 'sha256-"), "{csp}");
        assert!(!csp.contains("unsafe"), "{csp}");
        let own = fetch("/own").await;
        assert_eq!(own["content-security-policy"], "own");
        assert_eq!(own["x-content-type-options"], "nosniff");
        let json = fetch("/json").await;
        assert!(json.get("content-security-policy").is_none());
        assert!(json.get("x-content-type-options").is_none());
    }
}
