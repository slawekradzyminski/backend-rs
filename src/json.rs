//! JSON output and the identifier and date formats of the JDK.
//!
//! Bodies are plain compact `serde_json` output: consumers parse JSON, so Jackson's text layout
//! is not reproduced (`PORTING.md` section 9). Field order, value types and values still match.
//! Decimals keep their scale (`arbitrary_precision`), so money prints exactly as stored.

use chrono::{DateTime, NaiveDateTime, SecondsFormat, Timelike, Utc};
use md5::{Digest, Md5};
use serde::Serialize;
use uuid::Uuid;

/// Serialises `value` as compact JSON.
#[must_use]
pub(crate) fn to_bytes<T: Serialize + ?Sized>(value: &T) -> Vec<u8> {
    // Serialising to memory fails only for maps with non-string keys, which no DTO has.
    serde_json::to_vec(value).expect("JSON serialisation of a response")
}

/// [`to_bytes`] as a string.
#[must_use]
pub(crate) fn to_string<T: Serialize + ?Sized>(value: &T) -> String {
    String::from_utf8(to_bytes(value)).expect("serde_json writes UTF-8")
}

/// Jackson's `INDENT_OUTPUT` layout (`DefaultPrettyPrinter`): two-space indented objects with
/// `"key" : value`, arrays on one line as `[ a, b ]`, empty containers as `{ }` and `[ ]`.
#[must_use]
pub(crate) fn to_jackson_pretty(value: &serde_json::Value) -> String {
    fn write(value: &serde_json::Value, indent: usize, out: &mut String) {
        match value {
            serde_json::Value::Object(map) if map.is_empty() => out.push_str("{ }"),
            serde_json::Value::Object(map) => {
                out.push('{');
                for (index, (key, item)) in map.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push('\n');
                    out.push_str(&" ".repeat(indent + 2));
                    out.push_str(&to_string(key));
                    out.push_str(" : ");
                    write(item, indent + 2, out);
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent));
                out.push('}');
            }
            serde_json::Value::Array(items) if items.is_empty() => out.push_str("[ ]"),
            serde_json::Value::Array(items) => {
                out.push_str("[ ");
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write(item, indent, out);
                }
                out.push_str(" ]");
            }
            other => out.push_str(&to_string(other)),
        }
    }
    let mut out = String::new();
    write(value, 0, &mut out);
    out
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

    #[test]
    fn output_is_compact() {
        let health = json!({"groups": ["liveness", "readiness"], "status": "UP"});
        assert_eq!(
            to_string(&health),
            r#"{"groups":["liveness","readiness"],"status":"UP"}"#
        );
        assert_eq!(to_string(&json!({})), "{}");
        assert_eq!(to_string(&json!([])), "[]");
    }

    #[test]
    fn decimals_keep_their_scale() {
        let value: serde_json::Value = serde_json::from_str(r#"{"p":10.00,"z":0}"#).unwrap();
        assert_eq!(to_string(&value), r#"{"p":10.00,"z":0}"#);
    }

    #[derive(Serialize)]
    struct Score {
        score: f64,
    }

    #[test]
    fn doubles_keep_a_fraction() {
        assert_eq!(to_string(&Score { score: 3.0 }), r#"{"score":3.0}"#);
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

    #[test]
    fn pretty_output_matches_jackson() {
        let value = serde_json::json!({"a": "x", "codes": [], "list": ["A", "B"], "nested": {}});
        assert_eq!(
            super::to_jackson_pretty(&value),
            "{\n  \"a\" : \"x\",\n  \"codes\" : [ ],\n  \"list\" : [ \"A\", \"B\" ],\n  \"nested\" : { }\n}"
        );
    }

    #[test]
    fn local_date_times_trim_trailing_fraction_zeros() {
        let at = |text: &str| format_local_date_time(text.parse().unwrap());
        assert_eq!(at("2026-11-10T12:00:00"), "2026-11-10T12:00:00");
        assert_eq!(at("2026-11-10T12:00:00.5"), "2026-11-10T12:00:00.5");
        assert_eq!(at("2026-11-10T12:00:00.120"), "2026-11-10T12:00:00.12");
        assert_eq!(
            at("2026-11-10T12:00:00.000000001"),
            "2026-11-10T12:00:00.000000001"
        );
        assert_eq!(at("0999-01-01T00:00:00"), "0999-01-01T00:00:00");
    }

    #[test]
    fn instants_and_dates_use_their_fraction_rules() {
        let instant: DateTime<Utc> = "2026-11-29T18:29:32.1Z".parse().unwrap();
        assert_eq!(format_instant(instant), "2026-11-29T18:29:32.100Z");
        assert_eq!(format_date(instant), "2026-11-29T18:29:32.100Z");
        let micros: DateTime<Utc> = "2026-11-29T18:29:32.000001Z".parse().unwrap();
        assert_eq!(format_instant(micros), "2026-11-29T18:29:32.000001Z");
        assert_eq!(format_date(micros), "2026-11-29T18:29:32.000Z");
    }

    #[test]
    fn hash_codes_wrap_and_count_utf16_units() {
        assert_eq!(java_hash_code(""), 0);
        assert_eq!(java_hash_code("a"), 97);
        // Known JDK values: overflow wraps, and an emoji hashes as two surrogates.
        assert_eq!(java_hash_code("polygenelubricants"), i32::MIN);
        assert_eq!(java_hash_code("\u{1F600}"), 31 * 0xD83D + 0xDE00);
    }

    #[test]
    fn pretty_output_nests_objects_and_escapes_keys() {
        let value = serde_json::json!({"a": {"b": [ {}, []], "c\"d": null}});
        assert_eq!(
            to_jackson_pretty(&value),
            "{\n  \"a\" : {\n    \"b\" : [ { }, [ ] ],\n    \"c\\\"d\" : null\n  }\n}"
        );
        assert_eq!(to_jackson_pretty(&serde_json::json!("x")), "\"x\"");
    }
}
