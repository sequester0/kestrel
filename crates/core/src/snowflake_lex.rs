//! Lexical rules shared by components that scan Snowflake SQL text.
//!
//! Snowflake accepts `--` and `//` line comments, `/* ... */` block comments, single-quoted strings
//! with doubled and backslash escapes, dollar-quoted strings (`$$...$$` and `$tag$...$tag$`), and
//! double-quoted identifiers with `""` escapes. Keeping these rules in one place makes the
//! read-only guard, the SQL console statement splitter, Copilot validation and the provider's
//! single-statement check agree on where a comment, string or quoted identifier ends.
//!
//! The scanner is deliberately conservative: nested block comments, non-word dollar tags,
//! unterminated regions and ambiguous Unicode quotes are reported so callers can reject input
//! instead of guessing how the server will parse it.

/// Kind of a non-code region in Snowflake SQL text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnowflakeSpanKind {
    /// A line or block comment.
    Comment,
    /// A single-quoted or dollar-quoted string literal.
    String,
    /// A double-quoted identifier.
    QuotedIdent,
}

/// A comment, string or quoted identifier found by [`scan_snowflake_span`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnowflakeSpan {
    /// What the region is.
    pub kind: SnowflakeSpanKind,
    /// Byte offset just past the region.
    pub end: usize,
    /// Whether the closing delimiter was found.
    pub closed: bool,
    /// Whether the region contains syntax whose meaning is uncertain.
    pub ambiguous: bool,
}

/// Returns the comment, string or quoted identifier starting at byte `start`, or `None` when that
/// byte is ordinary code.
pub fn scan_snowflake_span(bytes: &[u8], start: usize) -> Option<SnowflakeSpan> {
    if let Some(span) = curly_quote_span(bytes, start) {
        return Some(span);
    }
    match *bytes.get(start)? {
        b'-' if bytes.get(start + 1) == Some(&b'-') => Some(line_comment(bytes, start + 2)),
        b'/' if bytes.get(start + 1) == Some(&b'/') => Some(line_comment(bytes, start + 2)),
        b'/' if bytes.get(start + 1) == Some(&b'*') => Some(block_comment(bytes, start)),
        b'\'' => Some(single_quoted(bytes, start)),
        b'"' => Some(double_quoted(bytes, start)),
        b'$' if dollar_quote_allowed_at(bytes, start) => dollar_quoted(bytes, start),
        _ => None,
    }
}

/// Returns whether `bytes[start..end]` contains only whitespace and comments.
pub fn is_snowflake_blank(bytes: &[u8]) -> bool {
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index].is_ascii_whitespace() {
            index += 1;
            continue;
        }
        match scan_snowflake_span(bytes, index) {
            Some(span) if span.kind == SnowflakeSpanKind::Comment => {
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

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

fn dollar_quote_allowed_at(bytes: &[u8], start: usize) -> bool {
    start == 0 || !is_word_byte(bytes[start - 1])
}

/// Snowflake accepts Unicode curly single and double quotes as quote characters. Treat them as
/// ambiguous regions so read-only callers reject them rather than disagreeing with the server.
fn curly_quote_span(bytes: &[u8], start: usize) -> Option<SnowflakeSpan> {
    let triple = bytes.get(start..start + 3)?;
    let kind = match triple {
        [0xE2, 0x80, 0x98 | 0x99] => SnowflakeSpanKind::String,
        [0xE2, 0x80, 0x9C | 0x9D] => SnowflakeSpanKind::QuotedIdent,
        _ => return None,
    };
    Some(SnowflakeSpan {
        kind,
        end: start + 3,
        closed: true,
        ambiguous: true,
    })
}

fn line_comment(bytes: &[u8], body: usize) -> SnowflakeSpan {
    let end = bytes[body..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |offset| body + offset);
    SnowflakeSpan {
        kind: SnowflakeSpanKind::Comment,
        end,
        closed: true,
        ambiguous: false,
    }
}

fn block_comment(bytes: &[u8], start: usize) -> SnowflakeSpan {
    let mut index = start + 2;
    let mut ambiguous = false;
    while index + 1 < bytes.len() {
        if bytes[index] == b'/' && bytes[index + 1] == b'*' {
            ambiguous = true;
            index += 2;
            continue;
        }
        if bytes[index] == b'*' && bytes[index + 1] == b'/' {
            return SnowflakeSpan {
                kind: SnowflakeSpanKind::Comment,
                end: index + 2,
                closed: true,
                ambiguous,
            };
        }
        index += 1;
    }
    SnowflakeSpan {
        kind: SnowflakeSpanKind::Comment,
        end: bytes.len(),
        closed: false,
        ambiguous,
    }
}

fn single_quoted(bytes: &[u8], start: usize) -> SnowflakeSpan {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\\' => {
                // Backslash escapes the next byte. A trailing backslash leaves the string open.
                index += 2;
                continue;
            }
            b'\'' => {
                if bytes.get(index + 1) == Some(&b'\'') {
                    index += 2;
                    continue;
                }
                return SnowflakeSpan {
                    kind: SnowflakeSpanKind::String,
                    end: index + 1,
                    closed: true,
                    ambiguous: false,
                };
            }
            _ => index += 1,
        }
    }
    SnowflakeSpan {
        kind: SnowflakeSpanKind::String,
        end: bytes.len(),
        closed: false,
        ambiguous: false,
    }
}

fn double_quoted(bytes: &[u8], start: usize) -> SnowflakeSpan {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'"' {
            if bytes.get(index + 1) == Some(&b'"') {
                index += 2;
                continue;
            }
            return SnowflakeSpan {
                kind: SnowflakeSpanKind::QuotedIdent,
                end: index + 1,
                closed: true,
                ambiguous: false,
            };
        }
        index += 1;
    }
    SnowflakeSpan {
        kind: SnowflakeSpanKind::QuotedIdent,
        end: bytes.len(),
        closed: false,
        ambiguous: false,
    }
}

fn dollar_quoted(bytes: &[u8], start: usize) -> Option<SnowflakeSpan> {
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
            return Some(SnowflakeSpan {
                kind: SnowflakeSpanKind::String,
                end: index + delimiter_len,
                closed: true,
                ambiguous: !valid_word_tag,
            });
        }
        index += 1;
    }
    Some(SnowflakeSpan {
        kind: SnowflakeSpanKind::String,
        end: bytes.len(),
        closed: false,
        ambiguous: !valid_word_tag,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(sql: &str, start: usize) -> SnowflakeSpan {
        scan_snowflake_span(sql.as_bytes(), start).expect("span")
    }

    #[test]
    fn comments_and_strings_span_to_their_end() {
        assert_eq!(span("-- a\nSELECT", 0).end, 4);
        assert_eq!(span("// a\nSELECT", 0).end, 4);
        assert_eq!(span("/* a */ x", 0).end, 7);
        assert_eq!(span("'a''b' x", 0).end, 6);
        assert_eq!(span("'a\\'b' x", 0).end, 6);
        assert_eq!(span("\"a\"\"b\" x", 0).end, 6);
    }

    #[test]
    fn dollar_quotes_start_at_token_boundaries() {
        assert_eq!(span("$$a;b$$ x", 0).end, 7);
        assert_eq!(span("$tag$a;b$tag$ x", 0).end, 13);
        assert!(scan_snowflake_span(b"a$$b", 1).is_none());
    }

    #[test]
    fn unclosed_and_nested_regions_are_reported() {
        assert!(!span("'abc", 0).closed);
        assert!(!span("\"abc", 0).closed);
        assert!(!span("/* abc", 0).closed);
        assert!(span("/* a /* b */ c */", 0).ambiguous);
        assert!(span("$bad-tag$a$bad-tag$", 0).ambiguous);
    }

    #[test]
    fn blank_text_allows_only_comments_and_whitespace() {
        assert!(is_snowflake_blank(b"  -- one\n /* two */ "));
        assert!(!is_snowflake_blank(b"  -- one\n SELECT 1"));
    }
}
