//! Money arithmetic with `BigDecimal`'s rules. `rust_decimal` already keeps scales the way
//! `BigDecimal` does for addition (the larger scale) and multiplication (the sum of scales);
//! this adds `setScale` and `divide` with `RoundingMode.HALF_UP`.

use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Serialize, Serializer};

use crate::decimal::JavaDecimal;

/// `value.setScale(scale, RoundingMode.HALF_UP)`: rounded, then padded to exactly `scale`.
#[must_use]
pub(crate) fn set_scale(value: Decimal, scale: u32) -> Decimal {
    let mut rounded = value.round_dp_with_strategy(scale, RoundingStrategy::MidpointAwayFromZero);
    rounded.rescale(scale);
    rounded
}

/// `numerator.divide(denominator, scale, RoundingMode.HALF_UP)`. The quotient carries 28
/// significant digits before rounding, which is exact for every amount this backend divides.
#[must_use]
pub(crate) fn divide(numerator: Decimal, denominator: Decimal, scale: u32) -> Decimal {
    set_scale(
        numerator.checked_div(denominator).unwrap_or(Decimal::ZERO),
        scale,
    )
}

/// `BigDecimal.ZERO.setScale(2)`.
#[must_use]
pub(crate) fn zero_cents() -> Decimal {
    Decimal::new(0, 2)
}

/// A request value bound by Jackson, as a `Decimal` (validation has bounded its digits).
#[must_use]
pub(crate) fn from_java(value: &JavaDecimal) -> Decimal {
    value
        .to_plain_string()
        .parse::<Decimal>()
        .unwrap_or(Decimal::ZERO)
}

/// Serialises a `Decimal` as a JSON number with its scale (`20.00`), as Jackson writes a
/// `BigDecimal` (`rust_decimal` writes strings by default).
pub(crate) fn number<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
    let number: serde_json::Number = value
        .to_string()
        .parse()
        .map_err(serde::ser::Error::custom)?;
    number.serialize(serializer)
}

/// [`number`] for an optional field (`null` when absent).
#[expect(
    clippy::ref_option,
    reason = "serde's serialize_with passes &Option<T>"
)]
pub(crate) fn optional_number<S: Serializer>(
    value: &Option<Decimal>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => number(value, serializer),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn scales_round_half_up_and_pad() {
        assert_eq!(set_scale(d("10"), 2).to_string(), "10.00");
        assert_eq!(set_scale(d("0.125"), 2).to_string(), "0.13");
        assert_eq!(set_scale(d("-0.125"), 2).to_string(), "-0.13");
        assert_eq!(set_scale(d("1.004"), 2).to_string(), "1.00");
        assert_eq!(divide(d("100"), d("3"), 2).to_string(), "33.33");
        assert_eq!(divide(d("2"), d("3"), 6).to_string(), "0.666667");
        assert_eq!(zero_cents().to_string(), "0.00");
        assert_eq!((d("10.00") * Decimal::from(3)).to_string(), "30.00");
        assert_eq!((Decimal::ZERO + d("1.5")).to_string(), "1.5");
    }
    #[test]
    fn set_scale_rounds_half_away_from_zero_at_every_scale() {
        assert_eq!(set_scale(d("1.005"), 2).to_string(), "1.01");
        assert_eq!(set_scale(d("-1.005"), 2).to_string(), "-1.01");
        assert_eq!(set_scale(d("2.5"), 0).to_string(), "3");
        assert_eq!(set_scale(d("-2.5"), 0).to_string(), "-3");
        assert_eq!(set_scale(d("2.4999"), 0).to_string(), "2");
        assert_eq!(set_scale(d("0"), 3).to_string(), "0.000");
        assert_eq!(set_scale(d("12.30"), 1).to_string(), "12.3");
    }

    #[test]
    fn division_by_zero_gives_zero_at_the_scale() {
        assert_eq!(divide(d("10"), Decimal::ZERO, 2).to_string(), "0.00");
        assert_eq!(divide(d("-1"), d("8"), 2).to_string(), "-0.13");
        assert_eq!(divide(d("1"), d("3"), 0).to_string(), "0");
    }

    #[test]
    fn request_decimals_convert_through_their_plain_string() {
        let java = |text: &str| from_java(&JavaDecimal::parse(text).unwrap());
        assert_eq!(java("12.50").to_string(), "12.50");
        assert_eq!(java("1E+2").to_string(), "100");
        assert_eq!(java("-0.01").to_string(), "-0.01");
        // Out of rust_decimal's range: zero (validation bounds the digits first).
        assert_eq!(java("1e400"), Decimal::ZERO);
    }

    #[test]
    fn numbers_serialise_with_their_scale() {
        #[derive(Serialize)]
        struct Row {
            #[serde(serialize_with = "number")]
            price: Decimal,
            #[serde(serialize_with = "optional_number")]
            discount: Option<Decimal>,
        }
        let json = |row: &Row| serde_json::to_string(row).unwrap();
        assert_eq!(
            json(&Row {
                price: d("20.00"),
                discount: Some(d("-0.50")),
            }),
            r#"{"price":20.00,"discount":-0.50}"#
        );
        assert_eq!(
            json(&Row {
                price: d("0"),
                discount: None,
            }),
            r#"{"price":0,"discount":null}"#
        );
    }
}
