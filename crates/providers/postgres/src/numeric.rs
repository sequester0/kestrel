//! Decoder for PostgreSQL's binary `NUMERIC` wire format.
//!
//! The format is documented in `src/backend/utils/adt/numeric.c`: a 16-bit digit count, a signed
//! base-10000 weight, a 16-bit sign, a 16-bit display scale and the base-10000 digits themselves.
//! Values are returned as decimal strings so no precision is lost.

use std::fmt::Write as _;

/// Sign bit patterns from `numeric.c`.
const SIGN_POSITIVE: u16 = 0x0000;
const SIGN_NEGATIVE: u16 = 0x4000;
const SIGN_NAN: u16 = 0xC000;
const SIGN_POSITIVE_INFINITY: u16 = 0xD000;
const SIGN_NEGATIVE_INFINITY: u16 = 0xF000;

/// Decodes a binary `NUMERIC` value into its PostgreSQL textual representation.
///
/// Returns an error for truncated or malformed input; it never panics.
pub fn decode(raw: &[u8]) -> Result<String, String> {
    let mut cursor = Cursor::new(raw);

    let ndigits = cursor.read_i16()?;
    let weight = i32::from(cursor.read_i16()?);
    let sign = cursor.read_u16()?;
    let dscale = cursor.read_u16()?;

    match sign {
        SIGN_NAN => return Ok("NaN".to_string()),
        SIGN_POSITIVE_INFINITY => return Ok("Infinity".to_string()),
        SIGN_NEGATIVE_INFINITY => return Ok("-Infinity".to_string()),
        SIGN_POSITIVE | SIGN_NEGATIVE => {}
        other => return Err(format!("unknown numeric sign 0x{other:04x}")),
    }

    if ndigits < 0 {
        return Err(format!("negative numeric digit count {ndigits}"));
    }

    let mut digits = Vec::with_capacity(ndigits as usize);
    for _ in 0..ndigits {
        let digit = cursor.read_i16()?;
        if !(0..=9999).contains(&digit) {
            return Err(format!("numeric digit out of range: {digit}"));
        }
        digits.push(digit as u32);
    }

    if !cursor.is_empty() {
        return Err(format!(
            "numeric payload has {} trailing bytes",
            cursor.remaining()
        ));
    }

    Ok(render(
        &digits,
        weight,
        dscale as usize,
        sign == SIGN_NEGATIVE,
    ))
}

fn render(digits: &[u32], weight: i32, dscale: usize, negative: bool) -> String {
    let is_zero = digits.iter().all(|digit| *digit == 0);

    let mut out = String::new();
    if negative && !is_zero {
        out.push('-');
    }

    if weight >= 0 {
        for index in 0..=weight {
            let digit = digits.get(index as usize).copied().unwrap_or(0);
            if index == 0 {
                let _ = write!(out, "{digit}");
            } else {
                let _ = write!(out, "{digit:04}");
            }
        }
    } else {
        out.push('0');
    }

    if dscale > 0 {
        let mut fraction = String::with_capacity(dscale + 4);

        // A negative weight means the first stored digit starts below the decimal point. When the
        // weight is -2 the first digit covers 10^-8..10^-5, so four decimal digits are skipped.
        if weight < 0 {
            let leading_zeros = (-weight - 1) as usize * 4;
            fraction.extend(std::iter::repeat_n('0', leading_zeros));
        }

        let mut index = if weight >= 0 {
            (weight as usize).saturating_add(1)
        } else {
            0
        };
        while fraction.len() < dscale {
            let digit = digits.get(index).copied().unwrap_or(0);
            let _ = write!(fraction, "{digit:04}");
            index = index.saturating_add(1);
        }
        fraction.truncate(dscale);

        out.push('.');
        out.push_str(&fraction);
    }

    out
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

    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or_else(|| "numeric payload offset overflow".to_string())?;
        let bytes = self
            .data
            .get(self.offset..end)
            .ok_or_else(|| format!("truncated numeric payload: need {len} bytes"))?;
        self.offset = end;
        Ok(bytes)
    }

    fn read_i16(&mut self) -> Result<i16, String> {
        let bytes = self.take(2)?;
        Ok(i16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(ndigits: i16, weight: i16, sign: u16, dscale: u16, digits: &[i16]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + digits.len() * 2);
        bytes.extend_from_slice(&ndigits.to_be_bytes());
        bytes.extend_from_slice(&weight.to_be_bytes());
        bytes.extend_from_slice(&sign.to_be_bytes());
        bytes.extend_from_slice(&dscale.to_be_bytes());
        for digit in digits {
            bytes.extend_from_slice(&digit.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn decodes_zero() {
        assert_eq!(decode(&encode(0, 0, SIGN_POSITIVE, 0, &[])).unwrap(), "0");
        assert_eq!(
            decode(&encode(0, 0, SIGN_POSITIVE, 2, &[])).unwrap(),
            "0.00"
        );
    }

    #[test]
    fn decodes_negative_decimal() {
        assert_eq!(
            decode(&encode(2, 0, SIGN_NEGATIVE, 3, &[12, 3400])).unwrap(),
            "-12.340"
        );
    }

    #[test]
    fn decodes_positive_integer() {
        assert_eq!(
            decode(&encode(1, 1, SIGN_POSITIVE, 0, &[1])).unwrap(),
            "10000"
        );
        assert_eq!(
            decode(&encode(1, 2, SIGN_POSITIVE, 0, &[1])).unwrap(),
            "100000000"
        );
    }

    #[test]
    fn decodes_small_fraction() {
        assert_eq!(
            decode(&encode(1, -1, SIGN_POSITIVE, 4, &[5])).unwrap(),
            "0.0005"
        );
        assert_eq!(
            decode(&encode(1, -2, SIGN_POSITIVE, 8, &[5])).unwrap(),
            "0.00000005"
        );
    }

    #[test]
    fn decodes_large_value() {
        let value = decode(&encode(1, 7, SIGN_POSITIVE, 0, &[100])).unwrap();
        assert_eq!(value, format!("1{}", "0".repeat(30)));
    }

    #[test]
    fn decodes_special_values() {
        assert_eq!(decode(&encode(0, 0, SIGN_NAN, 0, &[])).unwrap(), "NaN");
        assert_eq!(
            decode(&encode(0, 0, SIGN_POSITIVE_INFINITY, 0, &[])).unwrap(),
            "Infinity"
        );
        assert_eq!(
            decode(&encode(0, 0, SIGN_NEGATIVE_INFINITY, 0, &[])).unwrap(),
            "-Infinity"
        );
    }

    #[test]
    fn rejects_truncated_payloads_without_panicking() {
        assert!(decode(&[]).is_err());
        assert!(decode(&[0, 0, 0]).is_err());
        assert!(decode(&[0, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(decode(&encode(2, 0, SIGN_POSITIVE, 0, &[1])).is_err());
    }

    #[test]
    fn rejects_malformed_values() {
        assert!(decode(&encode(1, 0, 0x1234, 0, &[1])).is_err());
        assert!(decode(&encode(-1, 0, SIGN_POSITIVE, 0, &[])).is_err());
        assert!(decode(&encode(1, 0, SIGN_POSITIVE, 0, &[10000])).is_err());
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut bytes = encode(1, 0, SIGN_POSITIVE, 0, &[1]);
        bytes.push(0);
        assert!(decode(&bytes).is_err());
    }

    #[test]
    fn negative_zero_has_no_sign() {
        assert_eq!(decode(&encode(0, 0, SIGN_NEGATIVE, 0, &[])).unwrap(), "0");
    }
}
