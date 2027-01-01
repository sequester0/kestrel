//! Small SQL text helpers shared by providers and the UI.
//!
//! The functions here only handle identifier quoting and preview statements. They are not a SQL
//! parser and must never be used to interpolate user supplied values.

use crate::clickhouse_lex::{ClickHouseSpanKind, scan_clickhouse_span};
use crate::mysql_lex::{MySqlSpanKind, scan_mysql_span};
use crate::provider::TableRef;
use crate::sql_guard::Dialect;

/// Quotes a SQL identifier with double quotes, doubling any embedded double quote.
///
/// Postgres folds unquoted identifiers to lower case, so every generated statement quotes the
/// identifier to preserve the exact server-side name.
pub fn quote_ident(ident: &str) -> String {
    let mut quoted = String::with_capacity(ident.len() + 2);
    quoted.push('"');
    for character in ident.chars() {
        if character == '"' {
            quoted.push('"');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

/// Quotes a T-SQL identifier with brackets, doubling embedded `]` characters.
pub fn quote_tsql_ident(ident: &str) -> String {
    let mut quoted = String::with_capacity(ident.len() + 2);
    quoted.push('[');
    for character in ident.chars() {
        if character == ']' {
            quoted.push(']');
        }
        quoted.push(character);
    }
    quoted.push(']');
    quoted
}

/// Quotes a MySQL identifier with backticks, doubling embedded backticks.
pub fn quote_mysql_ident(ident: &str) -> String {
    format!("`{}`", ident.replace('`', "``"))
}

/// Quotes a ClickHouse identifier with backticks, escaping backslashes and doubling backticks.
pub fn quote_clickhouse_ident(ident: &str) -> String {
    format!("`{}`", ident.replace('\\', "\\\\").replace('`', "``"))
}

/// Builds `SELECT * FROM <table> LIMIT <limit>` with quoted identifiers.
pub fn select_preview(table: &TableRef, limit: usize) -> String {
    match &table.schema {
        Some(schema) => format!(
            "SELECT * FROM {}.{} LIMIT {limit}",
            quote_ident(schema),
            quote_ident(&table.name)
        ),
        None => format!("SELECT * FROM {} LIMIT {limit}", quote_ident(&table.name)),
    }
}

/// Builds the dialect-appropriate table preview statement.
///
/// Postgres and MySQL use `LIMIT`, while SQL Server uses `TOP (n)`. Each dialect quotes identifiers
/// its own way.
pub fn select_preview_dialect(table: &TableRef, limit: usize, dialect: Dialect) -> String {
    match dialect {
        Dialect::Postgres => select_preview(table, limit),
        Dialect::TSql => match &table.schema {
            Some(schema) => format!(
                "SELECT TOP ({limit}) * FROM {}.{}",
                quote_tsql_ident(schema),
                quote_tsql_ident(&table.name)
            ),
            None => format!(
                "SELECT TOP ({limit}) * FROM {}",
                quote_tsql_ident(&table.name)
            ),
        },
        Dialect::MySql => match &table.schema {
            Some(schema) => format!(
                "SELECT * FROM {}.{} LIMIT {limit}",
                quote_mysql_ident(schema),
                quote_mysql_ident(&table.name)
            ),
            None => format!(
                "SELECT * FROM {} LIMIT {limit}",
                quote_mysql_ident(&table.name)
            ),
        },
        Dialect::ClickHouse => match &table.schema {
            Some(schema) => format!(
                "SELECT * FROM {}.{} LIMIT {limit}",
                quote_clickhouse_ident(schema),
                quote_clickhouse_ident(&table.name)
            ),
            None => format!(
                "SELECT * FROM {} LIMIT {limit}",
                quote_clickhouse_ident(&table.name)
            ),
        },
    }
}

/// Parses a possibly qualified object name into one to three identifier parts.
///
/// Leading/trailing whitespace and a single optional trailing `;` are ignored. Parts may be bare
/// identifiers, double-quoted identifiers (with `""` escapes), or, for [`Dialect::TSql`],
/// bracket-quoted identifiers (with `]]` escapes). [`Dialect::MySql`] quotes identifiers with
/// backticks and treats double quotes as strings, so those are rejected. [`Dialect::ClickHouse`]
/// accepts both backticks and double quotes and preserves bare identifier case. Bare identifiers
/// follow the SQL folding rules: PostgreSQL folds them to lower case while quoted identifiers keep
/// their exact spelling. Anything else, including whitespace around dots or more than three parts,
/// is rejected.
pub fn parse_object_name(raw: &str, dialect: Dialect) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    let trimmed = match trimmed.strip_suffix(';') {
        Some(rest) => rest.trim_end(),
        None => trimmed,
    };
    if trimmed.is_empty() {
        return None;
    }

    let mut parts = Vec::new();
    let mut rest = trimmed;
    loop {
        if parts.len() == 3 {
            return None;
        }
        let (part, tail) = parse_identifier_part(rest, dialect)?;
        parts.push(part);
        if tail.is_empty() {
            return Some(parts);
        }
        let after_dot = tail.strip_prefix('.')?;
        if after_dot.is_empty() {
            return None;
        }
        rest = after_dot;
    }
}

fn parse_identifier_part(input: &str, dialect: Dialect) -> Option<(String, &str)> {
    let first = input.chars().next()?;
    match first {
        '"' if dialect != Dialect::MySql => parse_quoted_part(input, '"', '"'),
        '`' if matches!(dialect, Dialect::MySql | Dialect::ClickHouse) => {
            parse_quoted_part(input, '`', '`')
        }
        '[' if dialect == Dialect::TSql => parse_quoted_part(input, '[', ']'),
        ch if is_bare_identifier_start(ch, dialect) => {
            let end = input
                .char_indices()
                .find(|(_, next)| !is_bare_identifier_continue(*next, dialect))
                .map(|(index, _)| index)
                .unwrap_or(input.len());
            let part = &input[..end];
            let part = match dialect {
                Dialect::Postgres => part.to_lowercase(),
                Dialect::TSql | Dialect::MySql | Dialect::ClickHouse => part.to_string(),
            };
            Some((part, &input[end..]))
        }
        _ => None,
    }
}

fn parse_quoted_part(input: &str, open: char, close: char) -> Option<(String, &str)> {
    let mut chars = input.char_indices().peekable();
    let (_, first) = chars.next()?;
    if first != open {
        return None;
    }

    let mut value = String::new();
    while let Some((index, ch)) = chars.next() {
        if ch == close {
            if let Some(&(_, next)) = chars.peek()
                && next == close
            {
                chars.next();
                value.push(close);
                continue;
            }
            if value.is_empty() {
                return None;
            }
            let end = index + ch.len_utf8();
            return Some((value, &input[end..]));
        }
        value.push(ch);
    }
    None
}

fn is_bare_identifier_start(ch: char, dialect: Dialect) -> bool {
    ch.is_alphabetic() || ch == '_' || (dialect == Dialect::TSql && matches!(ch, '#' | '@'))
}

fn is_bare_identifier_continue(ch: char, dialect: Dialect) -> bool {
    ch.is_alphanumeric()
        || matches!(ch, '_' | '$')
        || (!matches!(dialect, Dialect::MySql | Dialect::ClickHouse) && ch == '#')
        || (dialect == Dialect::TSql && ch == '@')
}

#[derive(Debug)]
struct IdentToken {
    start: usize,
    end: usize,
}

/// Returns the byte range of the (possibly qualified) identifier at `byte_offset` in `sql`.
///
/// The scan skips single-quoted strings, `--` line comments and `/* ... */` block comments; an
/// offset inside any of those yields `None`. MySQL and ClickHouse text follows the rules of
/// [`crate::mysql_lex`] and [`crate::clickhouse_lex`]. The caret may sit inside an identifier or
/// directly after its last character. The returned slice always parses with [`parse_object_name`].
pub fn identifier_at(
    sql: &str,
    byte_offset: usize,
    dialect: Dialect,
) -> Option<std::ops::Range<usize>> {
    if byte_offset > sql.len() || !sql.is_char_boundary(byte_offset) {
        return None;
    }

    let bytes = sql.as_bytes();
    let mut tokens: Vec<IdentToken> = Vec::new();
    let mut forbidden: Vec<std::ops::Range<usize>> = Vec::new();
    let mut index = 0;

    while index < bytes.len() {
        if dialect == Dialect::MySql
            && let Some(span) = scan_mysql_span(bytes, index)
        {
            if span.kind == MySqlSpanKind::QuotedIdent && span.closed {
                tokens.push(IdentToken {
                    start: index,
                    end: span.end,
                });
            } else {
                forbidden.push(index..span.end);
            }
            index = span.end;
            continue;
        }

        if dialect == Dialect::ClickHouse
            && let Some(span) = scan_clickhouse_span(bytes, index)
        {
            if span.kind == ClickHouseSpanKind::QuotedIdent && span.closed && !span.ambiguous {
                tokens.push(IdentToken {
                    start: index,
                    end: span.end,
                });
            } else {
                forbidden.push(index..span.end);
            }
            index = span.end;
            continue;
        }

        let byte = bytes[index];
        match byte {
            b'\'' => {
                let start = index;
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\'' {
                        if bytes.get(index + 1) == Some(&b'\'') {
                            index += 2;
                        } else {
                            index += 1;
                            break;
                        }
                    } else {
                        index += 1;
                    }
                }
                forbidden.push(start..index);
            }
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                let start = index;
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                forbidden.push(start..index);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                let start = index;
                index += 2;
                while index < bytes.len() {
                    if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                        index += 2;
                        break;
                    }
                    index += 1;
                }
                forbidden.push(start..index);
            }
            b'"' => {
                if let Some(end) = scan_quoted_identifier(sql, index, b'"') {
                    tokens.push(IdentToken { start: index, end });
                    index = end;
                } else {
                    forbidden.push(index..sql.len());
                    index = sql.len();
                }
            }
            b'[' if dialect == Dialect::TSql => {
                if let Some(end) = scan_quoted_identifier(sql, index, b']') {
                    tokens.push(IdentToken { start: index, end });
                    index = end;
                } else {
                    forbidden.push(index..sql.len());
                    index = sql.len();
                }
            }
            _ => {
                let ch = sql[index..].chars().next()?;
                if is_bare_identifier_start(ch, dialect) {
                    let start = index;
                    index += ch.len_utf8();
                    while index < bytes.len() {
                        let next = sql[index..].chars().next()?;
                        if !is_bare_identifier_continue(next, dialect) {
                            break;
                        }
                        index += next.len_utf8();
                    }
                    tokens.push(IdentToken { start, end: index });
                } else {
                    index += ch.len_utf8();
                }
            }
        }
    }

    if forbidden.iter().any(|span| span.contains(&byte_offset)) {
        return None;
    }

    let mut groups: Vec<Vec<IdentToken>> = Vec::new();
    for token in tokens {
        let connects = groups
            .last()
            .and_then(|group| group.last())
            .is_some_and(|previous| {
                bytes.get(previous.end) == Some(&b'.') && previous.end + 1 == token.start
            });
        if connects {
            if let Some(last) = groups.last_mut() {
                last.push(token);
            }
        } else {
            groups.push(vec![token]);
        }
    }

    for group in &groups {
        let Some(first) = group.first() else {
            continue;
        };
        let Some(last) = group.last() else {
            continue;
        };
        if byte_offset < first.start || byte_offset > last.end {
            continue;
        }

        let max_len = group.len().min(3);
        for allow_end in [false, true] {
            for len in (1..=max_len).rev() {
                for start_index in 0..=(group.len() - len) {
                    let window = &group[start_index..start_index + len];
                    let start = window[0].start;
                    let end = window[len - 1].end;
                    let matches = if allow_end {
                        start <= byte_offset && byte_offset <= end
                    } else {
                        start <= byte_offset && byte_offset < end
                    };
                    if matches && parse_object_name(&sql[start..end], dialect).is_some() {
                        return Some(start..end);
                    }
                }
            }
        }
        return None;
    }

    None
}

fn scan_quoted_identifier(sql: &str, start: usize, close: u8) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == close {
            if bytes.get(index + 1) == Some(&close) {
                index += 2;
            } else {
                return Some(index + 1);
            }
        } else {
            index += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(schema: Option<&str>, name: &str) -> TableRef {
        TableRef {
            schema: schema.map(str::to_string),
            name: name.to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        }
    }

    #[test]
    fn quotes_plain_identifiers() {
        assert_eq!(quote_ident("users"), "\"users\"");
        assert_eq!(quote_ident("MixedCase"), "\"MixedCase\"");
        assert_eq!(quote_ident("with space"), "\"with space\"");
        assert_eq!(quote_ident("türkçe"), "\"türkçe\"");
    }

    #[test]
    fn doubles_embedded_quotes() {
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_ident("\""), "\"\"\"\"");
        assert_eq!(quote_ident("weird\"\"name"), "\"weird\"\"\"\"name\"");
    }

    #[test]
    fn preview_includes_schema_when_present() {
        assert_eq!(
            select_preview(&table(Some("public"), "users"), 100),
            "SELECT * FROM \"public\".\"users\" LIMIT 100"
        );
    }

    #[test]
    fn preview_omits_missing_schema() {
        assert_eq!(
            select_preview(&table(None, "users"), 10),
            "SELECT * FROM \"users\" LIMIT 10"
        );
    }

    #[test]
    fn preview_quotes_both_parts() {
        assert_eq!(
            select_preview(&table(Some("my schema"), "we\"ird"), 5),
            "SELECT * FROM \"my schema\".\"we\"\"ird\" LIMIT 5"
        );
    }

    #[test]
    fn tsql_identifiers_use_brackets_and_escape_closing_brackets() {
        assert_eq!(quote_tsql_ident("users"), "[users]");
        assert_eq!(quote_tsql_ident("we]ird"), "[we]]ird]");
        assert_eq!(quote_tsql_ident("a]]b"), "[a]]]]b]");
    }

    #[test]
    fn dialect_preview_uses_matching_syntax() {
        let qualified = table(Some("dbo"), "we]ird");
        assert_eq!(
            select_preview_dialect(&qualified, 25, Dialect::TSql),
            "SELECT TOP (25) * FROM [dbo].[we]]ird]"
        );
        assert_eq!(
            select_preview_dialect(&qualified, 25, Dialect::Postgres),
            "SELECT * FROM \"dbo\".\"we]ird\" LIMIT 25"
        );
        assert_eq!(
            select_preview_dialect(&table(None, "users"), 10, Dialect::TSql),
            "SELECT TOP (10) * FROM [users]"
        );
    }

    fn parts(items: &[&str]) -> Option<Vec<String>> {
        Some(items.iter().map(|item| (*item).to_string()).collect())
    }

    #[test]
    fn parse_object_name_accepts_bare_and_qualified_names() {
        assert_eq!(
            parse_object_name("users", Dialect::Postgres),
            parts(&["users"])
        );
        assert_eq!(
            parse_object_name(" dbo.OBOP_ORDER ; ", Dialect::TSql),
            parts(&["dbo", "OBOP_ORDER"])
        );
        assert_eq!(
            parse_object_name("app.dbo.orders", Dialect::Postgres),
            parts(&["app", "dbo", "orders"])
        );
        assert_eq!(
            parse_object_name("_x$1#y", Dialect::Postgres),
            parts(&["_x$1#y"])
        );
    }

    #[test]
    fn parse_object_name_handles_quoted_identifiers() {
        assert_eq!(
            parse_object_name("\"a\".\"b\"", Dialect::Postgres),
            parts(&["a", "b"])
        );
        assert_eq!(
            parse_object_name("\"my schema\".\"a\"\"b\"", Dialect::Postgres),
            parts(&["my schema", "a\"b"])
        );
        assert_eq!(
            parse_object_name("[dbo].[Orders]", Dialect::TSql),
            parts(&["dbo", "Orders"])
        );
        assert_eq!(
            parse_object_name("[dbo].[we]]ird]", Dialect::TSql),
            parts(&["dbo", "we]ird"])
        );
        assert_eq!(
            parse_object_name("\"a.b\"", Dialect::Postgres),
            parts(&["a.b"])
        );
        assert_eq!(
            parse_object_name("\"a\".\"b\";", Dialect::TSql),
            parts(&["a", "b"])
        );
    }

    #[test]
    fn parse_object_name_folds_unquoted_postgres_identifiers_only() {
        assert_eq!(
            parse_object_name("Users", Dialect::Postgres),
            parts(&["users"])
        );
        assert_eq!(
            parse_object_name("\"Users\"", Dialect::Postgres),
            parts(&["Users"])
        );
        assert_eq!(
            parse_object_name("APP.\"Users\"", Dialect::Postgres),
            parts(&["app", "Users"])
        );
        assert_eq!(parse_object_name("Users", Dialect::TSql), parts(&["Users"]));
        assert_eq!(
            parse_object_name("müşteri", Dialect::Postgres),
            parts(&["müşteri"])
        );
        assert_eq!(
            parse_object_name("dbo.SİPARİŞ", Dialect::TSql),
            parts(&["dbo", "SİPARİŞ"])
        );
        assert_eq!(parse_object_name("#temp", Dialect::TSql), parts(&["#temp"]));
        assert_eq!(parse_object_name("#temp", Dialect::Postgres), None);
    }

    #[test]
    fn parse_object_name_rejects_invalid_input() {
        for dialect in [Dialect::Postgres, Dialect::TSql] {
            for raw in [
                "",
                "   ",
                ";",
                ".",
                ".a",
                "a.",
                "a..b",
                "a.b.c.d",
                "a b",
                "a.b c",
                "a.b;c",
                "a.b;;",
                "\"unterminated",
                "\"a\"\".b",
                "\"\"",
                "1abc",
                "a-b",
                "\"a\"b",
            ] {
                assert_eq!(
                    parse_object_name(raw, dialect),
                    None,
                    "{raw:?} must be rejected for {dialect:?}"
                );
            }
        }

        assert_eq!(parse_object_name("[dbo].[orders]", Dialect::Postgres), None);
        assert_eq!(parse_object_name("[unterminated", Dialect::TSql), None);
        assert_eq!(parse_object_name("[]", Dialect::TSql), None);
    }

    #[test]
    fn identifier_at_finds_qualified_name_in_middle_and_at_end() {
        let sql = "SELECT * FROM dbo.OBOP_ORDER WHERE id = 1";
        let start = sql.find("dbo.").unwrap();
        let end = start + "dbo.OBOP_ORDER".len();

        assert_eq!(
            identifier_at(sql, sql.find("OBOP").unwrap() + 2, Dialect::TSql),
            Some(start..end)
        );
        assert_eq!(identifier_at(sql, start, Dialect::TSql), Some(start..end));
        assert_eq!(identifier_at(sql, end - 1, Dialect::TSql), Some(start..end));
        assert_eq!(identifier_at(sql, end, Dialect::TSql), Some(start..end));
    }

    #[test]
    fn identifier_at_handles_quoted_and_bracketed_names() {
        let sql = "SELECT * FROM \"public\".\"Users\" WHERE x = 1";
        let start = sql.find("\"public\"").unwrap();
        let end = start + "\"public\".\"Users\"".len();
        assert_eq!(
            identifier_at(sql, sql.find("Users").unwrap() + 2, Dialect::Postgres),
            Some(start..end)
        );
        assert_eq!(identifier_at(sql, end, Dialect::Postgres), Some(start..end));

        let trailing = "dbo.orders";
        assert_eq!(
            identifier_at(trailing, trailing.len(), Dialect::TSql),
            Some(0..trailing.len())
        );

        let tsql = "SELECT * FROM [dbo].[we]]ird]";
        let start = tsql.find("[dbo]").unwrap();
        let end = tsql.len();
        assert_eq!(identifier_at(tsql, end, Dialect::TSql), Some(start..end));
    }

    #[test]
    fn identifier_at_handles_unicode_and_tsql_temp_names() {
        let sql = "SELECT * FROM müşteri WHERE 1 = 1";
        let start = sql.find("müşteri").unwrap();
        let end = start + "müşteri".len();
        let caret_inside = sql.find('ü').unwrap();
        assert_eq!(
            identifier_at(sql, caret_inside, Dialect::Postgres),
            Some(start..end)
        );
        assert_eq!(identifier_at(sql, end, Dialect::Postgres), Some(start..end));

        let qualified = "SELECT * FROM dbo.SİPARİŞ";
        let start = qualified.find("dbo.").unwrap();
        let end = qualified.len();
        for dialect in [Dialect::Postgres, Dialect::TSql] {
            let caret_inside = qualified.find('İ').unwrap();
            assert_eq!(
                identifier_at(qualified, caret_inside, dialect),
                Some(start..end),
                "{dialect:?}"
            );
        }

        let temp = "SELECT * INTO #temp FROM dbo.orders";
        let start = temp.find("#temp").unwrap();
        let end = start + "#temp".len();
        let caret_inside = temp.find("tem").unwrap();
        assert_eq!(
            identifier_at(temp, caret_inside, Dialect::TSql),
            Some(start..end)
        );
    }

    #[test]
    fn identifier_at_returns_none_inside_strings_and_comments() {
        let string = "SELECT 'dbo.orders' FROM t";
        assert_eq!(
            identifier_at(
                string,
                string.find("orders").unwrap() + 1,
                Dialect::Postgres
            ),
            None
        );

        let escaped = "SELECT 'it''s dbo.orders'";
        assert_eq!(
            identifier_at(escaped, escaped.find("orders").unwrap(), Dialect::Postgres),
            None
        );

        let line_comment = "-- dbo.orders\nSELECT 1";
        assert_eq!(
            identifier_at(
                line_comment,
                line_comment.find("orders").unwrap(),
                Dialect::TSql
            ),
            None
        );

        let block_comment = "/* dbo.orders */ SELECT 1";
        assert_eq!(
            identifier_at(
                block_comment,
                block_comment.find("orders").unwrap(),
                Dialect::Postgres
            ),
            None
        );

        let marker = "SELECT '/* not a comment */'";
        assert_eq!(
            identifier_at(marker, marker.find("not").unwrap(), Dialect::Postgres),
            None
        );
    }

    #[test]
    fn identifier_at_skips_comments_and_finds_following_identifier() {
        let sql = "-- comment\n/* block */ SELECT s.t FROM x";
        let start = sql.find("s.t").unwrap();
        let end = start + 3;
        assert_eq!(
            identifier_at(sql, start + 1, Dialect::Postgres),
            Some(start..end)
        );
        assert_eq!(identifier_at(sql, end, Dialect::Postgres), Some(start..end));
    }

    #[test]
    fn identifier_at_returns_none_outside_identifiers() {
        let sql = "SELECT * FROM t";
        assert_eq!(identifier_at(sql, 8, Dialect::Postgres), None);
        assert_eq!(identifier_at("   ", 1, Dialect::Postgres), None);
        assert_eq!(identifier_at("dbo..t", 4, Dialect::Postgres), None);
        assert_eq!(identifier_at("dbo.t", 6, Dialect::Postgres), None);
        assert_eq!(identifier_at("dbo.t", 1, Dialect::Postgres), Some(0..5));
    }

    #[test]
    fn mysql_previews_and_names_use_backticks() {
        assert_eq!(quote_mysql_ident("we`ird"), "`we``ird`");
        assert_eq!(
            select_preview_dialect(&table(Some("shop"), "order"), 25, Dialect::MySql),
            "SELECT * FROM `shop`.`order` LIMIT 25"
        );
        assert_eq!(
            select_preview_dialect(&table(None, "order"), 25, Dialect::MySql),
            "SELECT * FROM `order` LIMIT 25"
        );
        assert_eq!(
            parse_object_name("Shop.`or``der`;", Dialect::MySql),
            Some(vec!["Shop".to_string(), "or`der".to_string()])
        );
        assert_eq!(parse_object_name("\"users\"", Dialect::MySql), None);
        assert_eq!(parse_object_name("`users`", Dialect::Postgres), None);
    }

    #[test]
    fn mysql_identifier_lookup_skips_strings_and_comments() {
        let sql = r#"SELECT "users", 'a\'users' FROM `shop`.users # users"#;
        let target = sql.find("`shop`").unwrap();
        assert_eq!(
            identifier_at(sql, target + 8, Dialect::MySql),
            Some(target..target + "`shop`.users".len())
        );
        assert_eq!(
            identifier_at(sql, sql.find("users").unwrap() + 1, Dialect::MySql),
            None
        );
        assert_eq!(identifier_at(sql, sql.len() - 1, Dialect::MySql), None);
    }

    #[test]
    fn clickhouse_previews_and_names_preserve_case_and_accept_both_quotes() {
        assert_eq!(quote_clickhouse_ident("we`ird"), "`we``ird`");
        assert_eq!(quote_clickhouse_ident("we\\ird"), "`we\\\\ird`");
        assert_eq!(quote_clickhouse_ident("we\\`ird"), "`we\\\\``ird`");
        assert_eq!(
            select_preview_dialect(&table(Some("analytics"), "Events"), 25, Dialect::ClickHouse),
            "SELECT * FROM `analytics`.`Events` LIMIT 25"
        );
        assert_eq!(
            select_preview_dialect(
                &table(Some("an\\`alytics"), "E\\`vents"),
                5,
                Dialect::ClickHouse
            ),
            "SELECT * FROM `an\\\\``alytics`.`E\\\\``vents` LIMIT 5"
        );
        assert_eq!(
            parse_object_name("Analytics.`or``der`;", Dialect::ClickHouse),
            Some(vec!["Analytics".to_string(), "or`der".to_string()])
        );
        assert_eq!(
            parse_object_name("\"Analytics\".\"Events\"", Dialect::ClickHouse),
            Some(vec!["Analytics".to_string(), "Events".to_string()])
        );

        let sql = "SELECT `users`, 'a\\'users' FROM `analytics`.Events -- users\n# users";
        let target = sql.find("`analytics`").unwrap();
        assert_eq!(
            identifier_at(sql, target + 8, Dialect::ClickHouse),
            Some(target..target + "`analytics`.Events".len())
        );
        let quoted_start = sql.find("`users`").unwrap();
        assert_eq!(
            identifier_at(sql, quoted_start + 1, Dialect::ClickHouse),
            Some(quoted_start..quoted_start + "`users`".len())
        );
        let string_start = sql.find("'a\\'users'").unwrap();
        assert_eq!(
            identifier_at(sql, string_start + 4, Dialect::ClickHouse),
            None
        );
        assert_eq!(identifier_at(sql, sql.len() - 1, Dialect::ClickHouse), None);
    }
}
