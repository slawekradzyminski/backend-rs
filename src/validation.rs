//! Request validation: the constraint checks with their default messages (`NotBlank`, `Size`,
//! `Email`, ..., plus `VisibleText`, `MinLengthUnlessBlank` and `MaxUtf8Bytes`) and the
//! reduction of the violations to the one-message-per-field 400 body.
//!
//! Lengths are counted in UTF-16 code units.
//!
//! ```ignore
//! let mut v = Violations::new();
//! v.field("username", dto.username.as_deref())
//!     .not_null("Username is required")
//!     .size_min(4, "Minimum username length: 4 characters");
//! v.finish()?;
//! ```

use std::sync::LazyLock;

use regex::Regex;
use unicode_general_category::{GeneralCategory, get_general_category};

use crate::error::ApiError;

/// One failed constraint: the field (or object) name, the constraint's simple annotation name and
/// the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Violation {
    pub field: String,
    pub code: &'static str,
    pub message: String,
}

/// `ValidationMessages.rank`: required first, then format, then length or range.
fn rank(code: &str) -> u8 {
    match code {
        "NotNull" | "NotBlank" | "NotEmpty" | "VisibleText" => 0,
        "Size"
        | "Length"
        | "MinLengthUnlessBlank"
        | "Min"
        | "Max"
        | "DecimalMin"
        | "DecimalMax"
        | "Digits"
        | "Positive"
        | "PositiveOrZero"
        | "Negative"
        | "NegativeOrZero"
        | "MaxUtf8Bytes" => 2,
        _ => 1,
    }
}

/// `ValidationMessages.byField`: sorted by rank, then by message (`String.compareTo`, UTF-16
/// order); the first message per field wins and the map keeps that order.
#[must_use]
pub(crate) fn by_field(mut violations: Vec<Violation>) -> Vec<(String, String)> {
    violations.sort_by(|a, b| {
        rank(a.code)
            .cmp(&rank(b.code))
            .then_with(|| a.message.encode_utf16().cmp(b.message.encode_utf16()))
    });
    let mut out: Vec<(String, String)> = Vec::new();
    for violation in violations {
        if !out.iter().any(|(field, _)| *field == violation.field) {
            out.push((violation.field, violation.message));
        }
    }
    out
}

/// The violations of one request body.
#[derive(Debug, Default)]
pub(crate) struct Violations {
    list: Vec<Violation>,
}

impl Violations {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The checks of one string field.
    pub(crate) fn field<'a>(&'a mut self, name: &'a str, value: Option<&'a str>) -> Field<'a> {
        Field {
            violations: self,
            name,
            value,
        }
    }

    /// Records a violation directly (object-level checks, non-string fields).
    pub(crate) fn add(&mut self, field: &str, code: &'static str, message: &str) {
        self.list.push(Violation {
            field: field.to_owned(),
            code,
            message: message.to_owned(),
        });
    }

    /// Every violation in declaration order (`Validator.validate`, one entry per failed
    /// constraint).
    #[must_use]
    pub(crate) fn into_list(self) -> Vec<Violation> {
        self.list
    }

    /// `Ok` without violations, else the 400 validation body.
    pub(crate) fn finish(self) -> Result<(), ApiError> {
        if self.list.is_empty() {
            Ok(())
        } else {
            Err(ApiError::Validation(by_field(self.list)))
        }
    }
}

/// The constraint checks of one string field, each null-tolerant except the `Not*` ones.
pub(crate) struct Field<'a> {
    violations: &'a mut Violations,
    name: &'a str,
    value: Option<&'a str>,
}

impl Field<'_> {
    fn check(&mut self, ok: bool, code: &'static str, message: &str) -> &mut Self {
        if !ok {
            self.violations.add(self.name, code, message);
        }
        self
    }

    /// `@NotNull`.
    pub(crate) fn not_null(&mut self, message: &str) -> &mut Self {
        let ok = self.value.is_some();
        self.check(ok, "NotNull", message)
    }

    /// `@NotEmpty`: not null and at least one character.
    pub(crate) fn not_empty(&mut self, message: &str) -> &mut Self {
        let ok = self.value.is_some_and(|v| !v.is_empty());
        self.check(ok, "NotEmpty", message)
    }

    /// `@NotBlank`: not null and something left after `String.trim()`.
    pub(crate) fn not_blank(&mut self, message: &str) -> &mut Self {
        let ok = self.value.is_some_and(|v| !trim_controls(v).is_empty());
        self.check(ok, "NotBlank", message)
    }

    /// `@VisibleText`: null passes; otherwise at least one visible code point.
    pub(crate) fn visible_text(&mut self, allow_empty: bool, message: &str) -> &mut Self {
        let ok = self
            .value
            .is_none_or(|v| (allow_empty && v.is_empty()) || has_visible_character(v));
        self.check(ok, "VisibleText", message)
    }

    /// `@Size(min)`.
    pub(crate) fn size_min(&mut self, min: usize, message: &str) -> &mut Self {
        let ok = self.value.is_none_or(|v| utf16_len(v) >= min);
        self.check(ok, "Size", message)
    }

    /// `@Size(max)`.
    pub(crate) fn size_max(&mut self, max: usize, message: &str) -> &mut Self {
        let ok = self.value.is_none_or(|v| utf16_len(v) <= max);
        self.check(ok, "Size", message)
    }

    /// `@Size(min, max)` with the default message `size must be between {min} and {max}`.
    pub(crate) fn size(&mut self, min: usize, max: usize) -> &mut Self {
        let ok = self
            .value
            .is_none_or(|v| (min..=max).contains(&utf16_len(v)));
        let message = format!("size must be between {min} and {max}");
        self.check(ok, "Size", &message)
    }

    /// `@Pattern`: the whole value must match (`Matcher.matches`). `regex` must be anchored.
    pub(crate) fn pattern(&mut self, regex: &Regex, message: &str) -> &mut Self {
        let ok = self.value.is_none_or(|v| regex.is_match(v));
        self.check(ok, "Pattern", message)
    }

    /// `@Email`: null and empty pass.
    pub(crate) fn email(&mut self, message: &str) -> &mut Self {
        let ok = self.value.is_none_or(is_valid_email);
        self.check(ok, "Email", message)
    }

    /// `@MinLengthUnlessBlank`: null or blank passes.
    pub(crate) fn min_length_unless_blank(&mut self, min: usize, message: &str) -> &mut Self {
        let ok = self
            .value
            .is_none_or(|v| is_blank(v) || utf16_len(v) >= min);
        self.check(ok, "MinLengthUnlessBlank", message)
    }

    /// `@MaxUtf8Bytes`.
    pub(crate) fn max_utf8_bytes(&mut self, max: usize, message: &str) -> &mut Self {
        let ok = self.value.is_none_or(|v| v.len() <= max);
        self.check(ok, "MaxUtf8Bytes", message)
    }
}

/// Length in UTF-16 code units, the unit every length limit of the API uses.
#[must_use]
pub(crate) fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Strips code points up to U+0020 (spaces and control characters) at both ends.
#[must_use]
pub(crate) fn trim_controls(text: &str) -> &str {
    text.trim_matches(|c: char| c <= ' ')
}

/// Whitespace for blank checks: Unicode separators and ASCII control whitespace, but not the
/// non-breaking spaces.
#[must_use]
pub(crate) fn is_whitespace_char(c: char) -> bool {
    match c {
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | '\u{001C}'..='\u{001F}' => true,
        '\u{00A0}' | '\u{2007}' | '\u{202F}' => false,
        _ => matches!(
            get_general_category(c),
            GeneralCategory::SpaceSeparator
                | GeneralCategory::LineSeparator
                | GeneralCategory::ParagraphSeparator
        ),
    }
}

/// Empty or only whitespace (see [`is_whitespace_char`]).
#[must_use]
pub(crate) fn is_blank(text: &str) -> bool {
    text.chars().all(is_whitespace_char)
}

/// Strips [`is_whitespace_char`] characters at both ends.
#[must_use]
pub(crate) fn strip_whitespace(text: &str) -> &str {
    text.trim_matches(is_whitespace_char)
}

/// At least one non-whitespace character.
#[must_use]
pub(crate) fn has_text(text: &str) -> bool {
    !is_blank(text)
}

/// `VisibleTextValidator.hasVisibleCharacter`.
#[must_use]
pub(crate) fn has_visible_character(text: &str) -> bool {
    text.chars().any(|c| {
        if is_whitespace_char(c)
            || matches!(
                get_general_category(c),
                GeneralCategory::SpaceSeparator
                    | GeneralCategory::LineSeparator
                    | GeneralCategory::ParagraphSeparator
            )
            || matches!(
                c,
                '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}' | '\u{2800}'
            )
        {
            return false;
        }
        !matches!(
            get_general_category(c),
            GeneralCategory::Control
                | GeneralCategory::Format
                | GeneralCategory::Unassigned
                | GeneralCategory::PrivateUse
                | GeneralCategory::Surrogate
        )
    })
}

const LOCAL_ATOM: &str = r"[a-z0-9!#$%&'*+/=?^_`{|}~\x{0080}-\x{10FFFF}-]";
const LOCAL_QUOTED_ATOM: &str =
    r#"(?:[a-z0-9!#$%&'*.(),<>\[\]:;  @+/=?^_`{|}~\x{0080}-\x{10FFFF}-]|\\\\|\\")"#;
const DOMAIN_CHAR: &str = r"[a-z\x{0080}-\x{10FFFF}0-9!#$%&'*+/=?^_`{|}~]";
const IP_V4: &str = r"[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}";
const IP_V6: &str = r"(?:(?:[0-9a-fA-F]{1,4}:){7}[0-9a-fA-F]{1,4}|(?:[0-9a-fA-F]{1,4}:){1,7}:|(?:[0-9a-fA-F]{1,4}:){1,6}:[0-9a-fA-F]{1,4}|(?:[0-9a-fA-F]{1,4}:){1,5}(?::[0-9a-fA-F]{1,4}){1,2}|(?:[0-9a-fA-F]{1,4}:){1,4}(?::[0-9a-fA-F]{1,4}){1,3}|(?:[0-9a-fA-F]{1,4}:){1,3}(?::[0-9a-fA-F]{1,4}){1,4}|(?:[0-9a-fA-F]{1,4}:){1,2}(?::[0-9a-fA-F]{1,4}){1,5}|[0-9a-fA-F]{1,4}:(?:(?::[0-9a-fA-F]{1,4}){1,6})|:(?:(?::[0-9a-fA-F]{1,4}){1,7}|:)|fe80:(?::[0-9a-fA-F]{0,4}){0,4}%[0-9a-zA-Z]{1,}|::(?:ffff(?::0{1,4}){0,1}:){0,1}(?:(?:25[0-5]|(?:2[0-4]|1{0,1}[0-9]){0,1}[0-9])\.){3,3}(?:25[0-5]|(?:2[0-4]|1{0,1}[0-9]){0,1}[0-9])|(?:[0-9a-fA-F]{1,4}:){1,4}:(?:(?:25[0-5]|(?:2[0-4]|1{0,1}[0-9]){0,1}[0-9])\.){3,3}(?:25[0-5]|(?:2[0-4]|1{0,1}[0-9]){0,1}[0-9]))";

static LOCAL_PART: LazyLock<Regex> = LazyLock::new(|| {
    let word = format!("(?:{LOCAL_ATOM}+|\"{LOCAL_QUOTED_ATOM}+\")");
    Regex::new(&format!("(?i)^{word}(?:\\.{word})*$")).expect("local part pattern")
});

static DOMAIN_PART: LazyLock<Regex> = LazyLock::new(|| {
    let label = format!("(?:{DOMAIN_CHAR}-*)*{DOMAIN_CHAR}+");
    let domain = format!("{label}+(?:\\.{label}+)*");
    Regex::new(&format!(
        "(?i)^(?:{domain}|\\[{IP_V4}\\]|\\[IPv6:{IP_V6}\\])$"
    ))
    .expect("domain pattern")
});

/// Email syntax: split at the last `@`; a local part of at most 64
/// characters matching the RFC atom pattern; a domain matching the domain pattern without a
/// trailing dot, whose labels fit IDN (at most 63 characters) and whose total length is at
/// most 255.
#[must_use]
pub(crate) fn is_valid_email(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Some(at) = value.rfind('@') else {
        return false;
    };
    let (local, domain) = (&value[..at], &value[at + 1..]);
    if utf16_len(local) > 64 || !LOCAL_PART.is_match(local) {
        return false;
    }
    if domain.ends_with('.') || !DOMAIN_PART.is_match(domain) {
        return false;
    }
    if domain.starts_with('[') {
        return domain.len() <= 255;
    }
    if domain
        .split('.')
        .any(|label| label.is_empty() || label.len() > 63)
    {
        return false;
    }
    domain.len() <= 255
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_ordered_by_rank_then_text() {
        let mut v = Violations::new();
        v.field("username", Some("abc"))
            .not_null("Username is required")
            .size_min(4, "Minimum username length: 4 characters");
        v.field("email", Some("invalid-email"))
            .not_blank("Email is required")
            .email("Email should be valid");
        v.field("password", Some("short"))
            .min_length_unless_blank(8, "Minimum password length: 8 characters");
        v.field("firstName", None).not_null("firstName is required");
        let Err(ApiError::Validation(map)) = v.finish() else {
            panic!()
        };
        let keys: Vec<&str> = map.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["firstName", "email", "password", "username"]);
    }

    #[test]
    fn emails_follow_the_rfc_patterns() {
        for ok in [
            "a@b",
            "alice.smith@yahoo.com",
            "x+y@example.co.uk",
            "\"a b\"@example.com",
            "a@[1.2.3.4]",
            "zażółć@example.pl",
            "",
        ] {
            assert!(is_valid_email(ok), "{ok}");
        }
        for bad in [
            "invalid-email",
            "a@",
            "@b.com",
            "a@b.",
            "a b@c.com",
            "a..b@c.com",
            "a@-b.com",
            &format!("{}@b.com", "a".repeat(65)),
            &format!("a@{}.com", "b".repeat(64)),
        ] {
            assert!(!is_valid_email(bad), "{bad}");
        }
    }

    #[test]
    fn visible_text_ignores_blank_glyphs() {
        assert!(has_visible_character("a"));
        assert!(has_visible_character("中"));
        assert!(!has_visible_character(" \t\u{3000}\u{3164}\u{200B}"));
        assert!(!has_visible_character("\u{E000}"));
        assert!(is_blank(" \u{2003}"));
        assert!(!is_blank("\u{00A0}"));
        assert_eq!(utf16_len("😀"), 2);
    }
    fn violations(build: impl FnOnce(&mut Violations)) -> Vec<(&'static str, String)> {
        let mut v = Violations::new();
        build(&mut v);
        v.into_list()
            .into_iter()
            .map(|violation| (violation.code, violation.field))
            .collect()
    }

    #[test]
    fn null_fails_only_the_not_constraints() {
        let codes = violations(|v| {
            v.field("f", None)
                .not_null("n")
                .not_empty("e")
                .not_blank("b")
                .visible_text(false, "v")
                .size_min(1, "s")
                .size_max(1, "s")
                .size(1, 2)
                .email("m")
                .min_length_unless_blank(3, "l")
                .max_utf8_bytes(1, "u");
        });
        let codes: Vec<&str> = codes.iter().map(|(code, _)| *code).collect();
        assert_eq!(codes, ["NotNull", "NotEmpty", "NotBlank"]);
    }

    #[test]
    fn empty_and_blank_strings() {
        let codes = |value: &'static str| -> Vec<&'static str> {
            violations(|v| {
                v.field("f", Some(value))
                    .not_empty("e")
                    .not_blank("b")
                    .visible_text(false, "v");
            })
            .into_iter()
            .map(|(code, _)| code)
            .collect()
        };
        assert_eq!(codes(""), ["NotEmpty", "NotBlank", "VisibleText"]);
        assert_eq!(codes(" \t"), ["NotBlank", "VisibleText"]);
        // NBSP survives String.trim() but is not visible.
        assert_eq!(codes("\u{00A0}"), ["VisibleText"]);
        assert_eq!(codes("x"), Vec::<&str>::new());
        let allowed = violations(|v| {
            v.field("f", Some("")).visible_text(true, "v");
        });
        assert_eq!(allowed, Vec::new());
    }

    #[test]
    fn sizes_count_utf16_units_inclusively() {
        let fails = |value: &str, min: usize, max: usize| {
            let mut v = Violations::new();
            v.field("f", Some(value)).size(min, max);
            let list = v.into_list();
            list.first().map(|violation| violation.message.clone())
        };
        assert_eq!(fails("ab", 2, 3), None);
        assert_eq!(fails("abc", 2, 3), None);
        assert_eq!(
            fails("abcd", 2, 3),
            Some("size must be between 2 and 3".into())
        );
        assert_eq!(
            fails("a", 2, 3),
            Some("size must be between 2 and 3".into())
        );
        // One emoji is two UTF-16 units.
        assert_eq!(fails("😀", 2, 2), None);
        assert_eq!(fails("ł", 1, 1), None);
        let mut v = Violations::new();
        v.field("f", Some("😀"))
            .size_max(1, "too long")
            .size_min(3, "too short");
        assert_eq!(v.into_list().len(), 2);
    }

    #[test]
    fn utf8_bytes_and_min_length_unless_blank() {
        let count = |value: &str| {
            let mut v = Violations::new();
            v.field("f", Some(value))
                .max_utf8_bytes(4, "bytes")
                .min_length_unless_blank(3, "min");
            v.into_list().len()
        };
        assert_eq!(count("abcd"), 0);
        assert_eq!(count("żż"), 1); // 4 bytes but 2 characters
        assert_eq!(count("żżż"), 1); // 6 bytes
        assert_eq!(count("ab"), 1);
        assert_eq!(count(""), 0);
        assert_eq!(count("  "), 0);
        assert_eq!(count("\u{2003}"), 0);
    }

    #[test]
    fn patterns_must_match_the_whole_value() {
        let regex = Regex::new("^[a-z]+$").unwrap();
        let ok = |value: &str| {
            let mut v = Violations::new();
            v.field("f", Some(value)).pattern(&regex, "p");
            v.finish().is_ok()
        };
        assert!(ok("abc"));
        assert!(!ok("abc1"));
        assert!(!ok(""));
    }

    #[test]
    fn by_field_keeps_the_first_message_per_field_after_sorting() {
        let violation = |field: &str, code: &'static str, message: &str| Violation {
            field: field.into(),
            code,
            message: message.into(),
        };
        let map = by_field(vec![
            violation("a", "Size", "a size"),
            violation("b", "Pattern", "b pattern"),
            violation("a", "NotBlank", "a blank"),
            violation("c", "Max", "B max"),
            violation("c", "Min", "A min"),
        ]);
        assert_eq!(
            map,
            [
                ("a".to_owned(), "a blank".to_owned()),
                ("b".to_owned(), "b pattern".to_owned()),
                ("c".to_owned(), "A min".to_owned()),
            ]
        );
        assert_eq!(by_field(Vec::new()), Vec::new());
        assert!(Violations::new().finish().is_ok());
    }

    #[test]
    fn messages_compare_in_utf16_order() {
        // U+1F600 is the surrogate pair D83D DE00, which sorts before U+FF5E in UTF-16.
        let map = by_field(vec![
            Violation {
                field: "f".into(),
                code: "Pattern",
                message: "\u{FF5E}".into(),
            },
            Violation {
                field: "f".into(),
                code: "Pattern",
                message: "😀".into(),
            },
        ]);
        assert_eq!(map[0].1, "😀");
    }

    #[test]
    fn string_helpers() {
        assert_eq!(trim_controls("\u{0001} a \u{001F}"), "a");
        assert_eq!(trim_controls("\u{00A0}a"), "\u{00A0}a");
        assert_eq!(strip_whitespace("\u{2003}a\u{3000}"), "a");
        assert_eq!(strip_whitespace("\u{00A0}a"), "\u{00A0}a");
        assert!(is_whitespace_char('\u{001C}'));
        assert!(is_whitespace_char('\u{2028}'));
        assert!(!is_whitespace_char('\u{200B}'));
        assert!(is_blank(""));
        assert!(!has_text(""));
        assert!(has_text(" a "));
        assert_eq!(utf16_len(""), 0);
        assert_eq!(utf16_len("aż😀"), 4);
    }

    #[test]
    fn email_edge_cases() {
        for ok in [
            "\"a@b\"@example.com",
            "a@[IPv6:2001:db8::1]",
            "user@sub-domain.example",
            "Ünïcode@exämple.de",
            &format!("{}@b.com", "a".repeat(64)),
            &format!("a@{}.com", "b".repeat(63)),
        ] {
            assert!(is_valid_email(ok), "{ok}");
        }
        for bad in [
            "a@b..com",
            ".a@b.com",
            "a.@b.com",
            "a@b.com.",
            "a@[1.2.3.4",
            "no-at-sign",
            &format!("a@{}", vec!["b".repeat(63); 5].join(".")),
        ] {
            assert!(!is_valid_email(bad), "{bad}");
        }
    }
}
