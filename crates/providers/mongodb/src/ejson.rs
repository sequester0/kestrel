//! JSON / Extended JSON (EJSON) conversion helpers shared by the driver provider and the demo.
//!
//! Input is parsed through [`serde_json::Value`] and converted with [`Bson::try_from`], which
//! accepts both canonical and relaxed MongoDB Extended JSON v2 forms. Key order is preserved
//! because `bson` enables `serde_json`'s `preserve_order` feature and [`Document`] stores its
//! entries in an insertion-ordered map.

use kestrel_core::{CoreError, CoreResult, DocumentRow};
use serde_json::Value;

pub use mongodb::bson::{Bson, Document, doc, oid::ObjectId};

/// Parses a JSON/EJSON document object.
pub fn parse_document(input: &str) -> CoreResult<Document> {
    reject_shell_syntax(input)?;
    let value = parse_json_value(input)?;
    let bson = Bson::try_from(value)
        .map_err(|error| CoreError::Query(format!("Invalid Extended JSON: {error}")))?;
    match bson {
        Bson::Document(document) => Ok(document),
        _ => Err(CoreError::Query(
            "MongoDB document must be a JSON object".to_string(),
        )),
    }
}

/// Parses a filtered document string, treating empty or whitespace-only input as `{}`.
pub fn parse_filter(input: &str) -> CoreResult<Document> {
    if input.trim().is_empty() {
        return Ok(Document::new());
    }
    parse_document(input)
}

/// Parses an optional document string (for `sort` / `projection`), treating blank input as
/// absent.
pub fn parse_optional_document(input: Option<&str>) -> CoreResult<Option<Document>> {
    match input.map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => parse_document(text).map(Some),
    }
}

/// Parses one arbitrary JSON/EJSON value, such as a document `_id`.
pub fn parse_value(input: &str) -> CoreResult<Bson> {
    reject_shell_syntax(input)?;
    let value = parse_json_value(input)?;
    Bson::try_from(value)
        .map_err(|error| CoreError::Query(format!("Invalid Extended JSON: {error}")))
}

/// Parses an aggregation pipeline as a JSON array of EJSON stage documents.
pub fn parse_pipeline(input: &str) -> CoreResult<Vec<Document>> {
    reject_shell_syntax(input)?;
    let value = parse_json_value(input)?;
    let Value::Array(items) = value else {
        return Err(CoreError::Query(
            "Aggregation pipeline must be a JSON array of stages".to_string(),
        ));
    };
    let mut stages = Vec::with_capacity(items.len());
    for item in items {
        let bson = Bson::try_from(item)
            .map_err(|error| CoreError::Query(format!("Invalid Extended JSON: {error}")))?;
        match bson {
            Bson::Document(document) => stages.push(document),
            _ => {
                return Err(CoreError::Query(
                    "Aggregation pipeline stages must be JSON objects".to_string(),
                ));
            }
        }
    }
    Ok(stages)
}

/// Serializes one BSON value as canonical Extended JSON text.
pub fn canonical_extjson(bson: Bson) -> CoreResult<String> {
    serde_json::to_string(&bson.into_canonical_extjson()).map_err(CoreError::from)
}

/// Serializes one BSON value as relaxed Extended JSON text.
pub fn relaxed_extjson(bson: Bson) -> CoreResult<String> {
    serde_json::to_string(&bson.into_relaxed_extjson()).map_err(CoreError::from)
}

/// Converts a stored document into its canonical, relaxed and `_id` representations.
pub fn document_row(document: Document) -> CoreResult<DocumentRow> {
    let id = match document.get("_id") {
        Some(id) => Some(canonical_extjson(id.clone())?),
        None => None,
    };
    let canonical = canonical_extjson(Bson::Document(document.clone()))?;
    let relaxed = relaxed_extjson(Bson::Document(document))?;
    Ok(DocumentRow {
        canonical,
        relaxed,
        id,
    })
}

fn parse_json_value(input: &str) -> CoreResult<Value> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Query(
            "expected a JSON/EJSON value but the input is empty".to_string(),
        ));
    }
    serde_json::from_str(trimmed)
        .map_err(|error| CoreError::Query(format!("Invalid JSON/EJSON: {error}")))
}

/// Rejects MongoDB shell constructors such as `ObjectId("...")` with a hint pointing at
/// Extended JSON syntax.
fn reject_shell_syntax(input: &str) -> CoreResult<()> {
    let bytes = input.as_bytes();
    let mut index = 0;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            index += 1;
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            let name = &input[start..index];
            let mut after = index;
            while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                after += 1;
            }
            if after < bytes.len()
                && bytes[after] == b'('
                && let Some(hint) = shell_syntax_hint(name)
            {
                return Err(CoreError::Query(format!(
                    "MongoDB shell syntax `{name}(...)` is not supported; use Extended JSON \
                     syntax such as {hint} instead of shell syntax"
                )));
            }
            continue;
        }
        index += 1;
    }
    Ok(())
}

fn shell_syntax_hint(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("ObjectId") {
        Some(r#"{"$oid": "..."}"#)
    } else if name.eq_ignore_ascii_case("ISODate") || name.eq_ignore_ascii_case("Date") {
        Some(r#"{"$date": "..."}"#)
    } else if name.eq_ignore_ascii_case("NumberLong") {
        Some(r#"{"$numberLong": "..."}"#)
    } else if name.eq_ignore_ascii_case("NumberInt") {
        Some(r#"{"$numberInt": "..."}"#)
    } else if name.eq_ignore_ascii_case("NumberDecimal") {
        Some(r#"{"$numberDecimal": "..."}"#)
    } else if name.eq_ignore_ascii_case("NumberDouble") {
        Some(r#"{"$numberDouble": "..."}"#)
    } else if name.eq_ignore_ascii_case("UUID") {
        Some(r#"{"$uuid": "..."}"#)
    } else if name.eq_ignore_ascii_case("Timestamp") {
        Some(r#"{"$timestamp": {"t": 0, "i": 0}}"#)
    } else if name.eq_ignore_ascii_case("BinData") {
        Some(r#"{"$binary": {"base64": "...", "subType": "00"}}"#)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_ejson_roundtrip_preserves_types_and_key_order() {
        let input = r#"{
            "z": 1,
            "a": {
                "y": {"$date": {"$numberLong": "1700000000000"}},
                "x": {"$oid": "507f1f77bcf86cd799439011"}
            },
            "long": {"$numberLong": "9007199254740993"},
            "dbl": 1.5,
            "dec": {"$numberDecimal": "19.99"},
            "uuid": {"$uuid": "9c5b94b1-35ad-49bb-b118-8e8fc34c2a9e"},
            "nested": {"items": [{"$numberInt": "7"}, "two"]}
        }"#;

        let document = parse_document(input).expect("valid EJSON");
        let keys: Vec<&str> = document.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["z", "a", "long", "dbl", "dec", "uuid", "nested"]);
        let a = document.get_document("a").expect("subdocument");
        let subkeys: Vec<&str> = a.keys().map(String::as_str).collect();
        assert_eq!(subkeys, vec!["y", "x"]);

        assert!(matches!(document.get("z"), Some(Bson::Int32(1))));
        assert!(matches!(
            a.get("x"),
            Some(Bson::ObjectId(id)) if id.to_hex() == "507f1f77bcf86cd799439011"
        ));
        assert!(matches!(a.get("y"), Some(Bson::DateTime(_))));
        assert!(matches!(document.get("long"), Some(Bson::Int64(_))));
        assert!(matches!(document.get("dbl"), Some(Bson::Double(_))));
        assert!(matches!(document.get("dec"), Some(Bson::Decimal128(_))));
        assert!(matches!(document.get("uuid"), Some(Bson::Binary(_))));
        assert!(matches!(document.get("nested"), Some(Bson::Document(_))));

        let row = document_row(document).expect("row conversion");
        assert!(row.canonical.contains(r#""z":{"$numberInt":"1"}"#));
        assert!(
            row.canonical
                .contains(r#""$oid":"507f1f77bcf86cd799439011""#)
        );
        assert!(
            row.canonical
                .contains(r#""$numberLong":"9007199254740993""#)
        );
        assert!(row.canonical.contains(r#""$numberDecimal":"19.99""#));
        let canonical_keys = ["\"z\"", "\"a\"", "\"long\""];
        let positions: Vec<usize> = canonical_keys
            .iter()
            .map(|key| row.canonical.find(key).expect("key present"))
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "key order lost in canonical EJSON: {}",
            row.canonical
        );
        let sub_z = row.canonical.find("\"y\"").unwrap();
        let sub_x = row.canonical.find("\"x\"").unwrap();
        assert!(sub_z < sub_x, "subdocument key order lost");

        let relaxed: Value = serde_json::from_str(&row.relaxed).expect("relaxed json");
        assert_eq!(relaxed["z"], 1);
    }

    #[test]
    fn document_row_extracts_canonical_id() {
        let doc = parse_document(r#"{"_id":{"$oid":"507f1f77bcf86cd799439011"},"name":"A"}"#)
            .expect("doc");
        let row = document_row(doc).expect("row");
        assert_eq!(
            row.id.as_deref(),
            Some(r#"{"$oid":"507f1f77bcf86cd799439011"}"#)
        );

        let plain = parse_document(r#"{"name":"A"}"#).expect("doc");
        assert_eq!(document_row(plain).expect("row").id, None);
    }

    #[test]
    fn empty_filter_is_an_empty_document() {
        assert!(parse_filter("").expect("empty").is_empty());
        assert!(parse_filter("   \n\t").expect("whitespace").is_empty());
        assert_eq!(
            parse_filter(r#" {"a":1} "#).expect("doc").get_i32("a"),
            Ok(1)
        );
        assert!(
            parse_optional_document(Some("  "))
                .expect("blank")
                .is_none()
        );
        assert!(parse_optional_document(None).expect("none").is_none());
    }

    #[test]
    fn shell_syntax_has_helpful_extended_json_hint() {
        for (input, expected) in [
            (r#"{"_id": ObjectId("507f1f77bcf86cd799439011")}"#, "$oid"),
            (r#"{"at": ISODate("2026-12-01T00:00:00Z")}"#, "$date"),
            (r#"{"n": NumberLong("9007199254740993")}"#, "$numberLong"),
            (
                r#"{"u": UUID("9c5b94b1-35ad-49bb-b118-8e8fc34c2a9e")}"#,
                "$uuid",
            ),
        ] {
            let error = parse_document(input).expect_err("shell syntax must fail");
            let message = error.to_string();
            assert!(message.contains("Extended JSON"), "{message}");
            assert!(message.contains(expected), "{message}");
            assert!(message.contains("shell syntax"), "{message}");
            assert!(matches!(error, CoreError::Query(_)));
        }
    }

    #[test]
    fn shell_words_inside_json_strings_are_not_rejected() {
        let doc = parse_document(r#"{"note":"ObjectId(\"not code\") and ISODate(\"x\")"}"#)
            .expect("plain string values are fine");
        assert!(doc.get("note").is_some());
    }

    #[test]
    fn malformed_documents_and_pipelines_are_query_errors() {
        for input in ["", "   ", "{", "[]", "null", "42", r#""text""#] {
            let error = parse_document(input).expect_err("not a document");
            assert!(matches!(error, CoreError::Query(_)), "{input}: {error:?}");
        }
        assert!(matches!(
            parse_value("not-json").unwrap_err(),
            CoreError::Query(_)
        ));
        assert!(matches!(
            parse_pipeline("{}").unwrap_err(),
            CoreError::Query(_)
        ));

        let pipeline = parse_pipeline(
            r#"[{"$match":{"a":{"$oid":"507f1f77bcf86cd799439011"}}},{"$limit":2}]"#,
        )
        .expect("pipeline");
        assert_eq!(pipeline.len(), 2);
        assert!(matches!(pipeline[0].get("$match"), Some(Bson::Document(_))));
    }
}
