//! `java.math.BigDecimal` as the backend sees it: an unscaled integer and a scale, parsed from
//! JSON numbers and strings (`new BigDecimal(text)`), printed by Jackson with `toString()`
//! (`10.00`, `12.5`, `1E+1`), compared numerically (`compareTo`) or with the scale (`equals`,
//! which is what Hibernate's dirty check uses for a product price).
//!
//! Values reach PostgreSQL as text cast to `numeric` and come back as `numeric::text`, which for
//! the `numeric(10,2)` prices is exactly Java's `toString()` of the stored value.

use std::cmp::Ordering;
use std::fmt;

use serde::{Serialize, Serializer};

/// A `BigDecimal`: `(-1)^negative × digits × 10^-scale`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JavaDecimal {
    negative: bool,
    /// The unscaled magnitude without leading zeros (`"0"` for zero).
    digits: String,
    scale: i64,
}

impl JavaDecimal {
    /// `new BigDecimal(String)`: an optional sign, digits with at most one point (at least one
    /// digit), an optional exponent. `None` where Java throws `NumberFormatException`.
    #[must_use]
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let mut i = 0;
        let mut negative = false;
        if let Some(&sign) = bytes.first()
            && (sign == b'+' || sign == b'-')
        {
            negative = sign == b'-';
            i = 1;
        }
        let mut digits = String::new();
        let mut fraction_digits: i64 = 0;
        let mut seen_point = false;
        let mut seen_digit = false;
        while i < bytes.len() {
            match bytes[i] {
                b'0'..=b'9' => {
                    digits.push(char::from(bytes[i]));
                    seen_digit = true;
                    if seen_point {
                        fraction_digits += 1;
                    }
                }
                b'.' if !seen_point => seen_point = true,
                b'e' | b'E' => break,
                _ => return None,
            }
            i += 1;
        }
        if !seen_digit {
            return None;
        }
        let mut exponent: i64 = 0;
        if i < bytes.len() {
            // bytes[i] is the exponent marker.
            let rest = &text[i + 1..];
            let (sign, number) = match rest.as_bytes().first() {
                Some(b'+') => (1, &rest[1..]),
                Some(b'-') => (-1, &rest[1..]),
                _ => (1, rest),
            };
            if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // Java reads the exponent as an int.
            let value: i64 = number.trim_start_matches('0').parse().unwrap_or(0);
            if number.trim_start_matches('0').len() > 10 || value > i64::from(i32::MAX) + 1 {
                return None;
            }
            exponent = sign * value;
            if exponent > i64::from(i32::MAX) || exponent < i64::from(i32::MIN) {
                return None;
            }
        }
        let scale = fraction_digits - exponent;
        if scale > i64::from(i32::MAX) || scale < i64::from(i32::MIN) {
            return None;
        }
        let trimmed = digits.trim_start_matches('0');
        let digits = if trimmed.is_empty() {
            "0".to_owned()
        } else {
            trimmed.to_owned()
        };
        let negative = negative && digits != "0";
        Some(JavaDecimal {
            negative,
            digits,
            scale,
        })
    }

    /// `BigDecimal.valueOf(long)`.
    #[must_use]
    pub(crate) fn from_i64(value: i64) -> Self {
        JavaDecimal {
            negative: value < 0,
            digits: value.unsigned_abs().to_string(),
            scale: 0,
        }
    }

    #[must_use]
    pub(crate) fn is_zero(&self) -> bool {
        self.digits == "0"
    }

    /// `signum()`.
    #[must_use]
    pub(crate) fn signum(&self) -> i32 {
        if self.is_zero() {
            0
        } else if self.negative {
            -1
        } else {
            1
        }
    }

    /// `precision()`: the number of digits of the unscaled value.
    #[must_use]
    pub(crate) fn precision(&self) -> i64 {
        i64::try_from(self.digits.len()).unwrap_or(i64::MAX)
    }

    /// The exponent of the most significant digit.
    fn adjusted(&self) -> i64 {
        self.precision() - 1 - self.scale
    }

    /// `compareTo`: numeric order, ignoring the scale.
    #[must_use]
    pub(crate) fn compare(&self, other: &JavaDecimal) -> Ordering {
        let (a, b) = (self.signum(), other.signum());
        if a != b {
            return a.cmp(&b);
        }
        if a == 0 {
            return Ordering::Equal;
        }
        let magnitude = match self.adjusted().cmp(&other.adjusted()) {
            Ordering::Equal => {
                let left = self.digits.trim_end_matches('0');
                let right = other.digits.trim_end_matches('0');
                let width = left.len().max(right.len());
                format!("{left:0<width$}").cmp(&format!("{right:0<width$}"))
            }
            other => other,
        };
        if a < 0 {
            magnitude.reverse()
        } else {
            magnitude
        }
    }

    /// `@Digits(integer, fraction)` (Hibernate Validator, without stripping zeros).
    #[must_use]
    pub(crate) fn fits_digits(&self, integer: i64, fraction: i64) -> bool {
        let integer_part = self.precision() - self.scale;
        let fraction_part = self.scale.max(0);
        integer >= integer_part && fraction >= fraction_part
    }

    /// `toPlainString()`.
    #[must_use]
    pub(crate) fn to_plain_string(&self) -> String {
        let sign = if self.negative { "-" } else { "" };
        if self.scale <= 0 {
            if self.is_zero() {
                return "0".to_owned();
            }
            let zeros = usize::try_from(-self.scale).unwrap_or(0);
            return format!("{sign}{}{}", self.digits, "0".repeat(zeros));
        }
        let scale = usize::try_from(self.scale).unwrap_or(0);
        if self.digits.len() > scale {
            let point = self.digits.len() - scale;
            format!("{sign}{}.{}", &self.digits[..point], &self.digits[point..])
        } else {
            format!(
                "{sign}0.{}{}",
                "0".repeat(scale - self.digits.len()),
                self.digits
            )
        }
    }

    /// `doubleValue()` (correctly rounded, like Java's).
    #[must_use]
    pub(crate) fn to_f64(&self) -> f64 {
        self.to_string().parse().unwrap_or(f64::NAN)
    }

    /// `setScale(scale, RoundingMode.HALF_UP)` of a non-negative quotient `numerator /
    /// denominator` (integers): the average ratings.
    #[must_use]
    pub(crate) fn divide_half_up(numerator: i64, denominator: i64, scale: u32) -> Self {
        let factor = 10_i128.pow(scale);
        let scaled = i128::from(numerator) * factor;
        let denominator = i128::from(denominator);
        let mut quotient = scaled / denominator;
        let remainder = scaled % denominator;
        if remainder.abs() * 2 >= denominator.abs() {
            quotient += if (scaled < 0) ^ (denominator < 0) {
                -1
            } else {
                1
            };
        }
        JavaDecimal {
            negative: quotient < 0,
            digits: quotient.unsigned_abs().to_string(),
            scale: i64::from(scale),
        }
    }
}

/// `toString()`: plain notation unless the scale is negative or the value is below 1e-6, then
/// scientific (`1E+1`, `1.5E-7`).
impl fmt::Display for JavaDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.negative { "-" } else { "" };
        if self.scale == 0 {
            return write!(f, "{sign}{}", self.digits);
        }
        let adjusted = self.adjusted();
        if self.scale > 0 && adjusted >= -6 {
            return write!(f, "{}", self.to_plain_string());
        }
        write!(f, "{sign}{}", &self.digits[..1])?;
        if self.digits.len() > 1 {
            write!(f, ".{}", &self.digits[1..])?;
        }
        if adjusted != 0 {
            write!(f, "E{}{adjusted}", if adjusted > 0 { "+" } else { "" })?;
        }
        Ok(())
    }
}

/// Jackson writes a `BigDecimal` as a JSON number with `toString()`.
impl Serialize for JavaDecimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let number: serde_json::Number =
            serde_json::from_str(&self.to_string()).map_err(serde::ser::Error::custom)?;
        number.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> JavaDecimal {
        JavaDecimal::parse(text).unwrap()
    }

    #[test]
    fn to_string_matches_java() {
        for (input, java) in [
            ("1e1", "1E+1"),
            ("10.0", "10.0"),
            ("10.00", "10.00"),
            ("12.5", "12.5"),
            ("-0", "0"),
            ("-0.0", "0.0"),
            ("0.001", "0.001"),
            ("0.0000001", "1E-7"),
            ("1.5e-7", "1.5E-7"),
            ("123456789", "123456789"),
            ("1e400", "1E+400"),
            ("1E+0", "1"),
            ("+7.10", "7.10"),
            ("1.2e1", "12"),
            ("1.23e1", "12.3"),
            ("100e-2", "1.00"),
            ("0e3", "0E+3"),
        ] {
            assert_eq!(d(input).to_string(), java, "{input}");
        }
        for bad in [
            "", "-", ".", "1..2", "1e", "1e+", "abc", " 1", "1.2.3", "0x10", "NaN",
        ] {
            assert!(JavaDecimal::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn plain_strings_and_digits() {
        assert_eq!(d("1E+1").to_plain_string(), "10");
        assert_eq!(d("0.5").to_plain_string(), "0.5");
        assert_eq!(d("5E-3").to_plain_string(), "0.005");
        assert!(d("99999999.99").fits_digits(8, 2));
        assert!(!d("123456789").fits_digits(8, 2));
        assert!(!d("12.500").fits_digits(8, 2));
        assert!(d("1E+1").fits_digits(8, 2));
        assert!(!d("1e400").fits_digits(8, 2));
    }

    #[test]
    fn comparison_ignores_the_scale_but_equality_does_not() {
        assert_eq!(d("10.0").compare(&d("10.00")), Ordering::Equal);
        assert_ne!(d("10.0"), d("10.00"));
        assert_eq!(d("0.001").compare(&d("0.01")), Ordering::Less);
        assert_eq!(d("-1").compare(&d("0")), Ordering::Less);
        assert_eq!(d("-2").compare(&d("-1")), Ordering::Less);
        assert_eq!(d("1E+1").compare(&d("9.99")), Ordering::Greater);
        assert_eq!(JavaDecimal::divide_half_up(13, 3, 1).to_string(), "4.3");
        assert_eq!(JavaDecimal::divide_half_up(9, 2, 1).to_string(), "4.5");
        assert_eq!(JavaDecimal::divide_half_up(4, 1, 1).to_string(), "4.0");
        assert_eq!(JavaDecimal::divide_half_up(17, 6, 1).to_string(), "2.8");
    }
}
