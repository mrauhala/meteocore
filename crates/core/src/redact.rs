//! Source locations as they may appear in logs and errors (#1609): a
//! configured `data_path`, `endpoint` or feed URL can carry credentials in
//! its userinfo and a signature or token in its query string.
//!
//! [`url`] shows one location, [`text`] a message that may quote some,
//! [`error_chain`] an error with its causes, [`toml_error`] a TOML error. A configured location is a [`SourceUrl`],
//! whose `Debug` is redacted, so a struct holding one can derive its own.

/// `location` without userinfo, query or fragment: a URL's scheme, host,
/// port and path. A local path stays as it is, except that everything from
/// a `?` is dropped, since `host/path?signature` is accepted as an endpoint
/// without a scheme.
///
/// A URL whose authority does not parse, such as one with an unescaped `/`
/// in its password, is `scheme://<redacted>`: where its secret ends is
/// unknown.
pub fn url(location: &str) -> String {
    let Some((scheme, rest)) = location.split_once("://") else {
        let path = location.split('?').next().unwrap_or_default();
        // `key:secret@host[/path]`; any other `@` belongs to a file name.
        let first = path.split('/').next().unwrap_or_default();
        return match first.rfind('@') {
            Some(at) if first[..at].contains(':') => path[at + 1..].to_string(),
            _ => path.to_string(),
        };
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit('@').next().unwrap_or_default();
    // Past an IPv6 literal's bracket, a colon starts the port.
    let port = host[host.rfind(']').map_or(0, |i| i + 1)..].split_once(':');
    if port.is_some_and(|(_, port)| !port.bytes().all(|b| b.is_ascii_digit())) {
        return format!("{scheme}://<redacted>");
    }
    format!("{scheme}://{host}{path}")
}

/// `message` with every URL in it shown as [`url`] shows it: for an error
/// that names the URL it failed on, such as object_store's.
///
/// A URL ends at whitespace, a backtick, an angle bracket or a double quote.
/// Punctuation after it is kept, since it is usually the sentence's.
pub fn text(message: &str) -> String {
    let scheme_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let ends = |c: char| c.is_whitespace() || matches!(c, '`' | '"' | '<' | '>');
    let mut shown = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(at) = rest.find("://") {
        let start = rest[..at].trim_end_matches(scheme_char).len();
        let after = at + "://".len();
        let end = rest[after..].find(ends).map_or(rest.len(), |i| after + i);
        let location = &rest[start..end];
        let bare = location.trim_end_matches([')', ']', '}', ',', '.', ';', ':', '\'']);
        // `://` alone, or an IPv6 host's own bracket.
        let bare = match bare.len() < after - start || bare.contains("://[") {
            true => location,
            false => bare,
        };
        shown.push_str(&rest[..start]);
        shown.push_str(&url(bare));
        shown.push_str(&location[bare.len()..]);
        rest = &rest[end..];
    }
    shown.push_str(rest);
    shown
}

/// `error` with every cause down its `source()` chain, joined by `: `, and
/// their URLs shown as [`text`] shows them. For an error whose `Display`
/// leaves its cause out: reqwest's says `error sending request`, and only its
/// sources say whether DNS, the connection or TLS failed (#16). A cause the
/// text already holds is not repeated.
///
/// For logs and an error's internal detail, never for a client's answer. An
/// error that has a secret elsewhere than in a URL shows it.
pub fn error_chain(error: &dyn std::error::Error) -> String {
    let mut shown = error.to_string();
    let mut next = error.source();
    while let Some(cause) = next {
        let cause_text = cause.to_string();
        if !shown.contains(&cause_text) {
            shown.push_str(": ");
            shown.push_str(&cause_text);
        }
        next = cause.source();
    }
    text(&shown)
}

/// A configured location: a URL, or a path where a setting takes either. It
/// reads as the `str` it holds, secrets included; its `Debug` is [`url`]'s
/// form, so a struct with one can derive `Debug`.
///
/// There is no `Display`, on purpose: a message must choose [`url`], and a
/// request needs the value itself ([`SourceUrl::as_str`]).
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Deserialize)]
#[serde(transparent)]
pub struct SourceUrl(pub(crate) String);

impl SourceUrl {
    /// The location as configured, with any secret in it.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The location as configured, with any secret in it.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for SourceUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        url(&self.0).fmt(f)
    }
}

impl std::ops::Deref for SourceUrl {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for SourceUrl {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for SourceUrl {
    fn from(location: String) -> Self {
        Self(location)
    }
}

impl From<&str> for SourceUrl {
    fn from(location: &str) -> Self {
        Self(location.to_string())
    }
}

impl From<std::borrow::Cow<'_, str>> for SourceUrl {
    fn from(location: std::borrow::Cow<'_, str>) -> Self {
        Self(location.into_owned())
    }
}

impl PartialEq<str> for SourceUrl {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for SourceUrl {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// `error`, from parsing `source`, without the line it failed on: its
/// position, the table and key there, and what is wrong. toml's own message
/// quotes the line, which can hold a secret (#1609).
///
/// The value a type error names is shown, a URL as [`url`] shows it, unless
/// its key is one that holds a secret.
pub fn toml_error(source: &str, error: &toml::de::Error) -> String {
    let message = error.message();
    let Some(span) = error.span() else {
        // toml's `Display` without a span is its message and key path.
        return text(error.to_string().trim_end());
    };
    let at = (0..=span.start.min(source.len()))
        .rev()
        .find(|&i| source.is_char_boundary(i))
        .unwrap_or_default();
    let before = &source[..at];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let line = source[line_start..].lines().next().unwrap_or_default();
    let key = toml_key(line);
    let table = source[..line_start]
        .lines()
        .rev()
        .find_map(toml_header)
        .filter(|_| toml_header(line).is_none());
    let place = match (table, key) {
        (Some(table), Some(key)) => format!(", `{key}` in {table}"),
        (Some(table), None) => format!(", in {table}"),
        (None, Some(key)) => format!(", `{key}`"),
        (None, None) => String::new(),
    };
    // The key is read off the line, so an error in a line without one, or in
    // an inline table, looks at the whole line for a secret's name.
    let value = source.get(span).unwrap_or_default();
    let secret = names_a_secret(line);
    format!(
        "line {}, column {}{place}: {}",
        before.matches('\n').count() + 1,
        source[line_start..at].chars().count() + 1,
        toml_message(message, value, secret)
    )
}

/// The key a line of TOML sets, if it is a plain one: the text before the
/// `=` of a line that is no `key = value` can be part of a secret.
fn toml_key(line: &str) -> Option<&str> {
    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.';
    let value = value.trim();
    (!key.is_empty() && key.chars().all(plain) && !value.is_empty() && !value.starts_with('='))
        .then_some(key)
}

/// The `[table]` or `[[table]]` header a line is.
fn toml_header(line: &str) -> Option<&str> {
    let line = line.split('#').next()?.trim();
    let name = line.strip_prefix('[')?.strip_suffix(']')?;
    let name = name
        .strip_prefix('[')
        .and_then(|name| name.strip_suffix(']'))
        .unwrap_or(name);
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    (!name.is_empty() && name.chars().all(plain)).then_some(line)
}

/// Whether a line of a config names a setting that holds a secret.
fn names_a_secret(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "secret",
        "token",
        "dsn",
        "credential",
        "sas",
    ]
    .iter()
    .any(|word| line.contains(word))
}

/// A TOML error's message, without the value it names where that is a
/// `secret`, else with its URLs redacted.
fn toml_message(message: &str, value: &str, secret: bool) -> String {
    let quoted = [value, value.trim_matches(['"', '\''])];
    if !secret && !quoted[1].contains(['@', '?']) {
        return text(message);
    }
    // serde's `invalid type: string "…", expected …`. The value can hold
    // the separator itself, so cut at the last one.
    if let Some((kind, rest)) = message.split_once(": ") {
        if matches!(kind, "invalid type" | "invalid value" | "invalid length") {
            let expected = rest.rfind(", expected ").map_or("", |at| &rest[at..]);
            return format!("{kind}: <redacted>{expected}");
        }
    }
    let mut message = message.to_string();
    for value in quoted.iter().filter(|value| value.len() > 2) {
        message = message.replace(value, "<redacted>");
    }
    text(&message)
}

#[cfg(test)]
mod tests {
    use super::{error_chain, text, toml_error, url, SourceUrl};

    #[test]
    fn a_url_keeps_scheme_host_port_and_path_only() {
        for (location, expected) in [
            (
                "https://user:s3cret@host.example:8443/a/b.tif?sig=s3cret#s3cret",
                "https://host.example:8443/a/b.tif",
            ),
            ("https://s3cret@host.example/x", "https://host.example/x"),
            ("https://host.example?sig=s3cret", "https://host.example"),
            ("https://u:s3c@ret@host.example/x", "https://host.example/x"),
            ("http://u:s3cret@[::1]:9000/x", "http://[::1]:9000/x"),
            ("s3://bucket/OPERA@2026/", "s3://bucket/OPERA@2026/"),
            (
                "key:s3cret@minio.example:9000/x?sig=s3cret",
                "minio.example:9000/x",
            ),
            ("minio.example/x?X-Amz-Signature=s3cret", "minio.example/x"),
        ] {
            assert_eq!(url(location), expected, "{location}");
        }
    }

    /// An unescaped `/`, `?` or `#` in a password ends the authority early.
    #[test]
    fn an_unparsable_authority_is_dropped_whole() {
        for location in [
            "https://user:s3/cret@host.example/x",
            "https://user:s3?cret@host.example/x",
            "https://user:s3#cret@host.example/x",
        ] {
            assert_eq!(url(location), "https://<redacted>", "{location}");
        }
    }

    #[test]
    fn a_local_path_is_unchanged() {
        for path in [
            "testdata/weather.csv",
            "/data/OPERA@20260101@0@ACRR.tiff",
            "site@radar/volumes",
            r"C:\data\radar",
            "",
        ] {
            assert_eq!(url(path), path);
        }
    }

    #[test]
    fn a_message_keeps_its_words_and_loses_its_urls_secrets() {
        for (message, expected) in [
            ("no location here: a@b?c", "no location here: a@b?c"),
            (
                "Error performing GET https://u:s3cret@h.example/a?sig=s3cret in 1s",
                "Error performing GET https://h.example/a in 1s",
            ),
            (
                "error for url (https://h.example/a?sig=s3cret): dns",
                "error for url (https://h.example/a): dns",
            ),
            (
                "'http://h.example:80': x, then \"s3://b/k?s3cret\".",
                "'http://h.example:80': x, then \"s3://b/k\".",
            ),
            (
                "http://u:s3cret@[::1]:9000/x failed",
                "http://[::1]:9000/x failed",
            ),
            ("odd :// text", "odd :// text"),
            ("ä://é?s3cret", "ä://é"),
        ] {
            assert_eq!(text(message), expected, "{message}");
        }
    }

    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    struct Layer(&'static str, #[source] Option<Box<Layer>>);

    fn layers(texts: &[&'static str]) -> Layer {
        let (first, rest) = texts.split_first().unwrap();
        Layer(first, (!rest.is_empty()).then(|| Box::new(layers(rest))))
    }

    #[test]
    fn an_error_chain_names_every_cause_once_and_no_secret() {
        for (texts, expected) in [
            (&["alone"][..], "alone"),
            (
                &[
                    "error sending request",
                    "client error (Connect)",
                    "dns error",
                ],
                "error sending request: client error (Connect): dns error",
            ),
            // A wrapper that shows its cause itself, and one with no text.
            (
                &["HTTP error: reset", "reset", "", "os error 54"],
                "HTTP error: reset: os error 54",
            ),
            // The secret is in a cause, or in both.
            (
                &[
                    "failed",
                    "GET https://u:s3cret@h.example/a?sig=s3cret",
                    "refused",
                ],
                "failed: GET https://h.example/a: refused",
            ),
            (
                &[
                    "GET https://h.example/a?sig=s3cret failed",
                    "https://h.example/a?sig=s3cret",
                ],
                "GET https://h.example/a failed",
            ),
        ] {
            assert_eq!(error_chain(&layers(texts)), expected, "{texts:?}");
        }
    }

    #[test]
    fn a_source_url_reads_as_written_and_debugs_redacted() {
        let location = SourceUrl::from("https://u:s3cret@h.example/a?sig=s3cret");
        assert_eq!(location, "https://u:s3cret@h.example/a?sig=s3cret");
        assert_eq!(
            format!("{:?}", Some(&location)),
            "Some(\"https://h.example/a\")"
        );
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Settings {
        port: Option<u16>,
        password: Option<String>,
        endpoint: Option<String>,
        mode: Option<Mode>,
        source: Option<Source>,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Mode {
        Auto,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Source {
        poll_secs: Option<u64>,
    }

    #[test]
    fn a_toml_error_names_line_key_and_fault() {
        for (toml, expected) in [
            (
                "port = 80\nport = \"eighty\"",
                "line 2, column 1: duplicate key",
            ),
            (
                "\nport = \"eighty\"",
                "line 2, column 8, `port`: invalid type: string \"eighty\", expected u16",
            ),
            (
                "[source]\n# a comment\npoll_secs = \"60\"",
                "line 3, column 13, `poll_secs` in [source]: invalid type: string \"60\", \
                 expected u64",
            ),
            (
                "[source]\npoll = 1",
                "line 2, column 1, `poll` in [source]: unknown field `poll`, expected `poll_secs`",
            ),
        ] {
            let error = toml::from_str::<Settings>(toml).unwrap_err();
            let shown = toml_error(toml, &error);
            // `duplicate key` names its key too.
            assert!(
                shown == expected
                    || expected.ends_with("duplicate key") && shown.contains("duplicate key"),
                "{toml}: {shown}"
            );
        }
    }

    #[test]
    fn a_toml_error_never_quotes_a_secret() {
        for toml in [
            // Syntax errors on, before and after the secret.
            "endpoint = \"https://u:s3cret@h/x?sig=s3cret",
            "endpoint = \"https://u:s3cret@h/x?sig=s3cret\" x",
            "endpoint = https://u:s3cret@h/x?sig=s3cret",
            "endpoint \"https://u:s3cret@h/x\"",
            "password = s3cret",
            "password s3cret",
            "password: \"s3cret=\"",
            "password = \"\"\"\ns3cret=\ns3cret==\n",
            "password = \"s3cret\\q\"",
            // Type errors on the value itself.
            "port = \"https://u:s3cret@h/x?sig=s3cret\"",
            "port = \"u:s3cret@h, expected s3cret@h\"",
            "password = [\"s3cret\"]",
            "mode = \"https://u:s3cret@h/x\"",
            "mode = \"h/x?sig=s3cret\"",
            "source = \"https://h/x?sig=s3cret\"",
            "source = { poll_secs = 1, token = \"s3cret\" }",
        ] {
            let error = toml::from_str::<Settings>(toml).unwrap_err();
            let shown = toml_error(toml, &error);
            assert!(!shown.contains("s3cret"), "{toml}: {shown}");
            assert!(shown.starts_with("line "), "{toml}: {shown}");
        }
        let toml = "password = 5309";
        let error = toml::from_str::<Settings>(toml).unwrap_err();
        assert_eq!(
            toml_error(toml, &error),
            "line 1, column 12, `password`: invalid type: <redacted>, expected a string"
        );
    }
}
