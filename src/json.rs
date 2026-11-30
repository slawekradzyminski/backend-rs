//! JSON exactly as the Java backend writes it, plus identifier and date formats of the JDK.
//!
//! Spring Boot 4.1 uses Jackson 3. Its output was captured from the v3.25.2 reference image
//! (see the tests below and `PORTING.md` section 10):
//!
//! * `indent-output: false` (aitesters, actuator): compact, no spaces.
//! * `indent-output: true` (local, docker, server): Jackson's `DefaultPrettyPrinter`, unchanged
//!   from Jackson 2: objects break lines with a two-space indent per *object* level and
//!   `"key" : value`; arrays stay on the line (`[ 1, 2 ]`, `[ {` ... `} ]`); empty containers
//!   print as `{ }` and `[ ]`; `\n` line breaks, no trailing newline.
//! * Escaping: `"` `\\` and control characters only; `\b \t \n \f \r` short, other controls as
//!   `\u00XX` with upper-case hex. `/`, DEL, U+2028 and all non-ASCII stay raw UTF-8.
//! * Doubles as `Double.toString` (`1.0`, `1.0E7`, `1.0E-4`).

use std::io;

use chrono::{DateTime, NaiveDateTime, SecondsFormat, Timelike, Utc};
use md5::{Digest, Md5};
use serde::Serialize;
use serde_json::ser::{CharEscape, Formatter};
use uuid::Uuid;

/// The writer of one response: compact or Jackson's pretty printer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JacksonFormatter {
    pretty: bool,
    /// Object nesting (arrays do not indent).
    depth: usize,
    has_value: bool,
}

impl JacksonFormatter {
    #[must_use]
    pub(crate) fn new(pretty: bool) -> Self {
        JacksonFormatter {
            pretty,
            depth: 0,
            has_value: false,
        }
    }

    fn indent<W: ?Sized + io::Write>(&self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b"\n")?;
        for _ in 0..self.depth {
            writer.write_all(b"  ")?;
        }
        Ok(())
    }
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

impl Formatter for JacksonFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(java_double(value).as_bytes())
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        writer.write_all(java_float(value).as_bytes())
    }

    fn write_char_escape<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        char_escape: CharEscape,
    ) -> io::Result<()> {
        let short: &[u8] = match char_escape {
            CharEscape::Quote => b"\\\"",
            CharEscape::ReverseSolidus => b"\\\\",
            CharEscape::Solidus => b"/",
            CharEscape::Backspace => b"\\b",
            CharEscape::FormFeed => b"\\f",
            CharEscape::LineFeed => b"\\n",
            CharEscape::CarriageReturn => b"\\r",
            CharEscape::Tab => b"\\t",
            CharEscape::AsciiControl(byte) => {
                let bytes = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[usize::from(byte >> 4)],
                    HEX[usize::from(byte & 0xF)],
                ];
                return writer.write_all(&bytes);
            }
        };
        writer.write_all(short)
    }

    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.has_value = false;
        writer.write_all(b"[")
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        if self.pretty {
            writer.write_all(b" ]")
        } else {
            writer.write_all(b"]")
        }
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        match (self.pretty, first) {
            (true, true) => writer.write_all(b" "),
            (true, false) => writer.write_all(b", "),
            (false, true) => Ok(()),
            (false, false) => writer.write_all(b","),
        }
    }

    fn end_array_value<W: ?Sized + io::Write>(&mut self, _writer: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth += 1;
        self.has_value = false;
        writer.write_all(b"{")
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth -= 1;
        if !self.pretty {
            return writer.write_all(b"}");
        }
        if self.has_value {
            self.indent(writer)?;
            writer.write_all(b"}")
        } else {
            writer.write_all(b" }")
        }
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if !first {
            writer.write_all(b",")?;
        }
        if self.pretty {
            self.indent(writer)?;
        }
        Ok(())
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        if self.pretty {
            writer.write_all(b" : ")
        } else {
            writer.write_all(b":")
        }
    }

    fn end_object_value<W: ?Sized + io::Write>(&mut self, _writer: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }
}

/// Serialises `value` as Jackson would with `indent-output` set to `pretty`.
///
/// Serialise DTOs directly rather than through `serde_json::Value`: a `Value` built from an
/// `f64` stores Rust's float text and bypasses [`java_double`].
#[must_use]
pub(crate) fn to_bytes<T: Serialize + ?Sized>(value: &T, pretty: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    let mut serializer =
        serde_json::Serializer::with_formatter(&mut out, JacksonFormatter::new(pretty));
    // Serialising to memory fails only for maps with non-string keys, which no DTO has.
    value
        .serialize(&mut serializer)
        .expect("JSON serialisation of a response");
    out
}

/// [`to_bytes`] as a string.
#[must_use]
pub(crate) fn to_string<T: Serialize + ?Sized>(value: &T, pretty: bool) -> String {
    String::from_utf8(to_bytes(value, pretty)).expect("serde_json writes UTF-8")
}

/// `Double.toString`: the shortest digits that round-trip (as since JDK 19), plain notation
/// for 1e-3 <= |x| < 1e7 with at least one fraction digit, otherwise `d.dddE±n`.
#[must_use]
pub(crate) fn java_double(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .into();
    }
    // `{:e}` prints the shortest round-trip digits in scientific form, e.g. `1.2345e-5`.
    java_scientific(
        &format!("{value:e}"),
        value.abs() >= 1e-3 && value.abs() < 1e7,
    )
}

/// `Float.toString`, with the same rules as [`java_double`] for `f32`.
#[must_use]
pub(crate) fn java_float(value: f32) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .into();
    }
    java_scientific(
        &format!("{value:e}"),
        value.abs() >= 1e-3 && value.abs() < 1e7,
    )
}

fn java_scientific(scientific: &str, plain: bool) -> String {
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let (sign, mantissa) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |m| ("-", m));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if !plain {
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() { "0" } else { rest };
        return format!("{sign}{first}.{rest}E{exponent}");
    }
    let point = exponent + 1; // digits before the decimal point
    let text = if point <= 0 {
        let zeros = "0".repeat(usize::try_from(-point).unwrap_or(0));
        format!("0.{zeros}{digits}")
    } else {
        let point = usize::try_from(point).unwrap_or(0);
        if digits.len() <= point {
            format!("{digits}{}.0", "0".repeat(point - digits.len()))
        } else {
            format!("{}.{}", &digits[..point], &digits[point..])
        }
    };
    format!("{sign}{text}")
}

/// `LocalDateTime` as Jackson writes it (`ISO_LOCAL_DATE_TIME`): seconds always, fraction
/// digits only as needed (`2026-11-10T12:00:00`, `2026-11-10T12:00:00.12345`).
#[must_use]
pub(crate) fn format_local_date_time(value: NaiveDateTime) -> String {
    let base = value.format("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = value.nanosecond() % 1_000_000_000;
    if nanos == 0 {
        return base;
    }
    let fraction = format!("{nanos:09}");
    format!("{base}.{}", fraction.trim_end_matches('0'))
}

/// `Instant` as Jackson writes it (`ISO_INSTANT`): the fraction in groups of three digits, none
/// for a whole second (`2026-11-29T18:29:32.637877Z`, `2026-11-29T18:29:32Z`).
#[must_use]
pub(crate) fn format_instant(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// `java.util.Date` as Jackson writes it (Spring Boot's `/error` timestamp): always
/// milliseconds (`2026-11-29T22:23:27.000Z`).
#[must_use]
pub(crate) fn format_date(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `UUID.nameUUIDFromBytes`: the MD5 of the bytes as a version 3 UUID (no namespace).
#[must_use]
pub(crate) fn name_uuid_from_bytes(bytes: &[u8]) -> Uuid {
    let mut hash: [u8; 16] = Md5::digest(bytes).into();
    hash[6] = (hash[6] & 0x0f) | 0x30;
    hash[8] = (hash[8] & 0x3f) | 0x80;
    Uuid::from_bytes(hash)
}

/// Java's `String.hashCode()` over UTF-16 code units.
#[must_use]
pub(crate) fn java_hash_code(text: &str) -> i32 {
    text.encode_utf16().fold(0i32, |hash, unit| {
        hash.wrapping_mul(31).wrapping_add(i32::from(unit))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;
    use serde_json::json;

    // Byte-exact samples captured from the v3.25.2 image (profile local) on 2026-11-29.
    const SIGNIN: &str = "{\n  \"token\" : \"t\",\n  \"refreshToken\" : \"r\",\n  \"username\" : \"admin\",\n  \"email\" : \"awesome@testing.com\",\n  \"firstName\" : \"Slawomir\",\n  \"lastName\" : \"Radzyminski\",\n  \"roles\" : [ \"ROLE_ADMIN\" ],\n  \"mfaRequired\" : false,\n  \"challengeToken\" : null,\n  \"challengeExpiresAt\" : null\n}";
    const ORDERS: &str = "{\n  \"content\" : [ {\n    \"id\" : 1,\n    \"username\" : \"client\",\n    \"items\" : [ {\n      \"id\" : 1,\n      \"productId\" : 1,\n      \"quantity\" : 1,\n      \"productName\" : \"iPhone 13 Pro\",\n      \"unitPrice\" : 999.99,\n      \"totalPrice\" : 999.99\n    } ],\n    \"totalAmount\" : 999.99,\n    \"status\" : \"DELIVERED\",\n    \"shippingAddress\" : {\n      \"street\" : \"123 Main St\",\n      \"city\" : \"New York\",\n      \"state\" : \"NY\",\n      \"zipCode\" : \"10001\",\n      \"country\" : \"USA\"\n    },\n    \"createdAt\" : \"2026-11-29T22:21:57.434961\",\n    \"updatedAt\" : \"2026-11-29T22:21:57.434962\"\n  } ],\n  \"pageNumber\" : 0,\n  \"pageSize\" : 1,\n  \"totalElements\" : 6,\n  \"totalPages\" : 6\n}";
    const CART: &str = "{\n  \"username\" : \"admin\",\n  \"items\" : [ ],\n  \"totalPrice\" : 0,\n  \"totalItems\" : 0\n}";
    const OUTBOX: &str = "[ {\n  \"timestamp\" : \"2026-11-29T22:42:15.897272966Z\",\n  \"destination\" : \"email\",\n  \"payload\" : {\n    \"to\" : \"b@example.com\",\n    \"subject\" : \"s\",\n    \"message\" : \"m\",\n    \"template\" : null,\n    \"properties\" : { }\n  }\n} ]";
    const PRODUCT: &[u8] = b"{\n  \"id\" : 9,\n  \"name\" : \"Za\xc5\xbc\xc3\xb3\xc5\x82\xc4\x87 \xe2\x82\xac \xf0\x9f\x98\x80 </script> \\\"q\\\" \\\\ / \xe2\x80\xa8 \x7f \xc3\xa9\",\n  \"description\" : \"line1\\nline2\\ttab\\r\\b\\f\\u0001\\u001F end\",\n  \"price\" : 12.5\n}";

    fn pretty(value: &serde_json::Value) -> String {
        to_string(value, true)
    }

    #[test]
    fn pretty_output_matches_jackson_samples() {
        for sample in [SIGNIN, ORDERS, CART, OUTBOX] {
            let value: serde_json::Value = serde_json::from_str(sample).unwrap();
            assert_eq!(pretty(&value), sample);
        }
    }

    #[test]
    fn escaping_matches_jackson() {
        let value: serde_json::Value = serde_json::from_slice(PRODUCT).unwrap();
        assert_eq!(to_bytes(&value, true), PRODUCT);
        let compact = to_string(&json!({"a": "\u{1}/\u{7f}\u{2028}é"}), false);
        assert_eq!(compact, "{\"a\":\"\\u0001/\u{7f}\u{2028}é\"}");
    }

    #[test]
    fn empty_and_nested_containers() {
        assert_eq!(pretty(&json!({})), "{ }");
        assert_eq!(pretty(&json!([])), "[ ]");
        assert_eq!(
            pretty(&json!({"a": {}, "b": [[], [1, 2]], "c": [{}]})),
            "{\n  \"a\" : { },\n  \"b\" : [ [ ], [ 1, 2 ] ],\n  \"c\" : [ { } ]\n}"
        );
        assert_eq!(
            pretty(&json!([{"a": 1}, {"b": [{"c": null}]}])),
            "[ {\n  \"a\" : 1\n}, {\n  \"b\" : [ {\n    \"c\" : null\n  } ]\n} ]"
        );
    }

    #[test]
    fn compact_output_matches_the_actuator_and_aitesters() {
        let health = json!({"groups": ["liveness", "readiness"], "status": "UP"});
        assert_eq!(
            to_string(&health, false),
            r#"{"groups":["liveness","readiness"],"status":"UP"}"#
        );
        assert_eq!(to_string(&json!({}), false), "{}");
        assert_eq!(to_string(&json!([]), false), "[]");
    }

    #[test]
    fn decimals_keep_their_scale() {
        let value: serde_json::Value = serde_json::from_str(r#"{"p":10.00,"z":0}"#).unwrap();
        assert_eq!(to_string(&value, false), r#"{"p":10.00,"z":0}"#);
    }

    #[derive(Serialize)]
    struct Score {
        score: f64,
    }

    #[test]
    fn doubles_print_like_java() {
        for (value, text) in [
            (1.0, "1.0"),
            (12.5, "12.5"),
            (0.1, "0.1"),
            (100.0, "100.0"),
            (1_234_567.0, "1234567.0"),
            (1e7, "1.0E7"),
            (12_345_678.9, "1.23456789E7"),
            (0.001, "0.001"),
            (0.000_1, "1.0E-4"),
            (-2.5e-5, "-2.5E-5"),
            (0.0, "0.0"),
            (f64::NAN, "NaN"),
        ] {
            assert_eq!(java_double(value), text, "{value}");
        }
        assert_eq!(java_float(0.1), "0.1");
        assert_eq!(java_float(1e10), "1.0E10");
        assert_eq!(to_string(&Score { score: 3.0 }, false), r#"{"score":3.0}"#);
    }

    #[test]
    fn dates_print_like_jackson() {
        let at = |text: &str| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").unwrap();
        assert_eq!(
            format_local_date_time(at("2026-11-10T12:00:00")),
            "2026-11-10T12:00:00"
        );
        assert_eq!(
            format_local_date_time(at("2026-11-29T18:30:45.145250")),
            "2026-11-29T18:30:45.14525"
        );
        let instant = |text: &str| at(text).and_utc();
        assert_eq!(
            format_instant(instant("2026-11-29T18:29:32.637877")),
            "2026-11-29T18:29:32.637877Z"
        );
        assert_eq!(
            format_instant(instant("2026-11-29T18:29:32.6")),
            "2026-11-29T18:29:32.600Z"
        );
        assert_eq!(
            format_instant(instant("2026-11-29T18:29:32")),
            "2026-11-29T18:29:32Z"
        );
        assert_eq!(
            format_date(instant("2026-11-29T22:23:27")),
            "2026-11-29T22:23:27.000Z"
        );
    }

    #[test]
    fn name_uuids_match_the_jdk() {
        assert_eq!(
            name_uuid_from_bytes(b"refund-1").to_string(),
            "b17c1d24-068c-32b9-8ce8-36bb72a615e1"
        );
    }

    #[test]
    fn hash_codes_match_java() {
        assert_eq!(java_hash_code(""), 0);
        assert_eq!(java_hash_code("abc"), 96354);
        assert_eq!(java_hash_code("1234567890"), -2_054_162_789);
    }
}
