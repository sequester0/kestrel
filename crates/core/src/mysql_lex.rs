//! Lexical rules shared by every component that scans MySQL and MariaDB text.
//!
//! The read-only guard, the single-table parser and the SQL console all have to agree on where a
//! comment, string or quoted identifier ends. MySQL differs from the other dialects in ways that
//! matter for safety:
//!
//! - `--` only starts a comment when it is followed by whitespace, a control character or the end
//!   of the input, so `5--1` is arithmetic;
//! - block comments do not nest;
//! - `/*! ... */` and MariaDB's `/*M! ... */` look like comments but are executed;
//! - `#` starts a line comment;
//! - backslash escapes apply to strings unless the session enables `NO_BACKSLASH_ESCAPES`;
//! - a decimal or exponent number ends at its last digit, so `1.0FROM t` is `1.0 FROM t`, while
//!   `1FROM` is a name.
//!
//! Every delimiter is ASCII, so scanning bytes never splits a UTF-8 character.

/// Kind of a non-code region in MySQL text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MySqlSpanKind {
    /// A line or block comment the server ignores.
    Comment,
    /// A `/*! ... */` or `/*M! ... */` comment whose body the server executes.
    ExecutableComment,
    /// A single- or double-quoted string.
    ///
    /// Double quotes delimit identifiers when the session enables `ANSI_QUOTES`.
    String,
    /// A backtick-quoted identifier.
    QuotedIdent,
}

/// A comment, string or quoted identifier found by [`scan_mysql_span`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MySqlSpan {
    /// What the region is.
    pub kind: MySqlSpanKind,
    /// Byte offset just past the region.
    pub end: usize,
    /// Whether the closing delimiter was found.
    pub closed: bool,
    /// Whether the end of a string depends on the `NO_BACKSLASH_ESCAPES` SQL mode.
    ///
    /// This is the case when a backslash directly precedes a matching quote.
    pub ambiguous: bool,
}

/// Returns the comment, string or quoted identifier starting at byte `start`, or `None` when that
/// byte is ordinary code.
pub fn scan_mysql_span(bytes: &[u8], start: usize) -> Option<MySqlSpan> {
    match *bytes.get(start)? {
        b'#' => Some(line_comment(bytes, start + 1)),
        b'-' if bytes.get(start + 1) == Some(&b'-')
            && bytes
                .get(start + 2)
                .is_none_or(|next| *next == b' ' || next.is_ascii_control()) =>
        {
            Some(line_comment(bytes, start + 2))
        }
        b'/' if bytes.get(start + 1) == Some(&b'*') => Some(block_comment(bytes, start)),
        quote @ (b'\'' | b'"') => Some(string(bytes, start, quote)),
        b'`' => Some(quoted_ident(bytes, start)),
        _ => None,
    }
}

/// Kind of a word found by [`scan_mysql_word`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MySqlWordKind {
    /// An unquoted name or keyword, including the names directly attached to it by dots.
    ///
    /// After a name, `.5x` is the name `5x` and not the number `.5`.
    Name,
    /// A number, or the `\N` spelling of `NULL`. The next byte may start a new word.
    Number,
    /// A decimal number followed by an exponent without digits, such as `1.e`.
    ///
    /// Some MySQL versions drop it in front of punctuation, so `db 1.e.t` reads `db.t`.
    BrokenNumber,
}

/// Returns the kind of the unquoted word starting at byte `start` and the offset just past it, or
/// `None` when no word starts there.
///
/// `start` must be a token boundary.
pub fn scan_mysql_word(bytes: &[u8], start: usize) -> Option<(MySqlWordKind, usize)> {
    let at = |index: usize| bytes.get(index).copied().unwrap_or_default();
    let skip = |mut index: usize, accepts: fn(u8) -> bool| {
        while bytes.get(index).is_some_and(|byte| accepts(*byte)) {
            index += 1;
        }
        index
    };
    let is_digit = |byte: u8| byte.is_ascii_digit();
    // Offset past the digits of the exponent whose `e` is at `index`.
    let exponent = |index: usize| {
        let digits = index + 1 + usize::from(matches!(at(index + 1), b'+' | b'-'));
        at(digits).is_ascii_digit().then(|| skip(digits, is_digit))
    };

    let first = at(start);
    if first == b'\\' && at(start + 1) == b'N' {
        return Some((MySqlWordKind::Number, start + 2));
    }
    if first.is_ascii_digit() || (first == b'.' && at(start + 1).is_ascii_digit()) {
        let digits = skip(start, is_digit);
        if at(digits) == b'.' {
            let fraction = skip(digits + 1, is_digit);
            return Some(if !matches!(at(fraction), b'e' | b'E') {
                (MySqlWordKind::Number, fraction)
            } else if let Some(end) = exponent(fraction) {
                (MySqlWordKind::Number, end)
            } else {
                (MySqlWordKind::BrokenNumber, fraction + 1)
            });
        }
        if !is_name_byte(at(digits)) {
            return Some((MySqlWordKind::Number, digits));
        }
        if matches!(at(digits), b'e' | b'E')
            && let Some(end) = exponent(digits)
        {
            return Some((MySqlWordKind::Number, end));
        }
    } else if !is_name_byte(first) {
        return None;
    }

    let mut end = skip(start, is_name_byte);
    while at(end) == b'.' && is_name_byte(at(end + 1)) {
        end = skip(end + 1, is_name_byte);
    }
    Some((MySqlWordKind::Name, end))
}

/// Whether `byte` may appear in an unquoted name. Every non-ASCII character may.
fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii()
}

fn line_comment(bytes: &[u8], body: usize) -> MySqlSpan {
    // Only a line feed ends the comment. Stopping at a carriage return would make the scanner see
    // code where the server still sees a comment.
    let end = bytes[body..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |offset| body + offset);
    MySqlSpan {
        kind: MySqlSpanKind::Comment,
        end,
        closed: true,
        ambiguous: false,
    }
}

fn block_comment(bytes: &[u8], start: usize) -> MySqlSpan {
    let body = start + 2;
    let executable = match bytes.get(body) {
        Some(b'!') => true,
        Some(b'M' | b'm') => bytes.get(body + 1) == Some(&b'!'),
        _ => false,
    };
    let close = bytes[body..].windows(2).position(|pair| pair == b"*/");
    MySqlSpan {
        kind: if executable {
            MySqlSpanKind::ExecutableComment
        } else {
            MySqlSpanKind::Comment
        },
        end: close.map_or(bytes.len(), |offset| body + offset + 2),
        closed: close.is_some(),
        ambiguous: false,
    }
}

fn string(bytes: &[u8], start: usize, quote: u8) -> MySqlSpan {
    let mut index = start + 1;
    let mut ambiguous = false;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'\\' {
            let run = bytes[index..]
                .iter()
                .take_while(|byte| **byte == b'\\')
                .count();
            index += run;
            if bytes.get(index) == Some(&quote) {
                ambiguous = true;
                if run % 2 == 1 {
                    index += 1;
                }
            }
        } else if byte == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
            } else {
                return MySqlSpan {
                    kind: MySqlSpanKind::String,
                    end: index + 1,
                    closed: true,
                    ambiguous,
                };
            }
        } else {
            index += 1;
        }
    }
    MySqlSpan {
        kind: MySqlSpanKind::String,
        end: bytes.len(),
        closed: false,
        ambiguous,
    }
}

fn quoted_ident(bytes: &[u8], start: usize) -> MySqlSpan {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        if byte != b'`' {
            index += 1;
        } else if bytes.get(index + 1) == Some(&b'`') {
            index += 2;
        } else {
            return MySqlSpan {
                kind: MySqlSpanKind::QuotedIdent,
                end: index + 1,
                closed: true,
                ambiguous: false,
            };
        }
    }
    MySqlSpan {
        kind: MySqlSpanKind::QuotedIdent,
        end: bytes.len(),
        closed: false,
        ambiguous: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(sql: &str) -> Option<(MySqlSpanKind, &str)> {
        scan_mysql_span(sql.as_bytes(), 0).map(|span| (span.kind, &sql[..span.end]))
    }

    #[test]
    fn words_end_where_the_server_ends_them() {
        use MySqlWordKind::{BrokenNumber, Name, Number};
        for (sql, kind, word) in [
            ("1.0FROM", Number, "1.0"),
            (".5FROM", Number, ".5"),
            ("1.FROM", Number, "1."),
            ("1e1FROM", Number, "1e1"),
            ("1E+1FROM", Number, "1E+1"),
            ("1.e1FROM", Number, "1.e1"),
            ("1.5e-10FROM", Number, "1.5e-10"),
            ("1.0.0FROM", Number, "1.0"),
            ("\\NFROM", Number, "\\N"),
            ("12", Number, "12"),
            ("12-1", Number, "12"),
            ("1FROM", Name, "1FROM"),
            ("1e+x", Name, "1e"),
            ("0x41FROM", Name, "0x41FROM"),
            ("5db.t x", Name, "5db.t"),
            ("t.5x.1.e(", Name, "t.5x.1.e"),
            ("db€.t", Name, "db€.t"),
            ("a.*", Name, "a"),
            ("a#b", Name, "a"),
            ("1.e.t", BrokenNumber, "1.e"),
            (".5e(", BrokenNumber, ".5e"),
            ("1.0e+x", BrokenNumber, "1.0e"),
        ] {
            let end = scan_mysql_word(sql.as_bytes(), 0).map(|(kind, end)| (kind, &sql[..end]));
            assert_eq!(end, Some((kind, word)), "{sql}");
        }
        for sql in ["", ".", ".a", "\\n", "(", "@a", "'a'", "-1", " a"] {
            assert_eq!(scan_mysql_word(sql.as_bytes(), 0), None, "{sql}");
        }
    }

    #[test]
    fn double_dash_needs_a_following_space() {
        assert_eq!(scan("--1"), None);
        assert_eq!(scan("--x\n"), None);
        assert_eq!(scan("-- x\ny"), Some((MySqlSpanKind::Comment, "-- x")));
        assert_eq!(scan("--\ty"), Some((MySqlSpanKind::Comment, "--\ty")));
        assert_eq!(scan("--\ny"), Some((MySqlSpanKind::Comment, "--")));
        assert_eq!(scan("--"), Some((MySqlSpanKind::Comment, "--")));
        // A no-break space is not whitespace to the server.
        assert_eq!(scan("--\u{a0}x"), None);
    }

    #[test]
    fn line_comments_only_end_at_a_line_feed() {
        assert_eq!(scan("# a\rb\nc"), Some((MySqlSpanKind::Comment, "# a\rb")));
        assert_eq!(
            scan("-- a\rb\nc"),
            Some((MySqlSpanKind::Comment, "-- a\rb"))
        );
    }

    #[test]
    fn block_comments_do_not_nest() {
        assert_eq!(
            scan("/* a /* b */ c */"),
            Some((MySqlSpanKind::Comment, "/* a /* b */"))
        );
        let open = scan_mysql_span(b"/*/", 0).expect("comment");
        assert!(!open.closed);
    }

    #[test]
    fn executable_comments_are_told_apart() {
        for sql in ["/*! x */", "/*!50000 x */", "/*M! x */", "/*M!100100 x */"] {
            assert_eq!(scan(sql), Some((MySqlSpanKind::ExecutableComment, sql)));
        }
        assert_eq!(
            scan("/*+ NO_INDEX(t) */"),
            Some((MySqlSpanKind::Comment, "/*+ NO_INDEX(t) */"))
        );
    }

    #[test]
    fn strings_honor_escapes_and_report_ambiguity() {
        let span = |sql: &str| scan_mysql_span(sql.as_bytes(), 0).expect("string");

        assert_eq!(scan("'it''s' x"), Some((MySqlSpanKind::String, "'it''s'")));
        assert_eq!(scan(r"'a\_b' x"), Some((MySqlSpanKind::String, r"'a\_b'")));
        assert!(!span(r"'a\_b'").ambiguous);
        assert!(!span(r"'C:\\temp'").ambiguous);

        assert_eq!(scan(r"'a\'b' x"), Some((MySqlSpanKind::String, r"'a\'b'")));
        assert!(span(r"'a\'b'").ambiguous);
        assert_eq!(scan(r"'a\\' x"), Some((MySqlSpanKind::String, r"'a\\'")));
        assert!(span(r"'a\\'").ambiguous);
        assert!(!span("'open").closed);
    }

    #[test]
    fn backticks_quote_identifiers_without_escapes() {
        assert_eq!(
            scan(r"`a``b\` x"),
            Some((MySqlSpanKind::QuotedIdent, r"`a``b\`"))
        );
        assert!(!scan_mysql_span(b"`open", 0).expect("identifier").closed);
    }
}
