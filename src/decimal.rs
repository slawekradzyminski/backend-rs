//! An arbitrary-precision decimal kept as an unscaled integer and a scale: parsed from JSON
//! numbers and strings, printed with its scale (`10.00`, `12.5`, `1E+1`), compared numerically
//! or with the scale (the product write uses the latter to decide whether a price changed).
//!
//! Values reach PostgreSQL as text cast to `numeric` and come back as `numeric::text`, which for
//! the `numeric(10,2)` prices is exactly the printed form of the stored value.

use std::cmp::Ordering;
use std::fmt;

use serde::{Serialize, Serializer};

/// A `BigDecimal`: `(-1)^negative × digits × 10^-scale`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScaledDecimal {
    negative: bool,
    /// The unscaled magnitude without leading zeros (`"0"` for zero).
    digits: String,
    scale: i64,
}

impl ScaledDecimal {
    /// An optional sign, digits with at most one point (at least one digit), an optional
    /// exponent. `None` for anything else.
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
            // The exponent must fit an i32.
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
        Some(ScaledDecimal {
            negative,
            digits,
            scale,
        })
    }

    /// `BigDecimal.valueOf(long)`.
    #[must_use]
    pub(crate) fn from_i64(value: i64) -> Self {
        ScaledDecimal {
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
    pub(crate) fn compare(&self, other: &ScaledDecimal) -> Ordering {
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

    /// The `@Digits(integer, fraction)` constraint (trailing zeros count).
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

    /// The nearest `f64` (correctly rounded).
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
        ScaledDecimal {
            negative: quotient < 0,
            digits: quotient.unsigned_abs().to_string(),
            scale: i64::from(scale),
        }
    }
}

/// `toString()`: plain notation unless the scale is negative or the value is below 1e-6, then
/// scientific (`1E+1`, `1.5E-7`).
impl fmt::Display for ScaledDecimal {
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

/// Written as a JSON number in its printed form.
impl Serialize for ScaledDecimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let number: serde_json::Number =
            serde_json::from_str(&self.to_string()).map_err(serde::ser::Error::custom)?;
        number.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> ScaledDecimal {
        ScaledDecimal::parse(text).unwrap()
    }

    #[test]
    fn to_string_keeps_scale_and_uses_scientific_form() {
        for (input, expected) in [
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
            assert_eq!(d(input).to_string(), expected, "{input}");
        }
        for bad in [
            "", "-", ".", "1..2", "1e", "1e+", "abc", " 1", "1.2.3", "0x10", "NaN",
        ] {
            assert!(ScaledDecimal::parse(bad).is_none(), "{bad}");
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
        assert_eq!(ScaledDecimal::divide_half_up(13, 3, 1).to_string(), "4.3");
        assert_eq!(ScaledDecimal::divide_half_up(9, 2, 1).to_string(), "4.5");
        assert_eq!(ScaledDecimal::divide_half_up(4, 1, 1).to_string(), "4.0");
        assert_eq!(ScaledDecimal::divide_half_up(17, 6, 1).to_string(), "2.8");
    }
    #[test]
    fn integers_and_signs() {
        assert_eq!(ScaledDecimal::from_i64(-42).to_string(), "-42");
        assert_eq!(ScaledDecimal::from_i64(0).signum(), 0);
        assert_eq!(
            ScaledDecimal::from_i64(i64::MIN).to_string(),
            "-9223372036854775808"
        );
        assert_eq!(d("-0.5").signum(), -1);
        assert_eq!(d("0.000").signum(), 0);
        assert!(d("-0.000").is_zero());
        assert_eq!(d("7").signum(), 1);
    }

    #[test]
    fn precision_counts_unscaled_digits_without_leading_zeros() {
        assert_eq!(d("0").precision(), 1);
        assert_eq!(d("00012.30").precision(), 4);
        assert_eq!(d("0.001").precision(), 1);
        assert_eq!(d("1E+5").precision(), 1);
    }

    #[test]
    fn exponents_must_fit_an_i32() {
        assert!(ScaledDecimal::parse("1e2147483647").is_some());
        assert!(ScaledDecimal::parse("1e-2147483647").is_some());
        assert!(ScaledDecimal::parse("1e2147483648").is_none());
        assert!(ScaledDecimal::parse("1e99999999999").is_none());
        assert!(ScaledDecimal::parse("1e0000000000003").is_some());
        assert!(ScaledDecimal::parse("1e+-3").is_none());
        assert!(ScaledDecimal::parse("1e3.5").is_none());
        assert!(ScaledDecimal::parse("١").is_none());
    }

    #[test]
    fn leading_and_trailing_points_parse() {
        assert_eq!(d(".5").to_string(), "0.5");
        assert_eq!(d("5.").to_string(), "5");
        assert_eq!(d("-.25").to_string(), "-0.25");
        assert_eq!(d("0007").to_string(), "7");
    }

    #[test]
    fn comparison_covers_signs_scales_and_magnitudes() {
        assert_eq!(d("0").compare(&d("0.00")), Ordering::Equal);
        assert_eq!(d("-0.0").compare(&d("0")), Ordering::Equal);
        assert_eq!(d("-10").compare(&d("-9.99")), Ordering::Less);
        assert_eq!(d("-1.50").compare(&d("-1.5")), Ordering::Equal);
        assert_eq!(d("0.1").compare(&d("-100")), Ordering::Greater);
        assert_eq!(d("12.34").compare(&d("12.3")), Ordering::Greater);
        assert_eq!(d("1E+3").compare(&d("999.999")), Ordering::Greater);
        assert_eq!(d("100").compare(&d("1E+2")), Ordering::Equal);
    }

    #[test]
    fn digit_limits_count_integer_and_fraction_parts() {
        assert!(d("0.01").fits_digits(1, 2));
        assert!(!d("0.001").fits_digits(8, 2));
        assert!(d("-99999999.99").fits_digits(8, 2));
        assert!(!d("100000000").fits_digits(8, 2));
        assert!(!d("0").fits_digits(0, 2));
        assert!(d("1E+7").fits_digits(8, 0));
        assert!(!d("1E+8").fits_digits(8, 0));
    }

    #[test]
    fn plain_strings_of_negative_and_tiny_values() {
        assert_eq!(d("-0.05").to_plain_string(), "-0.05");
        assert_eq!(d("-1E+2").to_plain_string(), "-100");
        assert_eq!(d("0E+3").to_plain_string(), "0");
        assert_eq!(d("1.5E-7").to_plain_string(), "0.00000015");
        assert_eq!(d("123.450").to_plain_string(), "123.450");
    }

    #[test]
    fn scientific_notation_for_long_mantissas() {
        assert_eq!(d("1.234E+5").to_string(), "1.234E+5");
        assert_eq!(d("12.34E+5").to_string(), "1.234E+6");
        assert_eq!(d("1234E+5").to_string(), "1.234E+8");
        assert_eq!(d("-1234E+5").to_string(), "-1.234E+8");
        assert_eq!(d("0.000001").to_string(), "0.000001");
        assert_eq!(d("0.00000123").to_string(), "0.00000123");
        assert_eq!(d("0.000000123").to_string(), "1.23E-7");
    }

    #[test]
    fn doubles_and_json() {
        assert!((d("12.5").to_f64() - 12.5).abs() < f64::EPSILON);
        assert!((d("1E+1").to_f64() - 10.0).abs() < f64::EPSILON);
        assert_eq!(serde_json::to_string(&d("10.00")).unwrap(), "10.00");
        assert_eq!(serde_json::to_string(&d("-0.5")).unwrap(), "-0.5");
    }

    #[test]
    fn scientific_values_serialise_as_the_same_json_number() {
        // serde_json writes the exponent in lower case; JSON exponents are case-insensitive,
        // so clients read the same number as to_string()'s 1E+1.
        let json = serde_json::to_string(&d("1e1")).unwrap();
        assert_eq!(json, "1e+1");
        assert_eq!(d(&json), d("1E+1"));
    }

    #[test]
    fn averages_round_half_up() {
        assert_eq!(ScaledDecimal::divide_half_up(0, 5, 1).to_string(), "0.0");
        assert_eq!(ScaledDecimal::divide_half_up(5, 2, 0).to_string(), "3");
        assert_eq!(ScaledDecimal::divide_half_up(1, 3, 2).to_string(), "0.33");
        assert_eq!(ScaledDecimal::divide_half_up(2, 3, 2).to_string(), "0.67");
        assert_eq!(ScaledDecimal::divide_half_up(-5, 2, 0).to_string(), "-3");
        assert_eq!(ScaledDecimal::divide_half_up(5, 1, 1).to_string(), "5.0");
    }
}
