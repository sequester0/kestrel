//! Lexical rules shared by components that scan ClickHouse SQL text.
//!
//! ClickHouse accepts SQL-style `--`, `#` and `//` line comments (which end only at a line feed),
//! `/* ... */` block comments, single-quoted strings with backslash and doubled-quote escapes,
//! dollar-quoted strings (`$$...$$` and `$tag$...$tag$`), and backtick- or double-quoted
//! identifiers with backslash escapes. Keeping these rules in one place makes the read-only guard,
//! the SQL console statement splitter and the Copilot validator agree on where a comment, string
//! or quoted identifier ends.
//!
//! The scanner is deliberately conservative: nested block comments, Unicode curly quotes and
//! unterminated regions are reported so callers can reject input instead of guessing how the
//! server will parse it.

/// Kind of a non-code region in ClickHouse SQL text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickHouseSpanKind {
    /// A line or block comment.
    Comment,
    /// A single-quoted string literal.
    String,
    /// A backtick- or double-quoted identifier.
    QuotedIdent,
}

/// A comment, string or quoted identifier found by [`scan_clickhouse_span`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClickHouseSpan {
    /// What the region is.
    pub kind: ClickHouseSpanKind,
    /// Byte offset just past the region.
    pub end: usize,
    /// Whether the closing delimiter was found.
    pub closed: bool,
    /// Whether the region contains syntax whose meaning is uncertain.
    ///
    /// Set for nested block comment openers, Unicode curly quotes and non-word dollar tags,
    /// which callers reject conservatively.
    pub ambiguous: bool,
}

/// Returns the comment, string or quoted identifier starting at byte `start`, or `None` when that
/// byte is ordinary code.
pub fn scan_clickhouse_span(bytes: &[u8], start: usize) -> Option<ClickHouseSpan> {
    if let Some(span) = curly_quote_span(bytes, start) {
        return Some(span);
    }
    match *bytes.get(start)? {
        b'#' => Some(line_comment(bytes, start + 1)),
        b'-' if bytes.get(start + 1) == Some(&b'-') => Some(line_comment(bytes, start + 2)),
        b'/' if bytes.get(start + 1) == Some(&b'*') => Some(block_comment(bytes, start)),
        b'/' if bytes.get(start + 1) == Some(&b'/') => Some(line_comment(bytes, start + 2)),
        b'\'' => Some(quoted(
            bytes,
            start,
            b'\'',
            ClickHouseSpanKind::String,
            true,
        )),
        b'"' => Some(quoted(
            bytes,
            start,
            b'"',
            ClickHouseSpanKind::QuotedIdent,
            true,
        )),
        b'`' => Some(quoted(
            bytes,
            start,
            b'`',
            ClickHouseSpanKind::QuotedIdent,
            true,
        )),
        b'$' if dollar_quote_allowed_at(bytes, start) => dollar_quoted(bytes, start),
        _ => None,
    }
}

/// ClickHouse accepts Unicode curly single and double quotes as string/identifier quotes. The
/// scanner treats them as ambiguous regions so read-only callers reject them rather than risk
/// disagreeing with the server on escaping.
fn curly_quote_span(bytes: &[u8], start: usize) -> Option<ClickHouseSpan> {
    let triple = bytes.get(start..start + 3)?;
    let kind = match triple {
        [0xE2, 0x80, 0x98 | 0x99] => ClickHouseSpanKind::String,
        [0xE2, 0x80, 0x9C | 0x9D] => ClickHouseSpanKind::QuotedIdent,
        _ => return None,
    };
    Some(ClickHouseSpan {
        kind,
        end: start + 3,
        closed: true,
        ambiguous: true,
    })
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

/// Dollar-quoting only starts a heredoc at a token boundary; `a$$` is a single bare word.
fn dollar_quote_allowed_at(bytes: &[u8], start: usize) -> bool {
    start == 0 || !is_word_byte(bytes[start - 1])
}

/// Scans a ClickHouse dollar-quoted string such as `$$...$$`, `$tag$...$tag$` or `$a-b$...$a-b$`.
///
/// ClickHouse versions disagree on non-word tags (including tags with newlines), so every
/// `$...$` whose tag contains anything other than ASCII alphanumerics and `_` is reported as
/// ambiguous, whether or not a matching closing delimiter follows.
fn dollar_quoted(bytes: &[u8], start: usize) -> Option<ClickHouseSpan> {
    let mut delimiter_end = start + 1;
    while let Some(&byte) = bytes.get(delimiter_end) {
        if byte == b'$' {
            break;
        }
        delimiter_end += 1;
    }
    if bytes.get(delimiter_end) != Some(&b'$') {
        return None;
    }
    let delimiter_len = delimiter_end - start + 1;
    let delimiter = &bytes[start..start + delimiter_len];
    let tag = &bytes[start + 1..delimiter_end];
    let valid_word_tag = tag.is_empty()
        || tag
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
    let mut index = start + delimiter_len;
    while index + delimiter_len <= bytes.len() {
        if &bytes[index..index + delimiter_len] == delimiter {
            return Some(ClickHouseSpan {
                kind: ClickHouseSpanKind::String,
                end: index + delimiter_len,
                closed: true,
                ambiguous: !valid_word_tag,
            });
        }
        index += 1;
    }
    Some(ClickHouseSpan {
        kind: ClickHouseSpanKind::String,
        end: bytes.len(),
        closed: false,
        ambiguous: !valid_word_tag,
    })
}

/// Returns whether `bytes[start..end]` contains only whitespace and comments.
pub fn is_clickhouse_blank(bytes: &[u8]) -> bool {
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index].is_ascii_whitespace() {
            index += 1;
            continue;
        }
        match scan_clickhouse_span(bytes, index) {
            Some(span) if span.kind == ClickHouseSpanKind::Comment => {
                if !span.closed || span.ambiguous {
                    return false;
                }
                index = span.end;
            }
            _ => return false,
        }
    }
    true
}

fn line_comment(bytes: &[u8], body: usize) -> ClickHouseSpan {
    // ClickHouse line comments end only at a line feed; a bare CR is comment text.
    let end = bytes[body..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |offset| body + offset);
    ClickHouseSpan {
        kind: ClickHouseSpanKind::Comment,
        end,
        closed: true,
        ambiguous: false,
    }
}

fn block_comment(bytes: &[u8], start: usize) -> ClickHouseSpan {
    let mut index = start + 2;
    let mut ambiguous = false;
    while index + 1 < bytes.len() {
        if bytes[index] == b'/' && bytes[index + 1] == b'*' {
            ambiguous = true;
            index += 2;
            continue;
        }
        if bytes[index] == b'*' && bytes[index + 1] == b'/' {
            return ClickHouseSpan {
                kind: ClickHouseSpanKind::Comment,
                end: index + 2,
                closed: true,
                ambiguous,
            };
        }
        index += 1;
    }
    ClickHouseSpan {
        kind: ClickHouseSpanKind::Comment,
        end: bytes.len(),
        closed: false,
        ambiguous,
    }
}

fn quoted(
    bytes: &[u8],
    start: usize,
    quote: u8,
    kind: ClickHouseSpanKind,
    backslash_escapes: bool,
) -> ClickHouseSpan {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        if backslash_escapes && byte == b'\\' {
            // Skip the escaped byte (or the backslash at end of input).
            index = (index + 2).min(bytes.len());
            continue;
        }
        if byte == quote {
            if bytes.get(index + 1) == Some(&quote) {
                // Doubled delimiter is an escaped quote.
                index += 2;
                continue;
            }
            return ClickHouseSpan {
                kind,
                end: index + 1,
                closed: true,
                ambiguous: false,
            };
        }
        index += 1;
    }
    ClickHouseSpan {
        kind,
        end: bytes.len(),
        closed: false,
        ambiguous: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(sql: &str, start: usize) -> ClickHouseSpan {
        scan_clickhouse_span(sql.as_bytes(), start).expect("span")
    }

    #[test]
    fn scans_comments_and_quotes() {
        assert_eq!(
            span("-- comment\nSELECT", 0),
            ClickHouseSpan {
                kind: ClickHouseSpanKind::Comment,
                end: 10,
                closed: true,
                ambiguous: false,
            }
        );
        assert_eq!(
            span("# comment\rSELECT", 0).end,
            "# comment\rSELECT".len(),
            "hash comments end only at LF"
        );
        assert_eq!(
            span("// comment\r\nSELECT", 0).end,
            "// comment\r".len(),
            "slash comments end only at LF"
        );
        assert_eq!(span("// comment", 0).end, 10);
        assert_eq!(
            span("/* a */ SELECT", 0),
            ClickHouseSpan {
                kind: ClickHouseSpanKind::Comment,
                end: 7,
                closed: true,
                ambiguous: false,
            }
        );
        assert_eq!(span("'it\\'s // ok'", 0).end, 13);
        assert_eq!(span("'it''s'", 0).end, 7);
        assert_eq!(span("`a``b`", 0).end, 6);
        assert_eq!(span("`a\\`b`", 0).end, 6);
        assert_eq!(span("\"a\\\"b\"", 0).end, 6);
        assert_eq!(span("$$hidden$$", 0).end, 10);
        assert_eq!(span("$tag$hidden$tag$", 0).end, 16);
        assert_eq!(span("$$'$$", 0).end, 5);
        assert_eq!(span("$1$hidden$1$", 0).end, 12);
        assert_eq!(span("$1a$hidden$1a$", 0).end, 14);
        let non_word = span("$a-b$hidden$a-b$", 0);
        assert_eq!(non_word.end, 16);
        assert!(non_word.closed);
        assert!(non_word.ambiguous);
        assert!(scan_clickhouse_span(b"a$$hidden$$", 1).is_none());
        assert!(scan_clickhouse_span(b"x$tag$abc$tag$", 1).is_none());
        let unclosed_non_word = span("$a-b$abc", 0);
        assert!(!unclosed_non_word.closed);
        assert!(unclosed_non_word.ambiguous);
        let newline_tag = span("$\n$hidden$\n$", 0);
        assert!(newline_tag.closed);
        assert!(newline_tag.ambiguous);
        let unclosed_newline_tag = span("$\n$hidden", 0);
        assert!(!unclosed_newline_tag.closed);
        assert!(unclosed_newline_tag.ambiguous);
    }

    #[test]
    fn flags_ambiguous_or_unterminated_regions() {
        let nested = span("/* outer /* inner */ SELECT", 0);
        assert!(nested.closed);
        assert!(nested.ambiguous);

        let unterminated = span("/* never closes", 0);
        assert!(!unterminated.closed);
        assert!(!unterminated.ambiguous);

        let string = span("'never closes", 0);
        assert!(!string.closed);

        let dollar = span("$tag$never closes", 0);
        assert_eq!(dollar.kind, ClickHouseSpanKind::String);
        assert!(!dollar.closed);
        assert!(scan_clickhouse_span(b"$1", 0).is_none());
        assert!(scan_clickhouse_span(b"$", 0).is_none());
        assert!(!span("$1$never closes", 0).closed);

        let single = span("‘a’", 0);
        assert_eq!(single.kind, ClickHouseSpanKind::String);
        assert!(single.ambiguous);
        let double = span("“a”", 0);
        assert_eq!(double.kind, ClickHouseSpanKind::QuotedIdent);
        assert!(double.ambiguous);
    }

    #[test]
    fn recognizes_blank_input() {
        assert!(is_clickhouse_blank(b"  -- x\n /* y */ \n"));
        assert!(!is_clickhouse_blank(b"SELECT 1"));
        assert!(!is_clickhouse_blank(b"/* unterminated"));
    }
}
