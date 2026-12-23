//! Decoding of PostgreSQL binary result values into [`CellValue`]s.
//!
//! Every value is fetched through [`RawValue`] so this module owns the mapping from Postgres type
//! OIDs to Kestrel values. Decoding is deliberately total: malformed payloads become
//! `CellValue::Other("<decode error: ...>")` instead of panicking, because a single unexpected
//! column must never take the whole query result down.

use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use kestrel_core::CellValue;
use kestrel_core::export::hex_bytes;
use postgres_types::{FromSql, Kind, Type};

use crate::numeric;

/// A raw, undecoded SQL value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawValue<'a> {
    /// `None` for SQL `NULL`.
    pub bytes: Option<&'a [u8]>,
}

impl<'a> FromSql<'a> for RawValue<'a> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Self { bytes: Some(raw) })
    }

    fn from_sql_null(_: &Type) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Self { bytes: None })
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// Decodes a binary PostgreSQL value of type `ty`.
///
/// This function never panics; malformed payloads return a descriptive
/// [`CellValue::Other`] marker.
pub fn decode(ty: &Type, raw: &[u8]) -> CellValue {
    match decode_inner(ty, raw) {
        Ok(value) => value,
        Err(message) => CellValue::Other(Arc::from(format!("<decode error: {message}>"))),
    }
}

fn decode_inner(ty: &Type, raw: &[u8]) -> Result<CellValue, String> {
    Ok(match ty.name() {
        "bool" => CellValue::Bool(decode_bool(raw)?),
        "int2" => CellValue::Int(i64::from(decode_i16(raw)?)),
        "int4" => CellValue::Int(i64::from(decode_i32(raw)?)),
        "int8" => CellValue::Int(decode_i64(raw)?),
        "oid" => CellValue::Int(i64::from(decode_u32(raw)?)),
        "float4" => CellValue::Float(f64::from(f32::from_bits(decode_u32(raw)?))),
        "float8" => CellValue::Float(f64::from_bits(decode_u64(raw)?)),
        "numeric" => CellValue::Text(Arc::from(numeric::decode(raw)?)),
        "text" | "varchar" | "bpchar" | "name" | "xml" | "unknown" | "citext" => text_value(raw)?,
        "json" => text_value(raw)?,
        "jsonb" => {
            let body = raw
                .strip_prefix(&[1])
                .ok_or_else(|| "jsonb value is missing its version byte".to_string())?;
            text_value(body)?
        }
        "uuid" => {
            let uuid = uuid::Uuid::from_slice(raw)
                .map_err(|err| format!("invalid uuid payload: {err}"))?;
            CellValue::Text(Arc::from(uuid.to_string()))
        }
        "date" => CellValue::Text(Arc::from(format_date(decode_i32(raw)?)?)),
        "time" => CellValue::Text(Arc::from(format_time(decode_i64(raw)?)?)),
        "timestamp" => CellValue::Text(Arc::from(format_timestamp(decode_i64(raw)?, false)?)),
        "timestamptz" => CellValue::Text(Arc::from(format_timestamp(decode_i64(raw)?, true)?)),
        "interval" => {
            let mut cursor = Cursor::new(raw);
            let micros = cursor.read_i64()?;
            let days = cursor.read_i32()?;
            let months = cursor.read_i32()?;
            if !cursor.is_empty() {
                return Err("interval payload has trailing bytes".to_string());
            }
            CellValue::Text(Arc::from(format_interval(months, days, micros)))
        }
        "bytea" => CellValue::Bytes(Arc::from(raw)),
        "inet" | "cidr" => CellValue::Text(Arc::from(format_inet(raw)?)),
        _ => match ty.kind() {
            Kind::Enum(_) => text_value(raw)?,
            Kind::Domain(base) => return decode_inner(base, raw),
            Kind::Array(element) => return decode_array(element, raw),
            _ => fallback_value(raw),
        },
    })
}

fn decode_bool(raw: &[u8]) -> Result<bool, String> {
    match raw {
        [value] => Ok(*value != 0),
        _ => Err(format!("invalid bool payload length {}", raw.len())),
    }
}

fn text_value(raw: &[u8]) -> Result<CellValue, String> {
    let text = std::str::from_utf8(raw).map_err(|err| format!("invalid UTF-8 text: {err}"))?;
    Ok(CellValue::Text(Arc::from(text)))
}

fn fallback_value(raw: &[u8]) -> CellValue {
    match std::str::from_utf8(raw) {
        Ok(text) if text.chars().all(|character| !character.is_control()) => {
            CellValue::Text(Arc::from(text))
        }
        _ => {
            const CAP: usize = 256;
            let end = raw.len().min(CAP);
            let mut hex = hex_bytes(&raw[..end]);
            if raw.len() > CAP {
                hex.push('…');
            }
            CellValue::Other(Arc::from(hex))
        }
    }
}

fn format_date(days: i32) -> Result<String, String> {
    if days == i32::MAX {
        return Ok("infinity".to_string());
    }
    if days == i32::MIN {
        return Ok("-infinity".to_string());
    }

    let date = pg_epoch_date()
        .checked_add_signed(TimeDelta::days(i64::from(days)))
        .ok_or_else(|| format!("date out of range: {days} days after 2000-01-01"))?;
    Ok(date.format("%Y-%m-%d").to_string())
}

fn format_time(micros: i64) -> Result<String, String> {
    const DAY_MICROS: i64 = 86_400_000_000;
    if !(0..=DAY_MICROS).contains(&micros) {
        return Err(format!("time out of range: {micros} microseconds"));
    }

    let seconds = micros / 1_000_000;
    let fraction = (micros % 1_000_000) as u32;
    let mut out = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    );
    append_fraction(&mut out, fraction);
    Ok(out)
}

fn format_timestamp(micros: i64, with_time_zone: bool) -> Result<String, String> {
    if micros == i64::MAX {
        return Ok("infinity".to_string());
    }
    if micros == i64::MIN {
        return Ok("-infinity".to_string());
    }

    let datetime = pg_epoch_datetime()
        .checked_add_signed(TimeDelta::microseconds(micros))
        .ok_or_else(|| format!("timestamp out of range: {micros} microseconds since 2000-01-01"))?;

    let mut out = datetime.format("%Y-%m-%d %H:%M:%S").to_string();
    append_fraction(&mut out, micros.rem_euclid(1_000_000) as u32);
    if with_time_zone {
        out.push_str("+00");
    }
    Ok(out)
}

fn append_fraction(out: &mut String, micros: u32) {
    if micros == 0 {
        return;
    }
    let fraction = format!("{micros:06}");
    out.push('.');
    out.push_str(fraction.trim_end_matches('0'));
}

fn format_interval(months: i32, days: i32, micros: i64) -> String {
    let mut parts = Vec::new();

    let years = months / 12;
    let remaining_months = months % 12;
    if years != 0 {
        parts.push(format!("{years} {}", plural(years, "year", "years")));
    }
    if remaining_months != 0 {
        parts.push(format!(
            "{remaining_months} {}",
            plural(remaining_months, "mon", "mons")
        ));
    }
    if days != 0 {
        parts.push(format!("{days} {}", plural(days, "day", "days")));
    }

    let negative = micros < 0;
    let absolute = micros.unsigned_abs();
    let seconds = absolute / 1_000_000;
    let fraction = (absolute % 1_000_000) as u32;
    let mut time = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    );
    append_fraction(&mut time, fraction);
    if negative {
        time.insert(0, '-');
    }

    if !parts.is_empty() || micros != 0 {
        parts.push(time);
    } else {
        return "00:00:00".to_string();
    }

    parts.join(" ")
}

fn plural<'a>(value: i32, singular: &'a str, plural: &'a str) -> &'a str {
    // PostgreSQL only uses the singular form for exactly `1`; negative values take the plural.
    if value == 1 { singular } else { plural }
}

fn format_inet(raw: &[u8]) -> Result<String, String> {
    let mut cursor = Cursor::new(raw);
    let family = cursor.read_u8()?;
    let netmask = cursor.read_u8()?;
    let is_cidr = cursor.read_u8()? != 0;
    let length = usize::from(cursor.read_u8()?);
    let address = cursor.read_bytes(length)?;
    if !cursor.is_empty() {
        return Err("inet payload has trailing bytes".to_string());
    }

    let (address, max_bits) = match (family, address.len()) {
        (2, 4) => (
            IpAddr::V4(Ipv4Addr::new(
                address[0], address[1], address[2], address[3],
            )),
            32,
        ),
        (3, 16) => {
            let octets: [u8; 16] = address
                .try_into()
                .map_err(|_| "invalid IPv6 address length".to_string())?;
            (IpAddr::V6(Ipv6Addr::from(octets)), 128)
        }
        (family, length) => {
            return Err(format!(
                "unsupported inet family {family} with {length} address bytes"
            ));
        }
    };

    if netmask > max_bits {
        return Err(format!("inet netmask {netmask} exceeds {max_bits}"));
    }

    if is_cidr || netmask != max_bits {
        Ok(format!("{address}/{netmask}"))
    } else {
        Ok(address.to_string())
    }
}

fn decode_array(element: &Type, raw: &[u8]) -> Result<CellValue, String> {
    let mut cursor = Cursor::new(raw);
    let dimensions_count = cursor.read_i32()?;
    let _has_nulls = cursor.read_i32()?;
    let _element_oid = cursor.read_i32()?;

    if dimensions_count < 0 {
        return Err(format!("negative array dimension count {dimensions_count}"));
    }
    let dimensions_count = dimensions_count as usize;
    // PostgreSQL itself supports at most six array dimensions (`MAXDIM` in `array.h`). Rejecting
    // anything larger also bounds the recursion depth of the formatter below.
    const MAX_ARRAY_DIMENSIONS: usize = 6;
    if dimensions_count > MAX_ARRAY_DIMENSIONS {
        return Err(format!(
            "array declares {dimensions_count} dimensions, the maximum is {MAX_ARRAY_DIMENSIONS}"
        ));
    }

    let mut dimensions = Vec::with_capacity(dimensions_count);
    for _ in 0..dimensions_count {
        let length = cursor.read_i32()?;
        let _lower_bound = cursor.read_i32()?;
        if length < 0 {
            return Err(format!("negative array dimension length {length}"));
        }
        dimensions.push(length as usize);
    }

    let total = if dimensions.is_empty() {
        0
    } else {
        let mut total = 1usize;
        for dimension in &dimensions {
            total = total
                .checked_mul(*dimension)
                .ok_or_else(|| "array dimensions overflow".to_string())?;
        }
        total
    };
    // Every element needs at least a four byte length prefix, so this bound rejects absurd
    // dimension headers before allocating anything large.
    if total > raw.len() {
        return Err(format!(
            "array dimensions describe {total} elements, more than the payload can hold"
        ));
    }

    let mut values = Vec::with_capacity(total);
    for _ in 0..total {
        let length = cursor.read_i32()?;
        if length < 0 {
            values.push(None);
        } else {
            let bytes = cursor.read_bytes(length as usize)?;
            values.push(Some(decode(element, bytes)));
        }
    }

    if !cursor.is_empty() {
        return Err("array payload has trailing bytes".to_string());
    }

    let text = if dimensions.is_empty() {
        "{}".to_string()
    } else {
        let mut index = 0;
        render_array(&dimensions, &values, 0, &mut index)
    };

    Ok(CellValue::Text(Arc::from(text)))
}

fn render_array(
    dimensions: &[usize],
    values: &[Option<CellValue>],
    depth: usize,
    index: &mut usize,
) -> String {
    let mut out = String::from("{");
    let length = dimensions[depth];

    for position in 0..length {
        if position > 0 {
            out.push(',');
        }
        if depth + 1 == dimensions.len() {
            match values.get(*index) {
                Some(Some(value)) => out.push_str(&array_element_text(value)),
                Some(None) | None => out.push_str("NULL"),
            }
            *index += 1;
        } else {
            out.push_str(&render_array(dimensions, values, depth + 1, index));
        }
    }

    out.push('}');
    out
}

fn array_element_text(value: &CellValue) -> String {
    match value {
        CellValue::Null => "NULL".to_string(),
        CellValue::Bool(value) => {
            if *value {
                "t".to_string()
            } else {
                "f".to_string()
            }
        }
        CellValue::Int(value) => value.to_string(),
        CellValue::Float(value) => {
            if value.is_nan() {
                "NaN".to_string()
            } else if value.is_sign_positive() && value.is_infinite() {
                "Infinity".to_string()
            } else if value.is_infinite() {
                "-Infinity".to_string()
            } else {
                value.to_string()
            }
        }
        CellValue::Text(value) | CellValue::Other(value) => quote_array_element(value),
        CellValue::Bytes(value) => quote_array_element(&hex_bytes(value)),
    }
}

fn quote_array_element(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.eq_ignore_ascii_case("NULL")
        || value.chars().any(|character| {
            matches!(character, ',' | '{' | '}' | '"' | '\\') || character.is_whitespace()
        });

    if !needs_quotes {
        return value.to_string();
    }

    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        if matches!(character, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

fn pg_epoch_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2000, 1, 1).expect("2000-01-01 is a valid date")
}

fn pg_epoch_datetime() -> NaiveDateTime {
    pg_epoch_date()
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a valid time")
}

fn decode_i16(raw: &[u8]) -> Result<i16, String> {
    decode_array_bytes::<2>(raw).map(i16::from_be_bytes)
}

fn decode_i32(raw: &[u8]) -> Result<i32, String> {
    decode_array_bytes::<4>(raw).map(i32::from_be_bytes)
}

fn decode_i64(raw: &[u8]) -> Result<i64, String> {
    decode_array_bytes::<8>(raw).map(i64::from_be_bytes)
}

fn decode_u32(raw: &[u8]) -> Result<u32, String> {
    decode_array_bytes::<4>(raw).map(u32::from_be_bytes)
}

fn decode_u64(raw: &[u8]) -> Result<u64, String> {
    decode_array_bytes::<8>(raw).map(u64::from_be_bytes)
}

fn decode_array_bytes<const N: usize>(raw: &[u8]) -> Result<[u8; N], String> {
    raw.try_into()
        .map_err(|_| format!("expected {N} bytes, got {}", raw.len()))
}

struct Cursor<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.offset)
    }

    fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let bytes = self.read_bytes(1)?;
        Ok(bytes[0])
    }

    fn read_i32(&mut self) -> Result<i32, String> {
        decode_i32(self.read_bytes(4)?)
    }

    fn read_i64(&mut self) -> Result<i64, String> {
        decode_i64(self.read_bytes(8)?)
    }

    fn read_bytes(&mut self, length: usize) -> Result<&'a [u8], String> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| "payload offset overflow".to_string())?;
        let bytes = self
            .data
            .get(self.offset..end)
            .ok_or_else(|| format!("truncated payload: need {length} bytes"))?;
        self.offset = end;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom(name: &str, oid: u32, kind: Kind) -> Type {
        Type::new(name.to_string(), oid, kind, "public".to_string())
    }

    fn numeric_bytes(ndigits: i16, weight: i16, sign: u16, dscale: u16, digits: &[i16]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&ndigits.to_be_bytes());
        bytes.extend_from_slice(&weight.to_be_bytes());
        bytes.extend_from_slice(&sign.to_be_bytes());
        bytes.extend_from_slice(&dscale.to_be_bytes());
        for digit in digits {
            bytes.extend_from_slice(&digit.to_be_bytes());
        }
        bytes
    }

    fn array_bytes(dimensions: &[usize], element_oid: u32, values: &[Option<&[u8]>]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(dimensions.len() as i32).to_be_bytes());
        let has_nulls = if values.iter().any(Option::is_none) {
            1i32
        } else {
            0i32
        };
        bytes.extend_from_slice(&has_nulls.to_be_bytes());
        bytes.extend_from_slice(&(element_oid as i32).to_be_bytes());
        for dimension in dimensions {
            bytes.extend_from_slice(&(*dimension as i32).to_be_bytes());
            bytes.extend_from_slice(&1i32.to_be_bytes());
        }
        for value in values {
            match value {
                Some(value) => {
                    bytes.extend_from_slice(&(value.len() as i32).to_be_bytes());
                    bytes.extend_from_slice(value);
                }
                None => bytes.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        bytes
    }

    fn text(value: &CellValue) -> &str {
        match value {
            CellValue::Text(value) | CellValue::Other(value) => value,
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn decodes_booleans_and_integers() {
        assert_eq!(decode(&Type::BOOL, &[1]), CellValue::Bool(true));
        assert_eq!(decode(&Type::BOOL, &[0]), CellValue::Bool(false));
        assert_eq!(
            decode(&Type::INT2, &42i16.to_be_bytes()),
            CellValue::Int(42)
        );
        assert_eq!(
            decode(&Type::INT4, &(-5i32).to_be_bytes()),
            CellValue::Int(-5)
        );
        assert_eq!(
            decode(&Type::INT8, &(-9_000_000_000i64).to_be_bytes()),
            CellValue::Int(-9_000_000_000)
        );
        assert_eq!(
            decode(&Type::OID, &4_294_967_295u32.to_be_bytes()),
            CellValue::Int(4_294_967_295)
        );
    }

    #[test]
    fn decodes_floats() {
        assert_eq!(
            decode(&Type::FLOAT4, &1.5f32.to_bits().to_be_bytes()),
            CellValue::Float(1.5)
        );
        assert_eq!(
            decode(&Type::FLOAT8, &(-2.25f64).to_bits().to_be_bytes()),
            CellValue::Float(-2.25)
        );
    }

    #[test]
    fn decodes_numeric_and_specials() {
        assert_eq!(
            text(&decode(
                &Type::NUMERIC,
                &numeric_bytes(2, 0, 0x4000, 3, &[12, 3400])
            )),
            "-12.340"
        );
        assert_eq!(
            text(&decode(
                &Type::NUMERIC,
                &numeric_bytes(0, 0, 0xC000, 0, &[])
            )),
            "NaN"
        );
    }

    #[test]
    fn decodes_text_like_types() {
        for ty in [
            Type::TEXT,
            Type::VARCHAR,
            Type::BPCHAR,
            Type::NAME,
            Type::XML,
            Type::UNKNOWN,
        ] {
            assert_eq!(text(&decode(&ty, "Ayşe".as_bytes())), "Ayşe", "{ty}");
        }

        let citext = custom("citext", 88_000, Kind::Simple);
        assert_eq!(text(&decode(&citext, b"Mixed")), "Mixed");
    }

    #[test]
    fn decodes_json_and_strips_jsonb_version() {
        assert_eq!(text(&decode(&Type::JSON, br#"{"a":1}"#)), r#"{"a":1}"#);

        let mut jsonb = vec![1];
        jsonb.extend_from_slice(br#"{"a":1}"#);
        assert_eq!(text(&decode(&Type::JSONB, &jsonb)), r#"{"a":1}"#);

        assert!(matches!(
            decode(&Type::JSONB, br#"{"a":1}"#),
            CellValue::Other(_)
        ));
    }

    #[test]
    fn decodes_uuid() {
        let bytes: [u8; 16] = [
            0xde, 0xad, 0xbe, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x00, 0x11,
            0x22, 0x33,
        ];
        assert_eq!(
            text(&decode(&Type::UUID, &bytes)),
            "deadbeef-0123-4567-89ab-cdef00112233"
        );
    }

    #[test]
    fn decodes_dates() {
        assert_eq!(
            text(&decode(&Type::DATE, &0i32.to_be_bytes())),
            "2000-01-01"
        );
        assert_eq!(
            text(&decode(&Type::DATE, &(-1i32).to_be_bytes())),
            "1999-12-31"
        );
        assert_eq!(
            text(&decode(&Type::DATE, &i32::MAX.to_be_bytes())),
            "infinity"
        );
        assert_eq!(
            text(&decode(&Type::DATE, &i32::MIN.to_be_bytes())),
            "-infinity"
        );
    }

    #[test]
    fn decodes_times() {
        let micros: i64 = ((12 * 3600 + 34 * 60 + 56) * 1_000_000) + 789_000;
        assert_eq!(
            text(&decode(&Type::TIME, &micros.to_be_bytes())),
            "12:34:56.789"
        );
        assert_eq!(text(&decode(&Type::TIME, &0i64.to_be_bytes())), "00:00:00");
    }

    #[test]
    fn decodes_timestamps_and_infinities() {
        assert_eq!(
            text(&decode(&Type::TIMESTAMP, &0i64.to_be_bytes())),
            "2000-01-01 00:00:00"
        );
        assert_eq!(
            text(&decode(&Type::TIMESTAMP, &1_500_000i64.to_be_bytes())),
            "2000-01-01 00:00:01.5"
        );
        assert_eq!(
            text(&decode(&Type::TIMESTAMP, &i64::MAX.to_be_bytes())),
            "infinity"
        );
        assert_eq!(
            text(&decode(&Type::TIMESTAMP, &i64::MIN.to_be_bytes())),
            "-infinity"
        );
        assert_eq!(
            text(&decode(&Type::TIMESTAMPTZ, &0i64.to_be_bytes())),
            "2000-01-01 00:00:00+00"
        );
    }

    #[test]
    fn decodes_intervals() {
        let micros: i64 = ((4 * 3600 + 5 * 60 + 6) * 1_000_000) + 789_000;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&micros.to_be_bytes());
        bytes.extend_from_slice(&3i32.to_be_bytes());
        bytes.extend_from_slice(&14i32.to_be_bytes());

        assert_eq!(
            text(&decode(&Type::INTERVAL, &bytes)),
            "1 year 2 mons 3 days 04:05:06.789"
        );

        let zero = [0u8; 16];
        assert_eq!(text(&decode(&Type::INTERVAL, &zero)), "00:00:00");

        let mut negative = Vec::new();
        negative.extend_from_slice(&(-1i64).to_be_bytes());
        negative.extend_from_slice(&(-1i32).to_be_bytes());
        negative.extend_from_slice(&(-1i32).to_be_bytes());
        assert_eq!(
            text(&decode(&Type::INTERVAL, &negative)),
            "-1 mons -1 days -00:00:00.000001"
        );
    }

    #[test]
    fn decodes_bytea() {
        let bytes = [0xde, 0xad, 0xbe, 0xef];
        assert_eq!(
            decode(&Type::BYTEA, &bytes),
            CellValue::Bytes(Arc::from(&bytes[..]))
        );
    }

    #[test]
    fn decodes_inet_and_cidr() {
        let inet = [2u8, 32, 0, 4, 192, 168, 1, 1];
        assert_eq!(text(&decode(&Type::INET, &inet)), "192.168.1.1");

        let inet_mask = [2u8, 24, 0, 4, 192, 168, 1, 1];
        assert_eq!(text(&decode(&Type::INET, &inet_mask)), "192.168.1.1/24");

        let cidr = [2u8, 32, 1, 4, 10, 0, 0, 0];
        assert_eq!(text(&decode(&Type::CIDR, &cidr)), "10.0.0.0/32");

        let mut ipv6 = vec![3u8, 128, 0, 16];
        ipv6.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(text(&decode(&Type::INET, &ipv6)), "2001:db8::1");
    }

    #[test]
    fn decodes_domains_by_recursing() {
        let domain = custom("positive_int", 90_001, Kind::Domain(Type::INT4));
        assert_eq!(decode(&domain, &7i32.to_be_bytes()), CellValue::Int(7));
    }

    #[test]
    fn decodes_enums_as_text() {
        let status = custom(
            "status",
            90_002,
            Kind::Enum(vec!["active".to_string(), "archived".to_string()]),
        );
        assert_eq!(text(&decode(&status, b"active")), "active");
    }

    #[test]
    fn decodes_arrays_with_nulls_and_quoting() {
        let ints = array_bytes(
            &[3],
            23,
            &[Some(&1i32.to_be_bytes()), None, Some(&3i32.to_be_bytes())],
        );
        let int_array = custom("_int4", 1007, Kind::Array(Type::INT4));
        assert_eq!(text(&decode(&int_array, &ints)), "{1,NULL,3}");

        let text_array = custom("_text", 1009, Kind::Array(Type::TEXT));
        let values: [Option<&[u8]>; 3] = [Some(b"a,b"), Some(b"plain"), None];
        let texts = array_bytes(&[3], 25, &values);
        assert_eq!(text(&decode(&text_array, &texts)), r#"{"a,b",plain,NULL}"#);
    }

    #[test]
    fn decodes_nested_arrays() {
        let array = array_bytes(
            &[2, 2],
            23,
            &[
                Some(&1i32.to_be_bytes()),
                Some(&2i32.to_be_bytes()),
                Some(&3i32.to_be_bytes()),
                Some(&4i32.to_be_bytes()),
            ],
        );
        let int_array = custom("_int4", 1007, Kind::Array(Type::INT4));
        assert_eq!(text(&decode(&int_array, &array)), "{{1,2},{3,4}}");
    }

    #[test]
    fn unknown_types_fall_back_to_printable_text_or_hex() {
        let unknown = custom("mystery", 90_003, Kind::Simple);
        assert_eq!(text(&decode(&unknown, b"plain")), "plain");

        let binary = [0x00, 0x01, 0x02, 0xff];
        assert_eq!(
            decode(&unknown, &binary),
            CellValue::Other(Arc::from("\\x000102ff"))
        );
    }

    #[test]
    fn long_binary_fallbacks_are_capped() {
        let unknown = custom("mystery", 90_003, Kind::Simple);
        let raw = vec![0u8; 300];
        let CellValue::Other(value) = decode(&unknown, &raw) else {
            panic!("expected hex fallback");
        };
        assert!(value.starts_with("\\x"));
        assert!(value.ends_with('…'));
        assert_eq!(value.len(), 2 + 256 * 2 + '…'.len_utf8());
    }

    #[test]
    fn malformed_payloads_return_decode_errors_without_panicking() {
        assert!(matches!(
            decode(&Type::INT4, &[0, 1]),
            CellValue::Other(value) if value.contains("decode error")
        ));
        assert!(matches!(decode(&Type::BOOL, &[]), CellValue::Other(_)));
        assert!(matches!(decode(&Type::UUID, &[0; 3]), CellValue::Other(_)));
        assert!(matches!(
            decode(&Type::INET, &[2, 32, 0]),
            CellValue::Other(_)
        ));
        let numeric = numeric_bytes(1, 0, 0, 0, &[1]);
        assert!(matches!(
            decode(&Type::NUMERIC, &numeric[..9]),
            CellValue::Other(_)
        ));
    }

    #[test]
    fn garbage_bytes_never_panic_for_known_types() {
        let types = [
            Type::BOOL,
            Type::INT2,
            Type::INT4,
            Type::INT8,
            Type::OID,
            Type::FLOAT4,
            Type::FLOAT8,
            Type::NUMERIC,
            Type::TEXT,
            Type::JSON,
            Type::JSONB,
            Type::UUID,
            Type::DATE,
            Type::TIME,
            Type::TIMESTAMP,
            Type::TIMESTAMPTZ,
            Type::INTERVAL,
            Type::BYTEA,
            Type::INET,
            Type::CIDR,
            custom("_int4", 1007, Kind::Array(Type::INT4)),
        ];

        let payloads: [&[u8]; 4] = [&[], &[0], &[0xff; 7], &[0x80; 32]];
        for ty in &types {
            for payload in payloads {
                let _ = decode(ty, payload);
            }
        }
    }

    #[test]
    fn empty_array_decodes_to_empty_braces() {
        let text_array = custom("_text", 1009, Kind::Array(Type::TEXT));
        let mut raw = Vec::new();
        raw.extend_from_slice(&0i32.to_be_bytes()); // ndim = 0
        raw.extend_from_slice(&0i32.to_be_bytes()); // has_nulls = 0
        raw.extend_from_slice(&25i32.to_be_bytes()); // TEXT oid
        assert_eq!(decode(&text_array, &raw), CellValue::Text(Arc::from("{}")));
    }

    #[test]
    fn raw_value_accepts_every_type_and_null() {
        let column = Type::TEXT;
        assert!(RawValue::accepts(&column));
        assert_eq!(RawValue::from_sql_null(&column).unwrap().bytes, None);
        let bytes = b"hello";
        assert_eq!(
            RawValue::from_sql(&column, bytes).unwrap().bytes,
            Some(&bytes[..])
        );
    }
}
