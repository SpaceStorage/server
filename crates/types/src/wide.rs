//! 256-bit integers for the `025` W3 widths (`Int256`/`UInt256`) and the
//! `Decimal256` coefficient (`FR-CH-041/042`).
//!
//! Pure Rust, no big-integer crate: four little-endian `u64` limbs give the
//! exact value range ClickHouse documents for `UInt256` / `Int256`, and the
//! operations the columnar codec and the decimal arithmetic need (add, sub,
//! mul, div/rem, compare, decimal text). Every fallible operation returns
//! `None` on overflow — a caller never gets a silent wrap.

use serde::{Deserialize, Serialize};

/// Unsigned 256-bit integer, little-endian limbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Uint256 {
    limbs: [u64; 4],
}

impl Default for Uint256 {
    fn default() -> Self {
        Self::ZERO
    }
}

impl Uint256 {
    pub const ZERO: Self = Self { limbs: [0; 4] };
    pub const ONE: Self = Self {
        limbs: [1, 0, 0, 0],
    };
    pub const MAX: Self = Self {
        limbs: [u64::MAX; 4],
    };

    pub const fn from_u64(value: u64) -> Self {
        Self {
            limbs: [value, 0, 0, 0],
        }
    }

    pub const fn from_u128(value: u128) -> Self {
        Self {
            limbs: [value as u64, (value >> 64) as u64, 0, 0],
        }
    }

    pub fn to_u128(self) -> Option<u128> {
        if self.limbs[2] != 0 || self.limbs[3] != 0 {
            return None;
        }
        Some(self.limbs[0] as u128 | ((self.limbs[1] as u128) << 64))
    }

    pub fn to_u64(self) -> Option<u64> {
        if self.limbs[1] != 0 || self.limbs[2] != 0 || self.limbs[3] != 0 {
            return None;
        }
        Some(self.limbs[0])
    }

    pub fn is_zero(self) -> bool {
        self.limbs == [0; 4]
    }

    pub fn is_negative(self) -> bool {
        false
    }

    /// Highest set bit plus one; `0` for zero.
    pub fn bits(self) -> u32 {
        for index in (0..4).rev() {
            if self.limbs[index] != 0 {
                return index as u32 * 64 + (64 - self.limbs[index].leading_zeros());
            }
        }
        0
    }

    pub fn bit(self, index: u32) -> bool {
        if index >= 256 {
            return false;
        }
        (self.limbs[(index / 64) as usize] >> (index % 64)) & 1 == 1
    }

    fn set_bit(&mut self, index: u32) {
        if index < 256 {
            self.limbs[(index / 64) as usize] |= 1 << (index % 64);
        }
    }

    fn shl1(&mut self) {
        let mut carry = 0u64;
        for limb in self.limbs.iter_mut() {
            let next = *limb >> 63;
            *limb = (*limb << 1) | carry;
            carry = next;
        }
    }

    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for index in 0..4 {
            let sum = self.limbs[index] as u128 + rhs.limbs[index] as u128 + carry;
            out[index] = sum as u64;
            carry = sum >> 64;
        }
        if carry != 0 {
            return None;
        }
        Some(Self { limbs: out })
    }

    pub fn wrapping_add(self, rhs: Self) -> Self {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for index in 0..4 {
            let sum = self.limbs[index] as u128 + rhs.limbs[index] as u128 + carry;
            out[index] = sum as u64;
            carry = sum >> 64;
        }
        Self { limbs: out }
    }

    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        let mut out = [0u64; 4];
        let mut borrow = 0i128;
        for index in 0..4 {
            let diff = self.limbs[index] as i128 - rhs.limbs[index] as i128 - borrow;
            if diff < 0 {
                out[index] = (diff + (1i128 << 64)) as u64;
                borrow = 1;
            } else {
                out[index] = diff as u64;
                borrow = 0;
            }
        }
        if borrow != 0 {
            return None;
        }
        Some(Self { limbs: out })
    }

    pub fn wrapping_sub(self, rhs: Self) -> Self {
        let mut out = [0u64; 4];
        let mut borrow = 0u128;
        for index in 0..4 {
            let (diff, first) = self.limbs[index].overflowing_sub(rhs.limbs[index]);
            let (diff, second) = diff.overflowing_sub(borrow as u64);
            out[index] = diff;
            borrow = u128::from(first || second);
        }
        Self { limbs: out }
    }

    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        let mut product = [0u64; 8];
        for i in 0..4 {
            let mut carry = 0u128;
            for j in 0..4 {
                let index = i + j;
                let current = product[index] as u128
                    + (self.limbs[i] as u128) * (rhs.limbs[j] as u128)
                    + carry;
                product[index] = current as u64;
                carry = current >> 64;
            }
            let mut index = i + 4;
            let mut carry = carry;
            while carry != 0 {
                if index >= 8 {
                    return None;
                }
                let current = product[index] as u128 + carry;
                product[index] = current as u64;
                carry = current >> 64;
                index += 1;
            }
        }
        if product[4..].iter().any(|limb| *limb != 0) {
            return None;
        }
        Some(Self {
            limbs: [product[0], product[1], product[2], product[3]],
        })
    }

    /// Truncating division and remainder. `None` for a zero divisor.
    pub fn checked_div_rem(self, rhs: Self) -> Option<(Self, Self)> {
        if rhs.is_zero() {
            return None;
        }
        if self < rhs {
            return Some((Self::ZERO, self));
        }
        let mut quotient = Self::ZERO;
        let mut remainder = Self::ZERO;
        for index in (0..256).rev() {
            remainder.shl1();
            if self.bit(index) {
                remainder.limbs[0] |= 1;
            }
            if remainder >= rhs {
                remainder = remainder.checked_sub(rhs)?;
                quotient.set_bit(index);
            }
        }
        Some((quotient, remainder))
    }

    /// Two's-complement negation, used by `Int256`.
    pub fn wrapping_neg(self) -> Self {
        (!self).wrapping_add(Self::ONE)
    }

    pub fn to_le_bytes(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (index, limb) in self.limbs.iter().enumerate() {
            out[index * 8..index * 8 + 8].copy_from_slice(&limb.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: [u8; 32]) -> Self {
        let mut limbs = [0u64; 4];
        for (index, limb) in limbs.iter_mut().enumerate() {
            *limb = u64::from_le_bytes(bytes[index * 8..index * 8 + 8].try_into().unwrap());
        }
        Self { limbs }
    }

    /// `10^exponent`, or `None` when it does not fit 256 bits.
    pub fn pow10(exponent: u32) -> Option<Self> {
        let mut value = Self::ONE;
        for _ in 0..exponent {
            value = value.checked_mul(Self::from_u64(10))?;
        }
        Some(value)
    }

    pub fn to_decimal_string(self) -> String {
        if self.is_zero() {
            return "0".into();
        }
        let ten = Self::from_u64(10);
        let mut value = self;
        let mut digits = Vec::new();
        while !value.is_zero() {
            let (quotient, remainder) = value.checked_div_rem(ten).expect("ten is non-zero");
            digits.push(b'0' + remainder.limbs[0] as u8);
            value = quotient;
        }
        digits.reverse();
        String::from_utf8(digits).expect("ascii digits")
    }

    pub fn from_decimal_str(text: &str) -> Option<Self> {
        let digits = text.as_bytes();
        if digits.is_empty() {
            return None;
        }
        let mut value = Self::ZERO;
        for byte in digits {
            if !byte.is_ascii_digit() {
                return None;
            }
            value = value
                .checked_mul(Self::from_u64(10))?
                .checked_add(Self::from_u64(u64::from(byte - b'0')))?;
        }
        Some(value)
    }
}

impl std::ops::Not for Uint256 {
    type Output = Self;

    fn not(self) -> Self {
        Self {
            limbs: [
                !self.limbs[0],
                !self.limbs[1],
                !self.limbs[2],
                !self.limbs[3],
            ],
        }
    }
}

impl PartialOrd for Uint256 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Uint256 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        for index in (0..4).rev() {
            match self.limbs[index].cmp(&other.limbs[index]) {
                std::cmp::Ordering::Equal => continue,
                ordering => return ordering,
            }
        }
        std::cmp::Ordering::Equal
    }
}

impl std::fmt::Display for Uint256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_decimal_string())
    }
}

/// Signed 256-bit integer in two's complement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Int256 {
    bits: Uint256,
}

impl Default for Int256 {
    fn default() -> Self {
        Self::ZERO
    }
}

impl Int256 {
    pub const ZERO: Self = Self {
        bits: Uint256::ZERO,
    };
    pub const ONE: Self = Self { bits: Uint256::ONE };
    pub const MAX: Self = Self {
        bits: Uint256 {
            limbs: [u64::MAX, u64::MAX, u64::MAX, 0x7fff_ffff_ffff_ffff],
        },
    };
    pub const MIN: Self = Self {
        bits: Uint256 {
            limbs: [0, 0, 0, 0x8000_0000_0000_0000],
        },
    };

    pub const fn from_i64(value: i64) -> Self {
        Self {
            bits: Uint256 {
                limbs: [
                    value as u64,
                    if value < 0 { u64::MAX } else { 0 },
                    if value < 0 { u64::MAX } else { 0 },
                    if value < 0 { u64::MAX } else { 0 },
                ],
            },
        }
    }

    pub const fn from_i128(value: i128) -> Self {
        let low = value as u64;
        let high = (value >> 64) as i64;
        Self {
            bits: Uint256 {
                limbs: [
                    low,
                    high as u64,
                    if high < 0 { u64::MAX } else { 0 },
                    if high < 0 { u64::MAX } else { 0 },
                ],
            },
        }
    }

    pub fn is_negative(self) -> bool {
        self.bits.bit(255)
    }

    pub fn is_zero(self) -> bool {
        self.bits.is_zero()
    }

    pub fn is_positive(self) -> bool {
        !self.is_negative() && !self.is_zero()
    }

    /// Absolute value as an unsigned integer.
    pub fn unsigned_abs(self) -> Uint256 {
        if self.is_negative() {
            self.bits.wrapping_neg()
        } else {
            self.bits
        }
    }

    pub fn checked_neg(self) -> Option<Self> {
        if self == Self::MIN {
            return None;
        }
        Some(Self {
            bits: self.bits.wrapping_neg(),
        })
    }

    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let out = Self {
            bits: self.bits.wrapping_add(rhs.bits),
        };
        if self.is_negative() == rhs.is_negative() && out.is_negative() != self.is_negative() {
            return None;
        }
        Some(out)
    }

    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        let out = Self {
            bits: self.bits.wrapping_sub(rhs.bits),
        };
        if self.is_negative() != rhs.is_negative() && out.is_negative() != self.is_negative() {
            return None;
        }
        Some(out)
    }

    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        let negative = self.is_negative() != rhs.is_negative();
        let magnitude = self.unsigned_abs().checked_mul(rhs.unsigned_abs())?;
        if negative {
            // The magnitude of `Int256::MIN` is exactly 2^255.
            if magnitude > Self::MIN.unsigned_abs() {
                return None;
            }
            Some(Self {
                bits: magnitude.wrapping_neg(),
            })
        } else {
            if magnitude > Self::MAX.unsigned_abs() {
                return None;
            }
            Some(Self { bits: magnitude })
        }
    }

    /// Truncating division (`-7 / 2 == -3`). `None` for a zero divisor and for
    /// `MIN / -1`.
    pub fn checked_div(self, rhs: Self) -> Option<Self> {
        if rhs.is_zero() {
            return None;
        }
        if self == Self::MIN && rhs == Self::from_i64(-1) {
            return None;
        }
        let negative = self.is_negative() != rhs.is_negative();
        let (quotient, _) = self.unsigned_abs().checked_div_rem(rhs.unsigned_abs())?;
        if negative {
            Some(Self {
                bits: quotient.wrapping_neg(),
            })
        } else {
            Some(Self { bits: quotient })
        }
    }

    /// Truncating remainder; the sign follows the dividend.
    pub fn checked_rem(self, rhs: Self) -> Option<Self> {
        if rhs.is_zero() {
            return None;
        }
        if self == Self::MIN && rhs == Self::from_i64(-1) {
            return Some(Self::ZERO);
        }
        let (_, remainder) = self.unsigned_abs().checked_div_rem(rhs.unsigned_abs())?;
        if self.is_negative() {
            Some(Self {
                bits: remainder.wrapping_neg(),
            })
        } else {
            Some(Self { bits: remainder })
        }
    }

    pub fn to_i128(self) -> Option<i128> {
        if self.is_negative() {
            let magnitude = self.unsigned_abs();
            let value = magnitude.to_u128()?;
            if value > (1u128 << 127) {
                return None;
            }
            if value == (1u128 << 127) {
                Some(i128::MIN)
            } else {
                Some(-(value as i128))
            }
        } else {
            let value = self.bits.to_u128()?;
            if value > i128::MAX as u128 {
                return None;
            }
            Some(value as i128)
        }
    }

    pub fn to_i64(self) -> Option<i64> {
        self.to_i128().and_then(|value| i64::try_from(value).ok())
    }

    pub fn to_le_bytes(self) -> [u8; 32] {
        self.bits.to_le_bytes()
    }

    pub fn from_le_bytes(bytes: [u8; 32]) -> Self {
        Self {
            bits: Uint256::from_le_bytes(bytes),
        }
    }

    pub fn to_decimal_string(self) -> String {
        if self.is_negative() {
            format!("-{}", self.unsigned_abs().to_decimal_string())
        } else {
            self.bits.to_decimal_string()
        }
    }

    pub fn from_decimal_str(text: &str) -> Option<Self> {
        let (negative, digits) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let magnitude = Uint256::from_decimal_str(digits)?;
        if negative {
            if magnitude > Self::MIN.unsigned_abs() {
                return None;
            }
            Some(Self {
                bits: magnitude.wrapping_neg(),
            })
        } else {
            if magnitude > Self::MAX.unsigned_abs() {
                return None;
            }
            Some(Self { bits: magnitude })
        }
    }
}

impl PartialOrd for Int256 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Int256 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self.is_negative(), other.is_negative()) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => self.bits.cmp(&other.bits),
        }
    }
}

impl std::fmt::Display for Int256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_decimal_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_round_trips_decimal_text_at_the_edges() {
        assert_eq!(Uint256::ZERO.to_string(), "0");
        assert_eq!(
            Uint256::MAX.to_string(),
            "115792089237316195423570985008687907853269984665640564039457584007913129639935"
        );
        assert_eq!(
            Uint256::from_decimal_str(
                "115792089237316195423570985008687907853269984665640564039457584007913129639935"
            ),
            Some(Uint256::MAX)
        );
        assert_eq!(
            Uint256::from_decimal_str(
                "115792089237316195423570985008687907853269984665640564039457584007913129639936"
            ),
            None
        );
        assert_eq!(Uint256::from_decimal_str(""), None);
        assert_eq!(Uint256::from_decimal_str("12x"), None);
    }

    #[test]
    fn unsigned_arithmetic_never_wraps_silently() {
        assert_eq!(
            Uint256::MAX.checked_add(Uint256::ONE),
            None,
            "UInt256::MAX + 1 is named overflow"
        );
        assert_eq!(
            Uint256::ZERO.checked_sub(Uint256::ONE),
            None,
            "UInt256 underflow is named overflow"
        );
        assert_eq!(Uint256::MAX.checked_mul(Uint256::from_u64(2)), None);
        let big = Uint256::from_u128(u128::MAX)
            .checked_mul(Uint256::from_u128(u128::MAX))
            .unwrap_or(Uint256::ZERO);
        let big = big.checked_add(Uint256::ONE).unwrap_or(big);
        let _ = big;
        let big = Uint256::MAX
            .checked_div_rem(Uint256::from_u64(3))
            .unwrap()
            .0;
        assert_eq!(big.checked_mul(Uint256::from_u64(4)), None);
        assert_eq!(big.checked_mul(big), None);
        assert_eq!(
            Uint256::from_u64(1_000_000).checked_mul(Uint256::from_u64(1_000_000)),
            Some(Uint256::from_u64(1_000_000_000_000))
        );
        assert_eq!(
            Uint256::from_u64(7).checked_div_rem(Uint256::from_u64(2)),
            Some((Uint256::from_u64(3), Uint256::from_u64(1)))
        );
        assert_eq!(Uint256::from_u64(7).checked_div_rem(Uint256::ZERO), None);
    }

    #[test]
    fn unsigned_ordering_and_bytes() {
        assert!(Uint256::from_u64(2) > Uint256::from_u64(1));
        assert!(Uint256::ONE < Uint256::from_u128(u128::MAX));
        let bytes = Uint256::MAX.to_le_bytes();
        assert_eq!(Uint256::from_le_bytes(bytes), Uint256::MAX);
    }

    #[test]
    fn signed_round_trips_and_overflow_is_named() {
        assert_eq!(
            Int256::MIN.to_string(),
            "-57896044618658097711785492504343953926634992332820282019728792003956564819968"
        );
        assert_eq!(
            Int256::MAX.to_string(),
            "57896044618658097711785492504343953926634992332820282019728792003956564819967"
        );
        assert_eq!(Int256::from_i128(i128::MIN).to_i128(), Some(i128::MIN));
        assert_eq!(Int256::from_i128(-42).to_string(), "-42");
        assert_eq!(Int256::MIN.checked_neg(), None);
        assert_eq!(Int256::MAX.checked_add(Int256::ONE), None);
        assert_eq!(Int256::MIN.checked_sub(Int256::ONE), None);
        assert_eq!(
            Int256::from_i64(6).checked_mul(Int256::from_i64(7)),
            Some(Int256::from_i64(42))
        );
        assert_eq!(
            Int256::from_i64(-6).checked_mul(Int256::from_i64(7)),
            Some(Int256::from_i64(-42))
        );
        assert_eq!(
            Int256::from_i64(-7).checked_div(Int256::from_i64(2)),
            Some(Int256::from_i64(-3))
        );
        assert_eq!(
            Int256::from_i64(-7).checked_rem(Int256::from_i64(2)),
            Some(Int256::from_i64(-1))
        );
        assert_eq!(Int256::from_i64(1).checked_div(Int256::ZERO), None);
    }

    #[test]
    fn signed_ordering_is_numeric_not_bitwise() {
        assert!(Int256::from_i64(-1) < Int256::ZERO);
        assert!(Int256::from_i64(-2) < Int256::from_i64(-1));
        assert!(Int256::MIN < Int256::MAX);
        assert_eq!(Int256::from_decimal_str("-42"), Some(Int256::from_i64(-42)));
    }
}
