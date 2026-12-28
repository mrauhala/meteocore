//! Source locations as they may appear in logs and errors (#1609): a
//! configured `data_path`, `endpoint` or feed URL can carry credentials in
//! its userinfo and a signature or token in its query string.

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

#[cfg(test)]
mod tests {
    use super::url;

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
}
