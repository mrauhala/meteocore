//! Whether an HTML page runs under the policy it was sent with (#1608), for
//! the tests of every crate that renders one. Included with `#[path]`.
use axum::http::{header, HeaderMap};

/// The sources of `csp`'s `name` directive.
fn sources<'a>(csp: &'a str, name: &str) -> Vec<&'a str> {
    csp.split(';')
        .find_map(|directive| {
            let mut words = directive.split_whitespace();
            (words.next() == Some(name)).then(|| words.collect())
        })
        .unwrap_or_else(|| panic!("no {name}: {csp}"))
}

/// Every start tag `<name …>` of `html`, with the text after it.
fn tags<'a>(html: &'a str, name: &str) -> Vec<(&'a str, &'a str)> {
    let open = format!("<{name}");
    html.split(open.as_str())
        .skip(1)
        .filter(|rest| rest.starts_with([' ', '>']))
        .map(|rest| rest.split_once('>').expect("an unclosed tag"))
        .collect()
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    tag.split_once(&format!(" {name}=\""))?.1.split('"').next()
}

/// A workbench page: the policy refuses framing and inline code, each inline
/// script's hash is listed, and every script, stylesheet, image and form
/// target is of a listed origin. No inline style or event handler, which the
/// policy would block.
pub fn assert_page_runs_under_its_policy(uri: &str, headers: &HeaderMap, html: &str) {
    let csp = headers
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap_or_else(|| panic!("{uri}: no policy"))
        .to_str()
        .unwrap();
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{uri}");
    assert_eq!(sources(csp, "default-src"), ["'none'"], "{uri}");
    assert_eq!(sources(csp, "frame-ancestors"), ["'none'"], "{uri}");
    assert_eq!(sources(csp, "base-uri"), ["'none'"], "{uri}");
    assert!(!csp.contains("'unsafe-"), "{uri}: {csp}");

    let admits = |directive: &str, url: &str| {
        let listed = sources(csp, directive);
        let ok = if url.starts_with("data:") {
            listed.contains(&"data:")
        } else if url.contains("://") {
            listed
                .iter()
                .any(|origin| url.strip_prefix(origin).is_some_and(|p| p.starts_with('/')))
        } else {
            listed.contains(&"'self'")
        };
        assert!(ok, "{uri}: {directive} {listed:?} blocks {url}");
    };
    let mut inline = 0;
    for (tag, rest) in tags(html, "script") {
        match attribute(tag, "src") {
            Some(src) => admits("script-src", src),
            None => {
                let script = rest.split("</script>").next().unwrap();
                let hash = api_common::csp::script_hash(script);
                assert!(
                    sources(csp, "script-src").contains(&hash.as_str()),
                    "{uri}: blocked inline script {script}"
                );
                inline += 1;
            }
        }
    }
    assert_eq!(inline, 1, "{uri}: the theme's is the one inline script");
    for (tag, _) in tags(html, "link") {
        match attribute(tag, "rel") {
            Some("stylesheet") => admits("style-src", attribute(tag, "href").unwrap()),
            Some("icon") => admits("img-src", attribute(tag, "href").unwrap()),
            _ => {}
        }
    }
    for (tag, _) in tags(html, "img") {
        admits("img-src", attribute(tag, "src").unwrap());
    }
    for (tag, _) in tags(html, "form") {
        if let Some(action) = attribute(tag, "action") {
            admits("form-action", action);
        }
    }
    assert!(tags(html, "style").is_empty(), "{uri}: an inline <style>");
    // Page text escapes its quotes, so ` name="` is an attribute.
    for (at, _) in html.match_indices("=\"") {
        let name = html[..at]
            .rsplit([' ', '\n', '<', '>', '"'])
            .next()
            .unwrap();
        assert!(
            name != "style" && !name.starts_with("on"),
            "{uri}: a blocked {name} attribute"
        );
    }
}
