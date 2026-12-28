//! The grammar of a PostGIS collection's `stations.where` filter (#1617).
//!
//! The engine inlines the text into its SQL, so config load accepts only
//! what this parser recognises, and refuses the rest with a pointer to a
//! SQL `VIEW`:
//!
//! ```text
//! filter    = term { (AND | OR) term }
//! term      = "(" filter ")" | condition
//! condition = column ( op literal
//!                    | IN "(" literal { "," literal } ")"
//!                    | IS [NOT] NULL )
//! op        = "=" | "<>" | "!=" | "<" | "<=" | ">" | ">="
//! literal   = [+|-] number | 'string' | TRUE | FALSE
//! column    = name { "." name }    at most schema.table.column, each name
//!                                  bare or "double-quoted"
//! ```
//!
//! No function call, subquery, cast, comment or second statement can be
//! written in it, however the text is spaced. A quote in a string is
//! doubled; a backslash is refused, since a server with
//! `standard_conforming_strings` off reads it as an escape. The operator
//! owns the config, and the database role's read-only grants and
//! `statement_timeout` remain the control on what a statement can do.

use super::is_valid_sql_identifier;

/// Longest accepted filter, in bytes. It also bounds the parser's recursion.
const MAX_LEN: usize = 512;

/// Words PostgreSQL reserves, so no bare column name: the grammar's own,
/// and the functions called without parentheses among them. A column of
/// that name is qualified or written in double quotes.
const NOT_COLUMNS: [&str; 30] = [
    "all",
    "and",
    "any",
    "array",
    "case",
    "cast",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "distinct",
    "false",
    "from",
    "in",
    "is",
    "localtime",
    "localtimestamp",
    "not",
    "null",
    "or",
    "select",
    "session_user",
    "system_user",
    "true",
    "union",
    "user",
];

#[derive(Debug, Clone, PartialEq)]
enum Token<'a> {
    /// An unquoted word: a name or a keyword.
    Word(&'a str),
    /// A valid name in double quotes.
    Quoted,
    /// A number or a string.
    Literal,
    /// A comparison operator.
    Op,
    /// `(`, `)`, `,` or `.`.
    Mark(char),
}

/// Check `text` against the grammar; the error says what was found where.
/// A blank one is no filter: the engine leaves it out.
pub(super) fn check(text: &str) -> Result<(), String> {
    if text.len() > MAX_LEN {
        return Err(format!("is longer than {MAX_LEN} bytes"));
    }
    let tokens = tokens(text)?;
    if tokens.is_empty() {
        return Ok(());
    }
    let mut parser = Parser {
        text,
        tokens,
        next: 0,
    };
    parser.filter()?;
    match parser.peek() {
        None => Ok(()),
        Some(_) => Err(parser.expected("AND, OR or the end")),
    }
}

/// The tokens of `text`, each with its byte offset.
fn tokens(text: &str) -> Result<Vec<(usize, Token<'_>)>, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let start = at;
        let token = match byte {
            b' ' | b'\t' | b'\n' | b'\r' => {
                at += 1;
                continue;
            }
            b'(' | b')' | b',' | b'.' => {
                at += 1;
                Token::Mark(byte as char)
            }
            b'=' => {
                at += 1;
                Token::Op
            }
            b'<' | b'>' | b'!' => {
                at += match (byte, bytes.get(at + 1)) {
                    (_, Some(b'=')) | (b'<', Some(b'>')) => 2,
                    (b'!', _) => return Err(unexpected(text, start)),
                    _ => 1,
                };
                Token::Op
            }
            b'\'' => {
                at = string_end(text, start)?;
                Token::Literal
            }
            b'"' => {
                let name = &text[start + 1..];
                let name = &name[..name.find('"').unwrap_or(0)];
                if !is_valid_sql_identifier(name) {
                    return Err(format!(
                        "has no valid column name in the double quotes at byte {start}"
                    ));
                }
                at += name.len() + 2;
                // `"a""b"` is one name holding a quote, not two.
                if bytes.get(at) == Some(&b'"') {
                    return Err(unexpected(text, at));
                }
                Token::Quoted
            }
            b'0'..=b'9' | b'+' | b'-' => {
                at = number_end(bytes, start).ok_or_else(|| unexpected(text, start))?;
                Token::Literal
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                while bytes.get(at).is_some_and(|&b| is_word_byte(b)) {
                    at += 1;
                }
                // `E'…'`, `B'…'`, `date'…'`: a prefixed or typed string.
                if bytes.get(at) == Some(&b'\'') {
                    return Err(unexpected(text, at));
                }
                Token::Word(&text[start..at])
            }
            _ => return Err(unexpected(text, start)),
        };
        out.push((start, token));
    }
    Ok(out)
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Past the closing quote of the string starting at `start`; `''` inside it
/// is a quote.
fn string_end(text: &str, start: usize) -> Result<usize, String> {
    let bytes = text.as_bytes();
    let mut at = start + 1;
    loop {
        match bytes.get(at) {
            None => return Err(format!("has an unclosed string at byte {start}")),
            Some(b'\'') if bytes.get(at + 1) == Some(&b'\'') => at += 2,
            Some(b'\'') => return Ok(at + 1),
            Some(b'\\' | 0) => return Err(unexpected(text, at)),
            Some(_) => at += 1,
        }
    }
}

/// Past the number at `start` (`-1`, `2.5`, `1e-3`), or `None` when it is
/// no number or a word runs on from it.
fn number_end(bytes: &[u8], start: usize) -> Option<usize> {
    let digits = |mut at: usize| {
        let from = at;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        (at > from).then_some(at)
    };
    let sign = usize::from(matches!(bytes[start], b'+' | b'-'));
    let mut at = digits(start + sign)?;
    if bytes.get(at) == Some(&b'.') {
        at = digits(at + 1)?;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(at + 1), Some(b'+' | b'-')));
        at = digits(at + 1 + sign)?;
    }
    let ends = |&b: &u8| !is_word_byte(b) && b != b'.';
    bytes.get(at).is_none_or(ends).then_some(at)
}

fn unexpected(text: &str, at: usize) -> String {
    let found: String = text[at..].chars().take(12).collect();
    format!("has '{}' at byte {at}", found.escape_debug())
}

struct Parser<'a> {
    text: &'a str,
    tokens: Vec<(usize, Token<'a>)>,
    next: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token<'a>> {
        self.tokens.get(self.next).map(|(_, token)| token)
    }

    /// Take the next token if it is `token`.
    fn take(&mut self, token: &Token<'_>) -> bool {
        let found = self.peek() == Some(token);
        self.next += usize::from(found);
        found
    }

    /// Take the next token if it is the keyword `word`.
    fn keyword(&mut self, word: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Word(w)) if w.eq_ignore_ascii_case(word));
        self.next += usize::from(found);
        found
    }

    fn expected(&self, what: &str) -> String {
        match self.tokens.get(self.next) {
            Some(&(at, _)) => format!("{} where {what} is expected", unexpected(self.text, at)),
            None => format!("ends where {what} is expected"),
        }
    }

    fn mark(&mut self, mark: char) -> Result<(), String> {
        if self.take(&Token::Mark(mark)) {
            Ok(())
        } else {
            Err(self.expected(&format!("'{mark}'")))
        }
    }

    fn filter(&mut self) -> Result<(), String> {
        loop {
            if self.take(&Token::Mark('(')) {
                self.filter()?;
                self.mark(')')?;
            } else {
                self.condition()?;
            }
            if !self.keyword("and") && !self.keyword("or") {
                return Ok(());
            }
        }
    }

    fn condition(&mut self) -> Result<(), String> {
        self.column()?;
        if self.take(&Token::Op) {
            self.literal()
        } else if self.keyword("in") {
            self.mark('(')?;
            loop {
                self.literal()?;
                if !self.take(&Token::Mark(',')) {
                    return self.mark(')');
                }
            }
        } else if self.keyword("is") {
            self.keyword("not");
            if self.keyword("null") {
                Ok(())
            } else {
                Err(self.expected("NULL"))
            }
        } else {
            Err(self.expected("a comparison, IN or IS [NOT] NULL"))
        }
    }

    fn column(&mut self) -> Result<(), String> {
        for part in 1.. {
            let is_name = match self.peek() {
                Some(Token::Quoted) => true,
                Some(Token::Word(word)) => {
                    is_valid_sql_identifier(word)
                        && (part > 1 || !NOT_COLUMNS.iter().any(|w| w.eq_ignore_ascii_case(word)))
                }
                _ => false,
            };
            if !is_name {
                return Err(self.expected("a column"));
            }
            self.next += 1;
            if part == 3 || !self.take(&Token::Mark('.')) {
                break;
            }
        }
        Ok(())
    }

    fn literal(&mut self) -> Result<(), String> {
        if self.take(&Token::Literal) || self.keyword("true") || self.keyword("false") {
            Ok(())
        } else {
            Err(self.expected("a number, a 'string', TRUE or FALSE"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn accepts_the_documented_grammar() {
        for ok in [
            "",
            " \n",
            "active = true",
            "active=TRUE AND(height>=-12.5e+1 or height<3)",
            "a<>1 AND b!=+2 AND c<=3 AND d>4",
            "country in('FI','SE')\n\tAND quality_code IN (1, 2, 3)",
            "closed IS NULL AND name is not null",
            "((a = 1))",
            "stations.active = false",
            "public.stations.\"User\" = 'x'",
            "stations.user = 'x' OR \"user\" = 'y'",
            // Text in a string is only text.
            "name = 'O''Hare; DROP -- /* union select (Åland)'",
            "name = ''",
            "selected = 1 AND from_date = 2 AND update_count = 3",
        ] {
            check(ok).unwrap_or_else(|e| panic!("expected OK for {ok:?}: {e}"));
        }
    }

    #[test]
    fn refuses_everything_else() {
        for bad in [
            // Keywords not separated by spaces, which the old check passed.
            "a=1/**/UNION/**/SELECT/**/1",
            "a=1 UNION(SELECT 1)",
            "a=(SELECT(1))",
            "a IN(SELECT id FROM t)",
            "a IN (1)UNION SELECT 1",
            "EXISTS(SELECT 1)",
            // Function calls, with and without parentheses.
            "pg_sleep(10) = 1",
            "a = pg_sleep(10)",
            "a = 1 AND pg_catalog.pg_read_file('x') = 'y'",
            "current_user = 'postgres'",
            "a = current_date",
            // Statement chaining and comments.
            "a = 1;",
            "a = 1 -- x",
            "a = --1",
            "a = 1 /* x */",
            // Literals PostgreSQL reads differently from their text.
            "a = E'x'",
            "a = E 'x'",
            "a = 'x\\'",
            "a = 'x' 'y'",
            "a = 'x",
            "a = 'x\0'",
            "a = $$x$$",
            "a = $1",
            "a = U&'x'",
            "a = date'2026-01-01'",
            "a = 1::text",
            "a = 1x",
            "a = 1.",
            "a = 1.2.3",
            "a = 1e",
            "a = - 1",
            "a = NULL",
            // Columns only on the left, literals only on the right.
            "1 = 1",
            "a = b",
            "true",
            "a",
            "a..b = 1",
            "a.b.c.d = 1",
            "\"a\"\"b\" = 1",
            "\"a b\" = 1",
            "\"a = 1",
            "Å = 1",
            // Structure.
            "a = 1 AND",
            "AND a = 1",
            "a = 1 b = 2",
            "(a = 1",
            "a = 1)",
            "()",
            "a IN ()",
            "a IN (1,)",
            "a IN 1",
            "a IS 1",
            "a IS NOT 1",
            "a ! = 1",
            "a < > 1",
            "a =< 1",
            "a == 1",
            // Valid SQL past the grammar: a view's work.
            "NOT a = 1",
            "a NOT IN (1)",
            "a LIKE 'x%'",
            "a BETWEEN 1 AND 2",
            "a + 1 = 2",
        ] {
            assert!(check(bad).is_err(), "expected an error for {bad:?}");
        }
    }

    #[test]
    fn errors_name_the_place() {
        assert_eq!(
            check("a = 1 AND now() > 3").unwrap_err(),
            "has '() > 3' at byte 13 where a comparison, IN or IS [NOT] NULL is expected"
        );
        assert_eq!(
            check("a = ").unwrap_err(),
            "ends where a number, a 'string', TRUE or FALSE is expected"
        );
        // A cut inside multi-byte text is on a character boundary.
        assert!(check("a = äääääääääääääää").is_err());
    }

    #[test]
    fn the_longest_filter_nests_without_overflow() {
        let nested = format!("{}a=1{}", "(".repeat(254), ")".repeat(254));
        assert_eq!(nested.len(), 511);
        assert!(check(&nested).is_ok());
        assert!(check(&"(".repeat(512)).is_err());
        assert!(check(&format!("a = {}", "1".repeat(520))).is_err());
    }
}
