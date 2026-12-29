//! Identifier quoting and DSN redaction helpers.
//!
//! `quote_ident` wraps config-supplied identifiers in `"..."` with proper
//! escaping (PostgreSQL double-quote style). `redact_db_url` strips the
//! password from a DSN so credentials cannot leak into logs, metrics, error
//! messages or `Debug` output.

use thiserror::Error;

const MAX_IDENT_LEN: usize = 63;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum QuoteError {
    #[error("identifier must not be empty")]
    Empty,
    #[error("identifier exceeds 63-byte PostgreSQL NAMEDATALEN limit")]
    TooLong,
    #[error("identifier contains an invalid NUL byte")]
    InvalidChar,
}

/// Quote a PostgreSQL identifier (table, column, schema) for safe inlining.
///
/// Wraps the input in `"..."` and doubles any embedded `"`. Rejects empty
/// strings, identifiers over 63 bytes (the `NAMEDATALEN` limit), and
/// identifiers containing NUL bytes (which PostgreSQL would reject anyway,
/// but we surface earlier to keep error paths hermetic).
pub fn quote_ident(s: &str) -> Result<String, QuoteError> {
    if s.is_empty() {
        return Err(QuoteError::Empty);
    }
    if s.len() > MAX_IDENT_LEN {
        return Err(QuoteError::TooLong);
    }
    if s.contains('\0') {
        return Err(QuoteError::InvalidChar);
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' {
            out.push('"');
            out.push('"');
        } else {
            out.push(c);
        }
    }
    out.push('"');
    Ok(out)
}

/// DSN parameters whose value is shown: none of them is a secret.
const SHOWN_PARAMS: [&str; 8] = [
    "application_name",
    "connect_timeout",
    "dbname",
    "host",
    "port",
    "sslmode",
    "sslrootcert",
    "user",
];

/// Redact the password from a DSN for logs and `Debug` output, wherever
/// tokio-postgres takes one from: a URL's userinfo, up to the last `@`
/// before its `?` since a raw `/` or `@` may stand in it, or a `password`
/// parameter. A parameter not known to be harmless is `<redacted>`.
///
/// Anything else, a `key=value` connection string or a URL with a raw `?`
/// in its password, is `<redacted>` whole.
pub fn redact_db_url(url: &str) -> String {
    const REDACTED: &str = "<redacted>";
    let Some((scheme, rest)) = url
        .split_once("://")
        .filter(|(scheme, _)| matches!(*scheme, "postgres" | "postgresql"))
    else {
        return REDACTED.to_string();
    };
    let (server, params) = match rest.split_once('?') {
        Some((server, params)) => (server, Some(params)),
        None => (rest, None),
    };
    let server = match server.rsplit_once('@') {
        Some((userinfo, host)) => {
            let user = userinfo.split(':').next().unwrap_or_default();
            format!("{user}@{host}")
        }
        // The parser takes the credentials up to the first `@` anywhere, so
        // here they run past the `?`.
        None if params.is_some_and(|params| params.contains('@')) => {
            return format!("{scheme}://{REDACTED}")
        }
        None => server.to_string(),
    };
    let params = params.map(|params| {
        let shown: Vec<&str> = params
            .split('&')
            .map(|param| match param.split_once('=') {
                Some((key, _)) if SHOWN_PARAMS.contains(&key) => param,
                _ => REDACTED,
            })
            .collect();
        format!("?{}", shown.join("&"))
    });
    format!("{scheme}://{server}{}", params.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_simple() {
        assert_eq!(quote_ident("x").unwrap(), "\"x\"");
    }

    #[test]
    fn quote_embedded_double_quote() {
        assert_eq!(quote_ident("a\"b").unwrap(), "\"a\"\"b\"");
    }

    #[test]
    fn quote_injection_attempt() {
        assert_eq!(
            quote_ident("\"; DROP TABLE x;--").unwrap(),
            "\"\"\"; DROP TABLE x;--\""
        );
    }

    #[test]
    fn quote_rejects_nul_byte() {
        assert_eq!(quote_ident("a\0b"), Err(QuoteError::InvalidChar));
    }

    #[test]
    fn quote_rejects_empty() {
        assert_eq!(quote_ident(""), Err(QuoteError::Empty));
    }

    #[test]
    fn quote_rejects_too_long() {
        assert_eq!(quote_ident(&"x".repeat(64)), Err(QuoteError::TooLong));
    }

    #[test]
    fn quote_accepts_max_length() {
        let ident = "x".repeat(63);
        assert!(quote_ident(&ident).is_ok());
    }

    #[test]
    fn redact_strips_password() {
        assert_eq!(
            redact_db_url("postgres://user:secret@host:5432/db"),
            "postgres://user@host:5432/db"
        );
    }

    #[test]
    fn redact_missing_password_is_idempotent() {
        let url = "postgres://user@host:5432/db";
        assert_eq!(redact_db_url(url), url);
    }

    #[test]
    fn redact_no_userinfo_is_idempotent() {
        let url = "postgres://host:5432/db";
        assert_eq!(redact_db_url(url), url);
    }

    #[test]
    fn redact_url_encoded_password() {
        assert_eq!(
            redact_db_url("postgres://user:p%40ss@host:5432/db"),
            "postgres://user@host:5432/db"
        );
    }

    #[test]
    fn redact_empty_password() {
        assert_eq!(
            redact_db_url("postgres://user:@host:5432/db"),
            "postgres://user@host:5432/db"
        );
    }

    /// Every place tokio-postgres reads a password from, raw characters a
    /// URL should escape included.
    #[test]
    fn redact_never_shows_a_password() {
        for (dsn, expected) in [
            ("host=h user=u password=s3cret", "<redacted>"),
            ("s3cret", "<redacted>"),
            ("mysql://u:s3cret@h/db", "<redacted>"),
            (
                "postgres://u@h/db?password=s3cret&sslmode=require",
                "postgres://u@h/db?<redacted>&sslmode=require",
            ),
            (
                "postgres://u@h/db?pass%77ord=s3cret",
                "postgres://u@h/db?<redacted>",
            ),
            ("postgres://u:s3/cret@h/db", "postgres://u@h/db"),
            ("postgres://u:s3@cret@h/db", "postgres://u@h/db"),
            ("postgres://u:s3?cret@h/db", "postgres://<redacted>"),
        ] {
            assert_eq!(redact_db_url(dsn), expected, "{dsn}");
        }
    }

    #[test]
    fn redact_preserves_path_and_query() {
        assert_eq!(
            redact_db_url("postgres://user:pw@host:5432/db?sslmode=require"),
            "postgres://user@host:5432/db?sslmode=require"
        );
    }

    #[test]
    fn redact_postgresql_scheme() {
        assert_eq!(
            redact_db_url("postgresql://user:pw@host/db"),
            "postgresql://user@host/db"
        );
    }
}
