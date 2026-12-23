//! Theme-aware syntax highlighting shared by read-only preview panels.
//!
//! Language detection lives in this module so MinIO objects, RabbitMQ messages, Redis values and
//! Kubernetes manifests all choose the same grammar and preview formatting.

use gpui_kit::component::{
    Theme,
    highlighter::{GrammarConfig, LanguageRegistry, SyntaxHighlighter},
};
use gpui_kit::{HighlightStyle, StyledText};

use std::ops::Range;
use std::sync::Once;

/// T-SQL highlight query compiled against `tree-sitter-tsql`'s grammar.
const TSQL_HIGHLIGHTS_QUERY: &str = include_str!("tsql_highlights.scm");

/// Registers T-SQL and any future extra grammars in `gpui-component`'s global registry.
///
/// Idempotent: every entry point that can parse or highlight SQL calls this before using the
/// grammar, and the `Once` keeps repeated calls cheap.
pub fn ensure_languages_registered() {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        let language = tree_sitter::Language::new(tree_sitter_tsql::LANGUAGE);
        let config =
            GrammarConfig::new("tsql", language, Vec::new(), TSQL_HIGHLIGHTS_QUERY, "", "");
        LanguageRegistry::singleton().register("tsql", &config);
    });
}

/// JSON previews are pretty-printed only up to this size; larger bodies stay fast and untouched.
const MAX_PRETTY_JSON_BYTES: usize = 512 * 1024;

/// Bodies above this size are rendered as plain text instead of being parsed on the UI thread.
const MAX_HIGHLIGHT_BYTES: usize = 256 * 1024;

/// Maps a language name to the grammar registered in `gpui-component`.
fn language_for_extension(extension: &str) -> Option<&'static str> {
    match extension {
        "json" | "jsonl" | "jsonc" => Some("json"),
        "yml" | "yaml" => Some("yaml"),
        "xml" | "html" | "htm" | "svg" | "csproj" | "xslt" => Some("html"),
        "sql" => Some("sql"),
        "toml" => Some("toml"),
        "md" | "markdown" => Some("markdown"),
        "sh" | "bash" | "zsh" => Some("bash"),
        "py" => Some("python"),
        "js" | "mjs" | "cjs" => Some("javascript"),
        "ts" | "mts" => Some("typescript"),
        _ => None,
    }
}

/// Detects the highlight language of an object, key or message body.
///
/// The file name and MIME type are checked first. As a fallback, a body that starts with `{` or
/// `[` and parses as JSON is treated as JSON.
pub fn detect_language(
    name: Option<&str>,
    content_type: Option<&str>,
    body: &str,
) -> Option<&'static str> {
    if let Some(name) = name {
        let file_name = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if let Some((_, extension)) = file_name.rsplit_once('.') {
            let extension = extension.to_ascii_lowercase();
            if let Some(language) = language_for_extension(&extension) {
                return Some(language);
            }
        }
    }

    if let Some(content_type) = content_type {
        let mime = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if mime == "application/json" || mime.ends_with("+json") || mime.ends_with("/json") {
            return Some("json");
        }
        if mime.contains("yaml") || mime.contains("yml") {
            return Some("yaml");
        }
        if mime.contains("xml") || mime.contains("html") {
            return Some("html");
        }
        if mime.contains("sql") {
            return Some("sql");
        }
    }

    let trimmed = body.trim_start();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<serde_json::Value>(body).is_ok()
    {
        return Some("json");
    }

    None
}

/// Formats a preview body for display, pretty-printing small JSON documents.
///
/// Other languages, oversized JSON and invalid JSON are returned unchanged.
pub fn format_preview_body(lang: Option<&str>, body: &str) -> String {
    if lang != Some("json") || body.len() > MAX_PRETTY_JSON_BYTES {
        return body.to_string();
    }
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| body.to_string()),
        Err(_) => body.to_string(),
    }
}

/// Computes highlight spans for `text` using `lang` and the theme's active syntax palette.
fn highlight_spans(text: &str, lang: &str, theme: &Theme) -> Vec<(Range<usize>, HighlightStyle)> {
    ensure_languages_registered();
    if text.is_empty() || text.len() > MAX_HIGHLIGHT_BYTES {
        return Vec::new();
    }

    let mut highlighter = SyntaxHighlighter::new(lang);
    let rope = gpui_kit::component::Rope::from(text);
    highlighter.update(None, &rope, None);
    highlighter
        .styles(&(0..text.len()), theme.highlight_theme.as_ref())
        .into_iter()
        .filter(|(span, _)| {
            span.start < span.end
                && span.end <= text.len()
                && text.is_char_boundary(span.start)
                && text.is_char_boundary(span.end)
        })
        .collect()
}

/// Highlights `text` for `lang` with the theme's syntax colors.
///
/// Bodies larger than 256 KiB are returned as plain text to keep rendering responsive.
pub fn highlight_text(text: &str, lang: &str, theme: &Theme) -> StyledText {
    ensure_languages_registered();
    if text.is_empty() || text.len() > MAX_HIGHLIGHT_BYTES {
        return StyledText::new(text.to_string());
    }
    let highlights = highlight_spans(text, lang, theme);
    StyledText::new(text.to_string()).with_highlights(highlights)
}

#[cfg(test)]
mod tests {
    use std::ops::Range;
    use std::rc::Rc;

    use gpui_kit::HighlightStyle;
    use gpui_kit::component::{Theme, ThemeConfig};

    use super::{
        TSQL_HIGHLIGHTS_QUERY, detect_language, format_preview_body, highlight_spans,
        highlight_text,
    };

    #[test]
    fn detects_languages_from_file_extensions() {
        let cases = [
            ("config.json", "json"),
            ("events.jsonl", "json"),
            ("settings.jsonc", "json"),
            ("deployment.yml", "yaml"),
            ("values.YAML", "yaml"),
            ("manifest.xml", "html"),
            ("index.html", "html"),
            ("page.htm", "html"),
            ("icon.svg", "html"),
            ("app.csproj", "html"),
            ("style.xslt", "html"),
            ("query.sql", "sql"),
            ("Cargo.toml", "toml"),
            ("README.md", "markdown"),
            ("notes.markdown", "markdown"),
            ("deploy.sh", "bash"),
            ("profile.bash", "bash"),
            ("init.zsh", "bash"),
            ("worker.py", "python"),
            ("main.js", "javascript"),
            ("module.mjs", "javascript"),
            ("legacy.cjs", "javascript"),
            ("client.ts", "typescript"),
            ("entry.mts", "typescript"),
        ];
        for (name, expected) in cases {
            assert_eq!(
                detect_language(Some(name), None, ""),
                Some(expected),
                "extension of {name}"
            );
        }
        assert_eq!(detect_language(Some("archive.bin"), None, "plain"), None);
    }

    #[test]
    fn detects_languages_from_content_types() {
        assert_eq!(
            detect_language(None, Some("application/json; charset=utf-8"), ""),
            Some("json")
        );
        assert_eq!(
            detect_language(None, Some("application/problem+json"), ""),
            Some("json")
        );
        assert_eq!(
            detect_language(None, Some("application/yaml"), ""),
            Some("yaml")
        );
        assert_eq!(detect_language(None, Some("text/x-yaml"), ""), Some("yaml"));
        assert_eq!(
            detect_language(None, Some("application/xml"), ""),
            Some("html")
        );
        assert_eq!(detect_language(None, Some("text/html"), ""), Some("html"));
        assert_eq!(
            detect_language(None, Some("application/sql"), ""),
            Some("sql")
        );
        assert_eq!(
            detect_language(None, Some("application/octet-stream"), "plain"),
            None
        );
    }

    #[test]
    fn sniffs_json_bodies_without_a_name_or_content_type() {
        assert_eq!(
            detect_language(None, None, "  {\"name\":\"kestrel\"}"),
            Some("json")
        );
        assert_eq!(detect_language(None, None, "\n[1, 2, 3]"), Some("json"));
        assert_eq!(detect_language(None, None, "{ invalid"), None);
        assert_eq!(detect_language(None, None, "42"), None);
        assert_eq!(detect_language(None, None, "plain text"), None);
    }

    #[test]
    fn pretty_prints_compact_json_and_leaves_other_bodies_untouched() {
        let compact = r#"{"name":"kestrel","ports":[80,443],"enabled":true}"#;
        assert_eq!(
            format_preview_body(Some("json"), compact),
            "{\n  \"name\": \"kestrel\",\n  \"ports\": [\n    80,\n    443\n  ],\n  \"enabled\": true\n}"
        );
        assert_eq!(format_preview_body(Some("json"), "{ invalid"), "{ invalid");
        assert_eq!(
            format_preview_body(Some("yaml"), "apiVersion: v1\nkind: Pod"),
            "apiVersion: v1\nkind: Pod"
        );
        assert_eq!(format_preview_body(None, compact), compact);
    }

    fn test_dark_theme() -> Theme {
        let config: ThemeConfig = serde_json::from_str(include_str!("../assets/kestrel-dark.json"))
            .expect("the embedded Kestrel Dark theme parses");
        let config = Rc::new(config);
        let mut theme = Theme::default();
        theme.apply_config(&config);
        theme
    }

    fn assert_json_token_colors_are_distinct(theme: &Theme, require_all_distinct: bool) {
        let json = r#"{"name":"kestrel","port":8080,"enabled":true,"missing":null}"#;
        let spans = highlight_spans(json, "json", theme);
        assert!(!spans.is_empty(), "highlighting JSON must produce spans");

        let color_of = |needle: &str| {
            let start = json.find(needle).expect("the sample contains the token");
            let (_, style) = spans
                .iter()
                .find(|(range, _)| range.start <= start && start < range.end)
                .unwrap_or_else(|| panic!("no highlight span covers {needle:?}"));
            style
                .color
                .unwrap_or_else(|| panic!("{needle:?} must have a syntax color"))
        };

        let property = color_of("name");
        let string = color_of("kestrel");
        let number = color_of("8080");
        let boolean = color_of("true");

        let tokens = [
            ("property", property),
            ("string", string),
            ("number", number),
            ("boolean", boolean),
        ];
        for (index, (left_name, left)) in tokens.iter().enumerate() {
            for (right_name, right) in &tokens[index + 1..] {
                assert_ne!(
                    left, right,
                    "{left_name} and {right_name} must use distinct syntax colors"
                );
            }
        }
        if require_all_distinct {
            let null = color_of("null");
            for (name, color) in tokens {
                assert_ne!(color, null, "null and {name} must use distinct colors");
            }
        }
    }

    #[test]
    fn json_highlights_are_colored_distinctly_in_light_and_dark_themes() {
        let light = Theme::default();
        assert_json_token_colors_are_distinct(&light, false);

        let dark = test_dark_theme();
        assert_json_token_colors_are_distinct(&dark, true);

        // The returned element wraps the same highlight spans for rendering.
        let styled = highlight_text(r#"{"name":"kestrel"}"#, "json", &dark);
        drop(styled);
    }

    fn assert_tsql_parses_without_errors(source: &str) {
        let language = tree_sitter::Language::new(tree_sitter_tsql::LANGUAGE);
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&language)
            .expect("the T-SQL grammar loads into a parser");
        let tree = parser
            .parse(source, None)
            .expect("the T-SQL parser produces a tree");
        assert!(
            !tree.root_node().has_error(),
            "the T-SQL grammar must parse {source:?} without error nodes"
        );
    }

    fn tsql_token_color(
        text: &str,
        spans: &[(Range<usize>, HighlightStyle)],
        token: &str,
    ) -> Option<gpui_kit::Hsla> {
        let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let start = text
            .match_indices(token)
            .find_map(|(start, _)| {
                let before = text[..start].chars().next_back();
                let after = text[start + token.len()..].chars().next();
                (!is_word(before) && !is_word(after)).then_some(start)
            })
            .unwrap_or_else(|| panic!("sample contains token {token:?}"));
        let end = start + token.len();
        spans
            .iter()
            .find(|(range, _)| range.start <= start && end <= range.end)
            .unwrap_or_else(|| panic!("no highlight span covers {token:?}"))
            .1
            .color
    }

    fn syntax_color(theme: &Theme, name: &str) -> gpui_kit::Hsla {
        theme
            .highlight_theme
            .style(name)
            .and_then(|style| style.color)
            .unwrap_or_else(|| panic!("the theme defines a syntax color for {name}"))
    }

    #[test]
    fn tsql_highlight_query_compiles_and_captures_map_to_theme_keys() {
        let language = tree_sitter::Language::new(tree_sitter_tsql::LANGUAGE);
        let query = tree_sitter::Query::new(&language, TSQL_HIGHLIGHTS_QUERY)
            .expect("the T-SQL highlight query compiles against tree-sitter-tsql");
        assert!(query.pattern_count() > 0);
        let theme = test_dark_theme();
        for name in query.capture_names() {
            assert!(
                theme.highlight_theme.style(name).is_some(),
                "capture @{name} must map to a syntax key in the theme"
            );
        }
    }

    #[test]
    fn tsql_highlights_keywords_after_top_limit_without_dropping() {
        let sql = "SELECT TOP 100 * FROM dbo.OBOP_ORDER ORDER BY ID DESC";
        assert_tsql_parses_without_errors(sql);
        let theme = test_dark_theme();
        let spans = highlight_spans(sql, "tsql", &theme);
        let keyword = syntax_color(&theme, "keyword");
        let number = syntax_color(&theme, "number");
        for token in ["SELECT", "TOP", "FROM", "ORDER", "BY", "DESC"] {
            assert_eq!(
                tsql_token_color(sql, &spans, token),
                Some(keyword),
                "{token} must keep its keyword highlight after TOP 100"
            );
        }
        assert_eq!(tsql_token_color(sql, &spans, "100"), Some(number));
    }

    #[test]
    fn tsql_highlights_brackets_hints_functions_and_comments() {
        let sql =
            "SELECT TOP (50) [ID], GETDATE() FROM [dbo].[OBOP_ORDER] WITH (NOLOCK) -- note\nGO";
        assert_tsql_parses_without_errors(sql);
        let theme = test_dark_theme();
        let spans = highlight_spans(sql, "tsql", &theme);
        let keyword = syntax_color(&theme, "keyword");
        for token in ["SELECT", "TOP", "FROM", "WITH", "NOLOCK", "GO"] {
            assert_eq!(
                tsql_token_color(sql, &spans, token),
                Some(keyword),
                "{token} must be highlighted as a keyword"
            );
        }
        assert_eq!(
            tsql_token_color(sql, &spans, "50"),
            Some(syntax_color(&theme, "number"))
        );
        assert_eq!(
            tsql_token_color(sql, &spans, "-- note"),
            Some(syntax_color(&theme, "comment"))
        );
        assert_eq!(
            tsql_token_color(sql, &spans, "GETDATE"),
            Some(syntax_color(&theme, "function"))
        );
        let property = Some(syntax_color(&theme, "property"));
        assert_eq!(tsql_token_color(sql, &spans, "[ID]"), property);
        assert_eq!(
            tsql_token_color(sql, &spans, "[dbo].[OBOP_ORDER]"),
            property
        );
    }

    #[test]
    fn tsql_highlights_types_variables_strings_and_constants() {
        let sql = "DECLARE @name NVARCHAR(50) = N'kestrel';\nSELECT COUNT(*) FROM dbo.Items WHERE Id = 1 AND Name IS NOT NULL;";
        assert_tsql_parses_without_errors(sql);
        let theme = test_dark_theme();
        let spans = highlight_spans(sql, "tsql", &theme);
        assert_eq!(
            tsql_token_color(sql, &spans, "@name"),
            Some(syntax_color(&theme, "variable"))
        );
        assert_eq!(
            tsql_token_color(sql, &spans, "NVARCHAR"),
            Some(syntax_color(&theme, "type"))
        );
        assert_eq!(
            tsql_token_color(sql, &spans, "COUNT"),
            Some(syntax_color(&theme, "function"))
        );
        assert_eq!(
            tsql_token_color(sql, &spans, "N'kestrel'"),
            Some(syntax_color(&theme, "string"))
        );
        assert_eq!(
            tsql_token_color(sql, &spans, "NULL"),
            Some(syntax_color(&theme, "constant"))
        );
        let keyword = Some(syntax_color(&theme, "keyword"));
        for token in ["WHERE", "AND", "IS", "NOT"] {
            assert_eq!(tsql_token_color(sql, &spans, token), keyword);
        }
    }
}
