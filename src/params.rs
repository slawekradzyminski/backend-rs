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

    fn query(text: &str) -> Query {
        Query::of(&format!("/x?{text}").parse::<Uri>().unwrap())
    }

    #[test]
    fn hexadecimal_and_signs_follow_long_decode() {
        assert_eq!(parse_long("0X1f"), Some(31));
        assert_eq!(parse_long("-#10"), Some(-16));
        assert_eq!(parse_long("0x"), None);
        assert_eq!(parse_long("#"), None);
        assert_eq!(parse_long("0x-1"), None);
        assert_eq!(parse_long("0x+1"), None);
        assert_eq!(parse_long("0xg"), None);
        assert_eq!(parse_long("-"), None);
        assert_eq!(parse_long("+"), None);
        assert_eq!(parse_long("--1"), None);
        assert_eq!(parse_long("+-1"), None);
        assert_eq!(parse_long("-9223372036854775808"), Some(i64::MIN));
        assert_eq!(parse_long("-9223372036854775809"), None);
        assert_eq!(parse_long("0x7fffffffffffffff"), Some(i64::MAX));
        assert_eq!(parse_long("0x8000000000000000"), None);
        assert_eq!(parse_long(&"9".repeat(39)), None);
        assert_eq!(parse_long(&format!("0x{}", "f".repeat(33))), None);
        assert_eq!(parse_int("2147483647"), Some(i32::MAX));
        assert_eq!(parse_int("-2147483649"), None);
        assert_eq!(parse_int("0x7fffffff"), Some(i32::MAX));
        assert_eq!(parse_int("007"), Some(7));
    }

    #[test]
    fn whitespace_is_removed_but_unicode_digits_are_not_numbers() {
        assert_eq!(parse_int("\t1\n2\r"), Some(12));
        assert_eq!(parse_int("1\u{2003}2"), Some(12));
        // A no-break space is not Java whitespace, so it stays and breaks the number.
        assert_eq!(parse_int("1\u{00A0}"), None);
        assert_eq!(parse_int("\u{0661}"), None);
        assert_eq!(parse_int("１"), None);
    }

    #[test]
    fn absent_or_empty_scalars_take_the_default() {
        let q = query("a=&b=3&b=x&flag=");
        assert_eq!(q.int("missing", 9).unwrap(), 9);
        assert_eq!(q.int("a", 9).unwrap(), 9);
        // Only the first value converts.
        assert_eq!(q.int("b", 9).unwrap(), 3);
        assert_eq!(q.optional_int("a").unwrap(), None);
        assert_eq!(q.optional_long("missing").unwrap(), None);
        assert!(q.boolean("flag", true).unwrap());
        assert!(!q.boolean("missing", false).unwrap());
    }

    #[test]
    fn optional_numbers_report_whole_number_errors() {
        let q = query("id=1.5&n=99999999999&l=99999999999");
        assert_eq!(
            q.optional_long("id").unwrap_err(),
            ApiError::Argument("Invalid id '1.5': must be a whole number".into())
        );
        assert_eq!(
            q.optional_int("n").unwrap_err(),
            ApiError::Argument("Invalid n '99999999999': must be a whole number".into())
        );
        assert_eq!(q.optional_long("l").unwrap(), Some(99_999_999_999));
    }

    #[test]
    fn booleans_take_springs_spellings() {
        for yes in ["true", "TRUE", "on", "Yes", "1", " true "] {
            assert!(
                query(&format!("f={}", yes.replace(' ', "+")))
                    .boolean("f", false)
                    .unwrap(),
                "{yes}"
            );
        }
        for no in ["false", "OFF", "no", "0"] {
            assert!(
                !query(&format!("f={no}")).boolean("f", true).unwrap(),
                "{no}"
            );
        }
        // A blank value converts to null, which a primitive binds as false.
        assert!(!query("f=+").boolean("f", true).unwrap());
        assert_eq!(
            query("f=maybe").boolean("f", false).unwrap_err(),
            ApiError::Argument("Invalid f 'maybe': must be true or false".into())
        );
        assert!(query("f=2").boolean("f", false).is_err());
    }

    #[test]
    fn enumerations_trim_and_list_the_allowed_values() {
        let constants = ["LOW", "HIGH"];
        assert_eq!(query("s=").enumeration("s", &constants).unwrap(), None);
        assert_eq!(query("t=LOW").enumeration("s", &constants).unwrap(), None);
        assert_eq!(
            query("s=HIGH+").enumeration("s", &constants).unwrap(),
            Some("HIGH")
        );
        assert_eq!(
            query("s=low").enumeration("s", &constants).unwrap_err(),
            ApiError::Argument("Unknown s 'low'. Allowed values: LOW, HIGH".into())
        );
        // Only the first value counts.
        assert_eq!(
            query("s=HIGH&s=nope").enumeration("s", &constants).unwrap(),
            Some("HIGH")
        );
    }

    #[test]
    fn query_pairs_decode_names_values_and_keep_order() {
        let q = query("a%20b=c%26d&&flag&x=1=2&a+b=%E2%82%AC");
        assert_eq!(q.values("a b"), vec!["c&d", "€"]);
        assert_eq!(q.values("flag"), vec![""]);
        assert_eq!(q.string("x").as_deref(), Some("1=2"));
        assert_eq!(q.string("nothing"), None);
        assert!(
            Query::of(&"/x".parse::<Uri>().unwrap())
                .values("a")
                .is_empty()
        );
        // An undecodable value is kept as sent.
        assert_eq!(query("bad=%zz").string("bad").as_deref(), Some("%zz"));
    }

    #[test]
    fn conversion_errors_are_recognised_by_their_message() {
        let message = |error: ApiError| match error {
            ApiError::Argument(text) => text,
            other => panic!("{other:?}"),
        };
        assert!(is_conversion_error(&message(whole_number("id", "x"))));
        assert!(is_conversion_error(&message(unknown_constant(
            "s",
            "x",
            &["A"]
        ))));
        assert!(is_conversion_error(
            "Invalid flag 'x': must be true or false"
        ));
        assert!(!is_conversion_error("Invalid email"));
        assert!(!is_conversion_error("Unknown user"));
        assert!(!is_conversion_error("Product not found"));
    }

    #[test]
    fn abbreviation_counts_utf16_units() {
        assert_eq!(abbreviate(&"a".repeat(100)), "a".repeat(100));
        assert_eq!(abbreviate(""), "");
        // 50 emoji are 100 UTF-16 units: kept whole.
        let emoji = "\u{1F600}".repeat(50);
        assert_eq!(abbreviate(&emoji), emoji);
        let long = format!("{}{}", "a".repeat(99), "\u{1F600}");
        // The cut falls inside the surrogate pair, which becomes a replacement character.
        assert_eq!(abbreviate(&long), format!("{}\u{FFFD}...", "a".repeat(99)));
    }

    #[test]
    fn path_segments_decode_and_long_segments_convert() {
        let uri: Uri = "/api/v1/products/4%32/caf%C3%A9".parse().unwrap();
        assert_eq!(segment(&uri, 0), "");
        assert_eq!(segment(&uri, 3), "products");
        assert_eq!(segment(&uri, 4), "42");
        assert_eq!(segment(&uri, 5), "café");
        assert_eq!(segment(&uri, 9), "");
        assert_eq!(long_segment(&uri, 4, "id").unwrap(), 42);
        assert_eq!(
            long_segment(&uri, 5, "id").unwrap_err(),
            ApiError::Argument("Invalid id 'café': must be a whole number".into())
        );
        let plus: Uri = "/a+b".parse().unwrap();
        assert_eq!(segment(&plus, 1), "a+b");
    }
}
