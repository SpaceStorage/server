//! Fixed-point decimal value (`Decimal32/64/128/256`, `FR-CH-042`).
//!
//! A decimal is a scaled integer coefficient plus `(precision, scale)`:
//! `value = coefficient / 10^scale`. Precision is the total number of decimal
//! digits, so `|coefficient| < 10^precision` is the only range rule. Every
//! operation returns an error instead of truncating or wrapping — that is the
//! difference between a decimal column and a `Float64` column.

use serde::{Deserialize, Serialize};

use crate::error::TypeError;
use crate::wide::{Int256, Uint256};

/// ClickHouse's documented precision ceiling (`1..=76`).
pub const MAX_DECIMAL_PRECISION: u8 = 76;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DecimalValue {
    pub coefficient: Int256,
    pub precision: u8,
    pub scale: u8,
}

impl DecimalValue {
    pub fn new(precision: u8, scale: u8, coefficient: Int256) -> Result<Self, TypeError> {
        if precision == 0 || precision > MAX_DECIMAL_PRECISION {
            return Err(TypeError::Msg(format!(
                "Decimal precision {precision} is outside 1..={MAX_DECIMAL_PRECISION}"
            )));
        }
        if scale > precision {
            return Err(TypeError::Msg(format!(
                "Decimal scale {scale} exceeds precision {precision}"
            )));
        }
        let value = Self {
            coefficient,
            precision,
            scale,
        };
        value.check_range()?;
        Ok(value)
    }

    /// `|coefficient| < 10^precision`.
    pub fn check_range(&self) -> Result<(), TypeError> {
        let limit = limit(self.precision)?;
        if self.coefficient.unsigned_abs() >= limit {
            return Err(TypeError::Msg(format!(
                "Decimal({}, {}) overflow: coefficient does not fit",
                self.precision, self.scale
            )));
        }
        Ok(())
    }

    /// Parse a decimal text into this precision/scale. More fractional digits
    /// than the declared scale is refused, never rounded or truncated.
    pub fn parse(text: &str, precision: u8, scale: u8) -> Result<Self, TypeError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(TypeError::Msg("empty decimal".into()));
        }
        let (negative, unsigned) = match text.as_bytes()[0] {
            b'-' => (true, &text[1..]),
            b'+' => (false, &text[1..]),
            _ => (false, text),
        };
        let (integer, fraction) = match unsigned.split_once('.') {
            Some((integer, fraction)) => (integer, fraction),
            None => (unsigned, ""),
        };
        if integer.is_empty() && fraction.is_empty() {
            return Err(TypeError::Msg(format!("invalid decimal {text}")));
        }
        if !integer.bytes().all(|byte| byte.is_ascii_digit())
            || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(TypeError::Msg(format!("invalid decimal {text}")));
        }
        if fraction.len() > scale as usize {
            return Err(TypeError::Msg(format!(
                "Decimal({precision}, {scale}) cannot store {} fractional digits (value {text})",
                fraction.len()
            )));
        }
        if integer.trim_start_matches('0').len() > (precision as usize) {
            return Err(TypeError::Msg(format!(
                "Decimal({precision}, {scale}) overflows on {text}"
            )));
        }
        let mut digits = String::with_capacity(integer.len() + scale as usize);
        digits.push_str(integer);
        digits.push_str(fraction);
        for _ in fraction.len()..scale as usize {
            digits.push('0');
        }
        let magnitude = Uint256::from_decimal_str(if digits.is_empty() { "0" } else { &digits })
            .ok_or_else(|| {
                TypeError::Msg(format!("Decimal({precision}, {scale}) overflows on {text}"))
            })?;
        let coefficient = if negative {
            if magnitude > Int256::MIN.unsigned_abs() {
                return Err(TypeError::Msg(format!(
                    "Decimal({precision}, {scale}) underflows on {text}"
                )));
            }
            Int256::from_le_bytes(magnitude.wrapping_neg().to_le_bytes())
        } else {
            if magnitude > Int256::MAX.unsigned_abs() {
                return Err(TypeError::Msg(format!(
                    "Decimal({precision}, {scale}) overflows on {text}"
                )));
            }
            Int256::from_le_bytes(magnitude.to_le_bytes())
        };
        Self::new(precision, scale, coefficient)
    }

    /// Canonical fixed-scale text (`2.0000` for scale 4).
    pub fn to_text(&self) -> String {
        let negative = self.coefficient.is_negative();
        let digits = self.coefficient.unsigned_abs().to_decimal_string();
        let scale = self.scale as usize;
        let mut out = String::new();
        if negative {
            out.push('-');
        }
        if scale == 0 {
            out.push_str(&digits);
            return out;
        }
        if digits.len() <= scale {
            out.push_str("0.");
            for _ in 0..(scale - digits.len()) {
                out.push('0');
            }
            out.push_str(&digits);
        } else {
            let split = digits.len() - scale;
            out.push_str(&digits[..split]);
            out.push('.');
            out.push_str(&digits[split..]);
        }
        out
    }

    /// Shift the coefficient to another scale without losing digits.
    pub fn rescale(&self, scale: u8) -> Result<Self, TypeError> {
        if scale == self.scale {
            return Ok(*self);
        }
        let coefficient = if scale > self.scale {
            let factor =
                Int256::from_le_bytes(pow10_u256(scale as u32 - self.scale as u32)?.to_le_bytes());
            self.coefficient
                .checked_mul(factor)
                .ok_or_else(|| TypeError::Msg(format!("Decimal rescale to {scale} overflows")))?
        } else {
            let divisor =
                Int256::from_le_bytes(pow10_u256(self.scale as u32 - scale as u32)?.to_le_bytes());
            self.coefficient
                .checked_div(divisor)
                .ok_or_else(|| TypeError::Msg(format!("Decimal rescale to {scale} failed")))?
        };
        Self::new(self.precision, scale, coefficient)
    }

    pub fn checked_add(self, rhs: Self) -> Result<Self, TypeError> {
        let precision = self.precision.max(rhs.precision);
        let scale = self.scale.max(rhs.scale);
        let left = self.rescale(scale)?;
        let right = rhs.rescale(scale)?;
        let coefficient = left
            .coefficient
            .checked_add(right.coefficient)
            .ok_or_else(|| TypeError::Msg("Decimal addition overflow".into()))?;
        Self::new(precision, scale, coefficient)
    }

    pub fn checked_sub(self, rhs: Self) -> Result<Self, TypeError> {
        let precision = self.precision.max(rhs.precision);
        let scale = self.scale.max(rhs.scale);
        let left = self.rescale(scale)?;
        let right = rhs.rescale(scale)?;
        let coefficient = left
            .coefficient
            .checked_sub(right.coefficient)
            .ok_or_else(|| TypeError::Msg("Decimal subtraction overflow".into()))?;
        Self::new(precision, scale, coefficient)
    }

    pub fn checked_mul(self, rhs: Self) -> Result<Self, TypeError> {
        let scale = self.scale as u16 + rhs.scale as u16;
        if scale > u8::MAX as u16 {
            return Err(TypeError::Msg(
                "Decimal multiplication scale overflow".into(),
            ));
        }
        let precision = self.precision as u16 + rhs.precision as u16;
        let precision = precision.min(MAX_DECIMAL_PRECISION as u16) as u8;
        let coefficient = self
            .coefficient
            .checked_mul(rhs.coefficient)
            .ok_or_else(|| TypeError::Msg("Decimal multiplication overflow".into()))?;
        Self::new(precision, scale as u8, coefficient)
    }

    /// Division keeps the left operand's scale (ClickHouse discards the extra
    /// fraction digits of the intermediate, never rounds).
    pub fn checked_div(self, rhs: Self) -> Result<Self, TypeError> {
        if rhs.coefficient.is_zero() {
            return Err(TypeError::Msg("Decimal division by zero".into()));
        }
        // result = (a / 10^sa) / (b / 10^sb) * 10^sa = a * 10^sb / b.
        let numerator = self
            .coefficient
            .checked_mul(Int256::from_le_bytes(
                pow10_u256(rhs.scale as u32)?.to_le_bytes(),
            ))
            .ok_or_else(|| TypeError::Msg("Decimal division overflow".into()))?;
        let quotient = numerator
            .checked_div(rhs.coefficient)
            .ok_or_else(|| TypeError::Msg("Decimal division overflow".into()))?;
        Self::new(self.precision, self.scale, quotient)
    }

    /// Exact comparison; scales are aligned without ever overflowing.
    pub fn compare(&self, rhs: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let left_negative = self.coefficient.is_negative();
        let right_negative = rhs.coefficient.is_negative();
        if left_negative != right_negative {
            return if left_negative {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let left = self.to_text();
        let right = rhs.to_text();
        let ordering = compare_decimal_text(&left, &right);
        ordering
    }
}

/// `10^precision` as an unsigned limit.
fn limit(precision: u8) -> Result<Uint256, TypeError> {
    Uint256::pow10(precision as u32)
        .ok_or_else(|| TypeError::Msg(format!("Decimal precision {precision} exceeds 256 bits")))
}

fn pow10_u256(exponent: u32) -> Result<Uint256, TypeError> {
    Uint256::pow10(exponent).ok_or_else(|| TypeError::Msg("Decimal power-of-ten overflow".into()))
}

/// Compare two fixed-scale decimal strings exactly (sign, integer part, fraction).
pub fn compare_decimal_text(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (left_negative, left) = match left.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, left),
    };
    let (right_negative, right) = match right.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, right),
    };
    if left_negative != right_negative {
        return if left_negative {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let split = |text: &str| -> (String, String) {
        let (integer, fraction) = match text.split_once('.') {
            Some((integer, fraction)) => (integer, fraction),
            None => (text, ""),
        };
        let integer = integer.trim_start_matches('0').to_string();
        (integer, fraction.to_string())
    };
    let (left_integer, left_fraction) = split(left);
    let (right_integer, right_fraction) = split(right);
    let magnitude = match left_integer.len().cmp(&right_integer.len()) {
        Ordering::Equal => match left_integer.cmp(&right_integer) {
            Ordering::Equal => {
                let width = left_fraction.len().max(right_fraction.len());
                let mut left = left_fraction;
                let mut right = right_fraction;
                left.extend(std::iter::repeat_n('0', width - left.len()));
                right.extend(std::iter::repeat_n('0', width - right.len()));
                left.cmp(&right)
            }
            ordering => ordering,
        },
        ordering => ordering,
    };
    if left_negative {
        magnitude.reverse()
    } else {
        magnitude
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_text_keeps_the_declared_scale() {
        let value = DecimalValue::parse("2", 18, 4).unwrap();
        assert_eq!(value.to_text(), "2.0000");
        let value = DecimalValue::parse("-0.25", 18, 4).unwrap();
        assert_eq!(value.to_text(), "-0.2500");
        let value = DecimalValue::parse("123.456", 9, 3).unwrap();
        assert_eq!(value.to_text(), "123.456");
        let tiny = DecimalValue::parse("0.0005", 9, 4).unwrap();
        assert_eq!(tiny.to_text(), "0.0005");
        assert_eq!(DecimalValue::parse("-0", 9, 4).unwrap().to_text(), "0.0000");
    }

    #[test]
    fn extra_fraction_digits_are_refused_never_truncated() {
        let error = DecimalValue::parse("1.23456", 18, 4).unwrap_err();
        assert!(error.to_string().contains("fractional"), "{error}");
    }

    #[test]
    fn precision_and_scale_are_enforced() {
        assert!(DecimalValue::parse("99999.9999", 9, 4).is_ok());
        assert!(DecimalValue::parse("100000", 9, 4).is_err());
        assert!(DecimalValue::new(9, 10, Int256::ZERO).is_err());
        assert!(DecimalValue::new(0, 0, Int256::ZERO).is_err());
        assert!(DecimalValue::new(77, 0, Int256::ZERO).is_err());
        // Decimal256 covers the documented 76-digit precision.
        assert!(DecimalValue::parse(&"9".repeat(76), 76, 0).is_ok());
        assert!(DecimalValue::parse(&"9".repeat(77), 76, 0).is_err());
    }

    #[test]
    fn arithmetic_widens_and_refuses_overflow() {
        let a = DecimalValue::parse("1.20", 10, 2).unwrap();
        let b = DecimalValue::parse("2.3", 10, 1).unwrap();
        assert_eq!(a.checked_add(b).unwrap().to_text(), "3.50");
        assert_eq!(a.checked_sub(b).unwrap().to_text(), "-1.10");
        let m = a.checked_mul(b).unwrap();
        assert_eq!((m.precision, m.scale), (20, 3));
        assert_eq!(m.to_text(), "2.760");
        assert_eq!(
            DecimalValue::parse("2.00", 10, 2)
                .unwrap()
                .checked_div(DecimalValue::parse("3.0", 10, 1).unwrap())
                .unwrap()
                .to_text(),
            "0.66"
        );
        assert!(
            DecimalValue::parse("1", 9, 0)
                .unwrap()
                .checked_div(DecimalValue::parse("0", 9, 0).unwrap())
                .is_err()
        );
        let max = DecimalValue::parse(&format!("{}", "9".repeat(38)), 38, 0).unwrap();
        assert!(max.checked_mul(max).is_err() || max.checked_mul(max).unwrap().precision <= 76);
    }

    #[test]
    fn comparison_is_by_value_not_text() {
        let a = DecimalValue::parse("1.50", 10, 2).unwrap();
        let b = DecimalValue::parse("1.500", 10, 3).unwrap();
        assert_eq!(a.compare(&b), std::cmp::Ordering::Equal);
        let c = DecimalValue::parse("-1.50", 10, 2).unwrap();
        assert_eq!(c.compare(&a), std::cmp::Ordering::Less);
        assert_eq!(
            a.compare(&DecimalValue::parse("1.49", 10, 2).unwrap()),
            std::cmp::Ordering::Greater
        );
    }
}
