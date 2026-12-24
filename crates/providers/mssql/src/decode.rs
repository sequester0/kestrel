//! Decoding of SQL Server TDS result values into [`CellValue`]s.
//!
//! Every value is decoded from `tiberius`' owned [`ColumnData`] enum. Decoding is deliberately
//! total: malformed payloads (for example an out-of-range time) become
//! `CellValue::Other("<decode error: ...>")` instead of panicking, because a single unexpected
//! column must never take the whole query result down.

use std::sync::Arc;

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Timelike};
use kestrel_core::CellValue;
use tiberius::numeric::Numeric;
use tiberius::time::{
    Date as SqlDate, DateTime as SqlDateTime, DateTime2, DateTimeOffset, SmallDateTime,
    Time as SqlTime,
};
use tiberius::{ColumnData, ColumnType};

const NANOS_PER_SECOND: u64 = 1_000_000_000;
const SECONDS_PER_DAY: u64 = 86_400;

/// Decodes one TDS value.
///
/// This function never panics; invalid values return a descriptive [`CellValue::Other`] marker.
pub fn decode(data: ColumnData<'static>) -> CellValue {
    match decode_inner(data) {
        Ok(value) => value,
        Err(message) => CellValue::Other(Arc::from(format!("<decode error: {message}>"))),
    }
}

/// Human readable SQL Server type name for a result column.
pub fn column_type_name(ty: ColumnType) -> &'static str {
    match ty {
        ColumnType::Null => "null",
        ColumnType::Bit | ColumnType::Bitn => "bit",
        ColumnType::Int1 => "tinyint",
        ColumnType::Int2 => "smallint",
        ColumnType::Int4 | ColumnType::Intn => "int",
        ColumnType::Int8 => "bigint",
        ColumnType::Datetime4 => "smalldatetime",
        ColumnType::Float4 => "real",
        ColumnType::Float8 | ColumnType::Floatn => "float",
        ColumnType::Money => "money",
        ColumnType::Datetime | ColumnType::Datetimen => "datetime",
        ColumnType::Money4 => "smallmoney",
        ColumnType::Guid => "uniqueidentifier",
        ColumnType::Decimaln | ColumnType::Numericn => "decimal",
        ColumnType::Daten => "date",
        ColumnType::Timen => "time",
        ColumnType::Datetime2 => "datetime2",
        ColumnType::DatetimeOffsetn => "datetimeoffset",
        ColumnType::BigVarBin => "varbinary",
        ColumnType::BigVarChar => "varchar",
        ColumnType::BigBinary => "binary",
        ColumnType::BigChar => "char",
        ColumnType::NVarchar => "nvarchar",
        ColumnType::NChar => "nchar",
        ColumnType::Xml => "xml",
        ColumnType::Udt => "udt",
        ColumnType::Text => "text",
        ColumnType::Image => "image",
        ColumnType::NText => "ntext",
        ColumnType::SSVariant => "sql_variant",
    }
}

fn decode_inner(data: ColumnData<'static>) -> Result<CellValue, String> {
    Ok(match data {
        ColumnData::U8(value) => match value {
            Some(value) => CellValue::Int(i64::from(value)),
            None => CellValue::Null,
        },
        ColumnData::I16(value) => match value {
            Some(value) => CellValue::Int(i64::from(value)),
            None => CellValue::Null,
        },
        ColumnData::I32(value) => match value {
            Some(value) => CellValue::Int(i64::from(value)),
            None => CellValue::Null,
        },
        ColumnData::I64(value) => match value {
            Some(value) => CellValue::Int(value),
            None => CellValue::Null,
        },
        ColumnData::F32(value) => match value {
            Some(value) => CellValue::Float(f64::from(value)),
            None => CellValue::Null,
        },
        ColumnData::F64(value) => match value {
            Some(value) => CellValue::Float(value),
            None => CellValue::Null,
        },
        ColumnData::Bit(value) => match value {
            Some(value) => CellValue::Bool(value),
            None => CellValue::Null,
        },
        ColumnData::String(value) => match value {
            Some(value) => text(value.into_owned()),
            None => CellValue::Null,
        },
        ColumnData::Guid(value) => match value {
            Some(value) => text(value.to_string()),
            None => CellValue::Null,
        },
        ColumnData::Binary(value) => match value {
            Some(value) => CellValue::Bytes(Arc::from(value.into_owned())),
            None => CellValue::Null,
        },
        ColumnData::Numeric(value) => match value {
            // tiberius' `Display` prints a trailing dot for scale 0 and mis-renders negative
            // fractional values, so format the unscaled i128 directly.
            Some(value) => text(format_numeric(value)),
            None => CellValue::Null,
        },
        ColumnData::Xml(value) => match value {
            Some(value) => text(value.into_owned().into_string()),
            None => CellValue::Null,
        },
        ColumnData::DateTime(value) => match value {
            Some(value) => text(format_datetime(value)?),
            None => CellValue::Null,
        },
        ColumnData::SmallDateTime(value) => match value {
            Some(value) => text(format_smalldatetime(value)?),
            None => CellValue::Null,
        },
        ColumnData::Date(value) => match value {
            Some(value) => text(format_date(value)?),
            None => CellValue::Null,
        },
        ColumnData::Time(value) => match value {
            Some(value) => text(format_time(value)?),
            None => CellValue::Null,
        },
        ColumnData::DateTime2(value) => match value {
            Some(value) => text(format_datetime2(value)?),
            None => CellValue::Null,
        },
        ColumnData::DateTimeOffset(value) => match value {
            Some(value) => text(format_datetimeoffset(value)?),
            None => CellValue::Null,
        },
    })
}

fn text(value: String) -> CellValue {
    CellValue::Text(Arc::from(value))
}

fn format_date(value: SqlDate) -> Result<String, String> {
    let date = date_from_days_since_year_one(value.days())?;
    Ok(format_date_iso(date))
}

fn format_time(value: SqlTime) -> Result<String, String> {
    Ok(format_time_iso(time_from_sql_time(value)?))
}

fn format_datetime(value: SqlDateTime) -> Result<String, String> {
    let date = date_from_days_since_1900(value.days())?;
    let fragments = u64::from(value.seconds_fragments());
    // `datetime` resolution is 1/300 second, but SQL Server only renders (and reliably parses
    // in a `CONVERT(..., 121)` cast) millisecond precision. Round to the nearest millisecond
    // instead of emitting up to seven fractional digits.
    let millis = (fragments * 1000 + 150) / 300;
    let seconds = millis / 1000;
    if seconds >= SECONDS_PER_DAY {
        return Err(format!(
            "datetime value {fragments} fragments is outside a single day"
        ));
    }
    let time = NaiveTime::from_num_seconds_from_midnight_opt(
        seconds as u32,
        ((millis % 1000) as u32) * 1_000_000,
    )
    .ok_or_else(|| format!("datetime value {fragments} fragments is invalid"))?;
    Ok(format_datetime_iso(date, time))
}

fn format_smalldatetime(value: SmallDateTime) -> Result<String, String> {
    let date = date_from_days_since_1900(i32::from(value.days()))?;
    // `smalldatetime` stores whole minutes since midnight despite the tiberius field name.
    let nanos = u64::from(value.seconds_fragments()) * 60 * NANOS_PER_SECOND;
    let time = time_from_nanos(nanos)?;
    Ok(format_datetime_iso(date, time))
}

fn format_datetime2(value: DateTime2) -> Result<String, String> {
    let date = date_from_days_since_year_one(value.date().days())?;
    let time = time_from_sql_time(value.time())?;
    Ok(format_datetime_iso(date, time))
}

fn format_datetimeoffset(value: DateTimeOffset) -> Result<String, String> {
    let datetime2 = value.datetime2();
    let date = date_from_days_since_year_one(datetime2.date().days())?;
    let time = time_from_sql_time(datetime2.time())?;
    // TDS carries `datetimeoffset` as a UTC datetime plus the offset in minutes, so the local
    // wall-clock value must be reconstructed before formatting it next to the offset.
    let offset = value.offset();
    let utc = NaiveDateTime::new(date, time);
    let local = utc
        .checked_add_signed(TimeDelta::minutes(i64::from(offset)))
        .ok_or_else(|| format!("datetimeoffset with offset {offset} is out of range"))?;
    let sign = if offset < 0 { '-' } else { '+' };
    let absolute = offset.unsigned_abs();
    let hours = absolute / 60;
    let minutes = absolute % 60;
    Ok(format!(
        "{}{sign}{hours:02}:{minutes:02}",
        format_datetime_iso(local.date(), local.time())
    ))
}

fn time_from_sql_time(value: SqlTime) -> Result<NaiveTime, String> {
    let scale = value.scale();
    if scale > 9 {
        return Err(format!("time scale {scale} is out of range"));
    }
    // One increment is 10^-scale seconds; convert to nanoseconds before building the time.
    let factor = 10u64.pow(u32::from(9 - scale));
    let nanos = value
        .increments()
        .checked_mul(factor)
        .ok_or_else(|| format!("time value {} overflows nanoseconds", value.increments()))?;
    time_from_nanos(nanos)
}

fn time_from_nanos(nanos: u64) -> Result<NaiveTime, String> {
    let seconds = nanos / NANOS_PER_SECOND;
    let subsecond = (nanos % NANOS_PER_SECOND) as u32;
    if seconds >= SECONDS_PER_DAY {
        return Err(format!(
            "time value {nanos} nanoseconds is outside a single day"
        ));
    }

    NaiveTime::from_num_seconds_from_midnight_opt(seconds as u32, subsecond)
        .ok_or_else(|| format!("time value {nanos} nanoseconds is invalid"))
}

fn date_from_days_since_year_one(days: u32) -> Result<NaiveDate, String> {
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1).expect("year one is a valid chrono date (const)");
    epoch
        .checked_add_signed(TimeDelta::days(i64::from(days)))
        .ok_or_else(|| format!("date value {days} days after 0001-01-01 is out of range"))
}

fn date_from_days_since_1900(days: i32) -> Result<NaiveDate, String> {
    let epoch =
        NaiveDate::from_ymd_opt(1900, 1, 1).expect("1900-01-01 is a valid chrono date (const)");
    epoch
        .checked_add_signed(TimeDelta::days(i64::from(days)))
        .ok_or_else(|| format!("date value {days} days after 1900-01-01 is out of range"))
}

fn format_date_iso(date: NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

fn format_time_iso(time: NaiveTime) -> String {
    let mut out = format!(
        "{:02}:{:02}:{:02}",
        time.hour(),
        time.minute(),
        time.second()
    );
    let nanos = time.nanosecond();
    if nanos > 0 {
        let fraction = format!("{nanos:09}");
        out.push('.');
        out.push_str(fraction.trim_end_matches('0'));
    }
    out
}

fn format_datetime_iso(date: NaiveDate, time: NaiveTime) -> String {
    format!("{} {}", format_date_iso(date), format_time_iso(time))
}

fn format_numeric(value: Numeric) -> String {
    let raw = value.value();
    let scale = value.scale();
    let sign = if raw < 0 { "-" } else { "" };
    let absolute = raw.unsigned_abs();

    if scale == 0 {
        return format!("{sign}{absolute}");
    }

    let divisor = 10u128.pow(u32::from(scale));
    let integer = absolute / divisor;
    let fraction = absolute % divisor;
    format!(
        "{sign}{integer}.{fraction:0width$}",
        width = usize::from(scale)
    )
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use tiberius::xml::XmlData;

    use super::*;

    fn days_since_year_one(year: i32, month: u32, day: u32) -> u32 {
        let date = NaiveDate::from_ymd_opt(year, month, day).unwrap();
        let epoch = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
        u32::try_from(date.signed_duration_since(epoch).num_days()).unwrap()
    }

    fn extractions(hour: u64, minute: u64, second: u64, nanos: u64, scale: u8) -> u64 {
        let total = (hour * 3600 + minute * 60 + second) * NANOS_PER_SECOND + nanos;
        total / 10u64.pow(u32::from(9 - scale))
    }

    fn text_value(cell: CellValue) -> String {
        match cell {
            CellValue::Text(value) => value.to_string(),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn decodes_integers_floats_and_booleans() {
        assert_eq!(decode(ColumnData::U8(Some(255))), CellValue::Int(255));
        assert_eq!(decode(ColumnData::I16(Some(-2))), CellValue::Int(-2));
        assert_eq!(decode(ColumnData::I32(Some(-3))), CellValue::Int(-3));
        assert_eq!(
            decode(ColumnData::I64(Some(9_000_000_000))),
            CellValue::Int(9_000_000_000)
        );
        assert_eq!(decode(ColumnData::F32(Some(1.5))), CellValue::Float(1.5));
        assert_eq!(
            decode(ColumnData::F64(Some(-2.25))),
            CellValue::Float(-2.25)
        );
        assert_eq!(decode(ColumnData::Bit(Some(true))), CellValue::Bool(true));
        assert_eq!(decode(ColumnData::Bit(Some(false))), CellValue::Bool(false));
    }

    #[test]
    fn decodes_strings_guids_binary_and_xml() {
        assert_eq!(
            decode(ColumnData::String(Some(Cow::Borrowed("Ayşe")))),
            CellValue::text("Ayşe")
        );
        assert_eq!(
            decode(ColumnData::Guid(Some(uuid::Uuid::nil()))),
            CellValue::text("00000000-0000-0000-0000-000000000000")
        );
        assert_eq!(
            decode(ColumnData::Binary(Some(Cow::Borrowed(&[0xde, 0xad])))),
            CellValue::Bytes(Arc::from(&[0xde, 0xad][..]))
        );
        assert_eq!(
            decode(ColumnData::Xml(Some(Cow::Owned(XmlData::new(
                "<root><item>1</item></root>"
            ))))),
            CellValue::text("<root><item>1</item></root>")
        );
    }

    #[test]
    fn decodes_numerics_with_scale_and_sign() {
        assert_eq!(
            text_value(decode(ColumnData::Numeric(Some(Numeric::new_with_scale(
                12345, 2
            ))))),
            "123.45"
        );
        assert_eq!(
            text_value(decode(ColumnData::Numeric(Some(Numeric::new_with_scale(
                -1234, 2
            ))))),
            "-12.34"
        );
        assert_eq!(
            text_value(decode(ColumnData::Numeric(Some(Numeric::new_with_scale(
                -5, 2
            ))))),
            "-0.05"
        );
        assert_eq!(
            text_value(decode(ColumnData::Numeric(Some(Numeric::new_with_scale(
                42, 0
            ))))),
            "42"
        );
        assert_eq!(
            text_value(decode(ColumnData::Numeric(Some(Numeric::new_with_scale(
                0, 3
            ))))),
            "0.000"
        );
    }

    #[test]
    fn decodes_dates_and_times_as_iso_strings() {
        assert_eq!(
            text_value(decode(ColumnData::Date(Some(SqlDate::new(
                days_since_year_one(2024, 1, 1)
            ))))),
            "2024-01-01"
        );
        assert_eq!(
            text_value(decode(ColumnData::Time(Some(SqlTime::new(
                extractions(12, 34, 56, 789_000_000, 7),
                7
            ))))),
            "12:34:56.789"
        );
        assert_eq!(
            text_value(decode(ColumnData::DateTime(Some(SqlDateTime::new(1, 300))))),
            "1900-01-02 00:00:01"
        );
        assert_eq!(
            text_value(decode(ColumnData::SmallDateTime(Some(SmallDateTime::new(
                1, 60
            ))))),
            "1900-01-02 01:00:00"
        );

        let datetime2 = DateTime2::new(
            SqlDate::new(days_since_year_one(2024, 2, 29)),
            SqlTime::new(extractions(23, 59, 59, 123_456_700, 7), 7),
        );
        assert_eq!(
            text_value(decode(ColumnData::DateTime2(Some(datetime2)))),
            "2024-02-29 23:59:59.1234567"
        );
        assert_eq!(
            text_value(decode(ColumnData::DateTimeOffset(Some(
                DateTimeOffset::new(datetime2, 180)
            )))),
            "2024-03-01 02:59:59.1234567+03:00"
        );

        let midnight = DateTime2::new(
            SqlDate::new(days_since_year_one(2024, 1, 1)),
            SqlTime::new(0, 7),
        );
        assert_eq!(
            text_value(decode(ColumnData::DateTimeOffset(Some(
                DateTimeOffset::new(midnight, -330)
            )))),
            "2023-12-31 18:30:00-05:30"
        );
    }

    #[test]
    fn datetime_fractions_are_validated_to_millisecond_precision() {
        // `datetime` stores 1/300 second ticks; SQL Server displays it rounded to milliseconds.
        assert_eq!(
            text_value(decode(ColumnData::DateTime(Some(SqlDateTime::new(0, 1))))),
            "1900-01-01 00:00:00.003"
        );
        assert_eq!(
            text_value(decode(ColumnData::DateTime(Some(SqlDateTime::new(0, 2))))),
            "1900-01-01 00:00:00.007"
        );
        assert_eq!(
            text_value(decode(ColumnData::DateTime(Some(SqlDateTime::new(0, 3))))),
            "1900-01-01 00:00:00.01"
        );

        let rendered = text_value(decode(ColumnData::DateTime(Some(SqlDateTime::new(
            0, 12345,
        )))));
        let fraction = rendered
            .split('.')
            .nth(1)
            .expect("datetime with a sub-second value renders a fraction");
        assert!(
            fraction.len() <= 3,
            "datetime fraction must have at most millisecond precision: {rendered}"
        );

        let smalldatetime = text_value(decode(ColumnData::SmallDateTime(Some(
            SmallDateTime::new(0, 61),
        ))));
        assert_eq!(smalldatetime, "1900-01-01 01:01:00");
        assert!(!smalldatetime.contains('.'));
    }

    #[test]
    fn decodes_nulls() {
        let nulls: [ColumnData<'static>; 18] = [
            ColumnData::U8(None),
            ColumnData::I16(None),
            ColumnData::I32(None),
            ColumnData::I64(None),
            ColumnData::F32(None),
            ColumnData::F64(None),
            ColumnData::Bit(None),
            ColumnData::String(None),
            ColumnData::Guid(None),
            ColumnData::Binary(None),
            ColumnData::Numeric(None),
            ColumnData::Xml(None),
            ColumnData::DateTime(None),
            ColumnData::SmallDateTime(None),
            ColumnData::Date(None),
            ColumnData::Time(None),
            ColumnData::DateTime2(None),
            ColumnData::DateTimeOffset(None),
        ];
        for value in nulls {
            assert_eq!(decode(value), CellValue::Null);
        }
    }

    #[test]
    fn malformed_values_are_marked_without_panicking() {
        let overflow = decode(ColumnData::Time(Some(SqlTime::new(u64::MAX, 7))));
        assert!(matches!(
            overflow,
            CellValue::Other(message) if message.contains("decode error")
        ));

        let outside_day = decode(ColumnData::Time(Some(SqlTime::new(
            SECONDS_PER_DAY * 10,
            0,
        ))));
        assert!(matches!(
            outside_day,
            CellValue::Other(message) if message.contains("decode error")
        ));
    }

    #[test]
    fn column_type_names_cover_common_types() {
        assert_eq!(column_type_name(ColumnType::Int4), "int");
        assert_eq!(column_type_name(ColumnType::NVarchar), "nvarchar");
        assert_eq!(
            column_type_name(ColumnType::DatetimeOffsetn),
            "datetimeoffset"
        );
        assert_eq!(column_type_name(ColumnType::Bitn), "bit");
        assert_eq!(column_type_name(ColumnType::NText), "ntext");
    }
}
