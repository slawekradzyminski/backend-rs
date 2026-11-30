//! Path variables and query parameters as Spring MVC binds them (`@PathVariable`,
//! `@RequestParam`): Tomcat's query decoding, Spring's conversions (`NumberUtils.parseNumber`,
//! `StringToBooleanConverter`, `StringToEnumConverterFactory`) and the 400 bodies of
//! `ArgumentMismatchMessages` for a value that does not convert.

use axum::http::Uri;

use crate::error::ApiError;
use crate::firewall::percent_decode;

/// The decoded query parameters of a request, in order (Tomcat's `getParameterValues`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Query {
    pairs: Vec<(String, String)>,
}

impl Query {
    /// The parameters of `uri` (the pipeline has already refused undecodable query strings).
    #[must_use]
    pub(crate) fn of(uri: &Uri) -> Self {
        let mut pairs = Vec::new();
        for pair in uri.query().unwrap_or("").split('&') {
            if pair.is_empty() {
                continue;
            }
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let name = percent_decode(name, true).unwrap_or_else(|| name.to_owned());
            let value = percent_decode(value, true).unwrap_or_else(|| value.to_owned());
            pairs.push((name, value));
        }
        Query { pairs }
    }

    /// Every value of `name`.
    #[must_use]
    pub(crate) fn values(&self, name: &str) -> Vec<&str> {
        self.pairs
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    /// A `String` parameter: one value as sent, several joined with commas (Spring's
    /// array-to-string conversion); `None` when absent.
    #[must_use]
    pub(crate) fn string(&self, name: &str) -> Option<String> {
        let values = self.values(name);
        if values.is_empty() {
            None
        } else {
            Some(values.join(","))
        }
    }

    /// The value a scalar non-string parameter converts (the first one), with Spring's
    /// `defaultValue` rule: absent or empty means the default.
    fn scalar(&self, name: &str) -> Option<&str> {
        let values = self.values(name);
        match values.as_slice() {
            [] | [""] => None,
            [first, ..] => Some(first),
        }
    }

    /// An `int` parameter with a default value.
    pub(crate) fn int(&self, name: &str, default: i32) -> Result<i32, ApiError> {
        match self.scalar(name) {
            None => Ok(default),
            Some(value) => parse_int(value).ok_or_else(|| whole_number(name, value)),
        }
    }

    /// An optional `Long` parameter (absent or empty is null).
    pub(crate) fn optional_long(&self, name: &str) -> Result<Option<i64>, ApiError> {
        match self.scalar(name) {
            None => Ok(None),
            Some(value) => parse_long(value)
                .map(Some)
                .ok_or_else(|| whole_number(name, value)),
        }
    }

    /// An optional `Integer` parameter (absent or empty is null).
    pub(crate) fn optional_int(&self, name: &str) -> Result<Option<i32>, ApiError> {
        match self.scalar(name) {
            None => Ok(None),
            Some(value) => parse_int(value)
                .map(Some)
                .ok_or_else(|| whole_number(name, value)),
        }
    }

    /// A `boolean` parameter with a default value.
    pub(crate) fn boolean(&self, name: &str, default: bool) -> Result<bool, ApiError> {
        match self.scalar(name) {
            None => Ok(default),
            Some(value) => match parse_boolean(value) {
                Ok(parsed) => Ok(parsed.unwrap_or(false)),
                Err(()) => Err(ApiError::Argument(format!(
                    "Invalid {name} '{}': must be true or false",
                    abbreviate(value)
                ))),
            },
        }
    }

    /// An optional enum parameter: `Enum.valueOf` of the trimmed value; empty is null.
    pub(crate) fn enumeration(
        &self,
        name: &str,
        constants: &[&'static str],
    ) -> Result<Option<&'static str>, ApiError> {
        let values = self.values(name);
        let Some(value) = values.first() else {
            return Ok(None);
        };
        if value.is_empty() {
            return Ok(None);
        }
        let trimmed = crate::validation::java_trim(value);
        constants
            .iter()
            .find(|constant| **constant == trimmed)
            .map(|constant| Some(*constant))
            .ok_or_else(|| unknown_constant(name, value, constants))
    }
}

/// Whether an argument error is a conversion failure of a path or query argument
/// (`whole_number`, `unknown_constant`, the boolean message), which Spring raises while it
/// resolves arguments, before the body binder runs.
#[must_use]
pub(crate) fn is_conversion_error(message: &str) -> bool {
    (message.starts_with("Invalid ")
        && (message.ends_with("': must be a whole number")
            || message.ends_with("': must be true or false")))
        || (message.starts_with("Unknown ") && message.contains("'. Allowed values: "))
}

/// `ArgumentMismatchMessages.abbreviate`: at most 100 characters (UTF-16 units) echoed.
pub(crate) fn abbreviate(value: &str) -> String {
    let units: Vec<u16> = value.encode_utf16().collect();
    if units.len() <= 100 {
        value.to_owned()
    } else {
        format!("{}...", String::from_utf16_lossy(&units[..100]))
    }
}

/// `Invalid <name> '<value>': must be a whole number`.
#[must_use]
pub(crate) fn whole_number(name: &str, value: &str) -> ApiError {
    ApiError::Argument(format!(
        "Invalid {name} '{}': must be a whole number",
        abbreviate(value)
    ))
}

/// `Unknown <name> '<value>'. Allowed values: A, B`.
#[must_use]
pub(crate) fn unknown_constant(name: &str, value: &str, constants: &[&str]) -> ApiError {
    ApiError::Argument(format!(
        "Unknown {name} '{}'. Allowed values: {}",
        abbreviate(value),
        constants.join(", ")
    ))
}

/// `StringUtils.trimAllWhitespace`: every `Character.isWhitespace` removed.
fn trim_all_whitespace(text: &str) -> String {
    text.chars()
        .filter(|c| !crate::validation::java_is_whitespace(*c))
        .collect()
}

/// `NumberUtils.parseNumber` for a whole-number type: all whitespace removed, `0x`/`#` (after
/// an optional `-`) is hexadecimal (`Long.decode`), otherwise `Long.valueOf`; then the range.
fn parse_whole(text: &str, min: i128, max: i128) -> Option<i128> {
    let trimmed = trim_all_whitespace(text);
    let (negative, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.as_str()),
    };
    let hex = body
        .strip_prefix("0x")
        .or_else(|| body.strip_prefix("0X"))
        .or_else(|| body.strip_prefix('#'));
    let value: i128 = if let Some(digits) = hex {
        // `decode` refuses a second sign after the prefix.
        if digits.is_empty()
            || digits.starts_with('-')
            || digits.starts_with('+')
            || digits.len() > 32
        {
            return None;
        }
        let magnitude = i128::from_str_radix(digits, 16).ok()?;
        if negative { -magnitude } else { magnitude }
    } else {
        let digits = if negative {
            body
        } else {
            body.strip_prefix('+').unwrap_or(body)
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.len() > 38 {
            return None;
        }
        let magnitude: i128 = digits.parse().ok()?;
        if negative { -magnitude } else { magnitude }
    };
    (min..=max).contains(&value).then_some(value)
}

/// An `Integer` / `int` parameter or path variable.
#[must_use]
pub(crate) fn parse_int(text: &str) -> Option<i32> {
    parse_whole(text, i128::from(i32::MIN), i128::from(i32::MAX))
        .and_then(|value| i32::try_from(value).ok())
}

/// A `Long` path variable.
#[must_use]
pub(crate) fn parse_long(text: &str) -> Option<i64> {
    parse_whole(text, i128::from(i64::MIN), i128::from(i64::MAX))
        .and_then(|value| i64::try_from(value).ok())
}

/// `StringToBooleanConverter`: `Ok(None)` for blank, `Err` for anything unknown.
fn parse_boolean(text: &str) -> Result<Option<bool>, ()> {
    let value = crate::validation::java_trim(text).to_lowercase();
    match value.as_str() {
        "" => Ok(None),
        "true" | "on" | "yes" | "1" => Ok(Some(true)),
        "false" | "off" | "no" | "0" => Ok(Some(false)),
        _ => Err(()),
    }
}

/// The decoded path segment `index` (0 is the empty segment before the first slash).
#[must_use]
pub(crate) fn segment(uri: &Uri, index: usize) -> String {
    let raw = uri.path().split('/').nth(index).unwrap_or("");
    percent_decode(raw, false).unwrap_or_else(|| raw.to_owned())
}

/// A `@PathVariable Long` at `index`: 400 `Invalid <name> '<value>': must be a whole number`.
pub(crate) fn long_segment(uri: &Uri, index: usize, name: &str) -> Result<i64, ApiError> {
    let value = segment(uri, index);
    parse_long(&value).ok_or_else(|| whole_number(name, &value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_convert_like_spring() {
        assert_eq!(parse_long("42"), Some(42));
        assert_eq!(parse_long("+42"), Some(42));
        assert_eq!(parse_long("-1"), Some(-1));
        assert_eq!(parse_long(" 4 2 "), Some(42));
        assert_eq!(parse_long("0x10"), Some(16));
        assert_eq!(parse_long("-0x10"), Some(-16));
        assert_eq!(parse_long("#ff"), Some(255));
        assert_eq!(parse_long("9223372036854775807"), Some(i64::MAX));
        assert_eq!(parse_long("9223372036854775808"), None);
        assert_eq!(parse_long("abc"), None);
        assert_eq!(parse_long("1.5"), None);
        assert_eq!(parse_long(""), None);
        assert_eq!(parse_long("+0x10"), None);
        assert_eq!(parse_int("2147483648"), None);
        assert_eq!(parse_int("-2147483648"), Some(i32::MIN));
    }

    #[test]
    fn queries_bind_like_spring() {
        let uri: Uri = "/x?page=&size=5&size=7&flag=YES&q=a+b&q=c%2Cd&status=%20LOW_STOCK"
            .parse()
            .unwrap();
        let query = Query::of(&uri);
        assert_eq!(query.int("page", 0).unwrap(), 0);
        assert_eq!(query.int("size", 20).unwrap(), 5);
        assert!(query.boolean("flag", false).unwrap());
        assert_eq!(query.string("q").as_deref(), Some("a b,c,d"));
        assert_eq!(
            query
                .enumeration("status", &["IN_STOCK", "LOW_STOCK"])
                .unwrap(),
            Some("LOW_STOCK")
        );
        let uri: Uri = "/x?page=abc".parse().unwrap();
        assert_eq!(
            Query::of(&uri).int("page", 0).unwrap_err(),
            ApiError::Argument("Invalid page 'abc': must be a whole number".into())
        );
        assert_eq!(
            abbreviate(&"a".repeat(101)),
            format!("{}...", "a".repeat(100))
        );
    }
}
