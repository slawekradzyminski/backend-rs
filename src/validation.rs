//! Bean Validation as the Java DTOs use it: the constraint checks (Hibernate Validator's
//! semantics and default messages, plus the backend's own `VisibleText`, `MinLengthUnlessBlank`
//! and `MaxUtf8Bytes`) and `ValidationMessages.byField`, which turns the violations into the
//! one-message-per-field 400 body.
//!
//! Lengths are Java `String.length()`: UTF-16 code units.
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
        let ok = self.value.is_some_and(|v| !java_trim(v).is_empty());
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

    /// `@Email` (Hibernate Validator): null and empty pass.
    pub(crate) fn email(&mut self, message: &str) -> &mut Self {
        let ok = self.value.is_none_or(is_valid_email);
        self.check(ok, "Email", message)
    }

    /// `@MinLengthUnlessBlank`: null or blank passes.
    pub(crate) fn min_length_unless_blank(&mut self, min: usize, message: &str) -> &mut Self {
        let ok = self
            .value
            .is_none_or(|v| java_is_blank(v) || utf16_len(v) >= min);
        self.check(ok, "MinLengthUnlessBlank", message)
    }

    /// `@MaxUtf8Bytes`.
    pub(crate) fn max_utf8_bytes(&mut self, max: usize, message: &str) -> &mut Self {
        let ok = self.value.is_none_or(|v| v.len() <= max);
        self.check(ok, "MaxUtf8Bytes", message)
    }
}

/// `String.length()`.
#[must_use]
pub(crate) fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `String.trim()`: strips code points up to U+0020 at both ends.
#[must_use]
pub(crate) fn java_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c <= ' ')
}

/// `Character.isWhitespace`.
#[must_use]
pub(crate) fn java_is_whitespace(c: char) -> bool {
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

/// `String.isBlank()`.
#[must_use]
pub(crate) fn java_is_blank(text: &str) -> bool {
    text.chars().all(java_is_whitespace)
}

/// `String.strip()`.
#[must_use]
pub(crate) fn java_strip(text: &str) -> &str {
    text.trim_matches(java_is_whitespace)
}

/// `StringUtils.hasText`: at least one non-whitespace character.
#[must_use]
pub(crate) fn has_text(text: &str) -> bool {
    !java_is_blank(text)
}

/// `VisibleTextValidator.hasVisibleCharacter`.
#[must_use]
pub(crate) fn has_visible_character(text: &str) -> bool {
    text.chars().any(|c| {
        if java_is_whitespace(c)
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

/// Hibernate Validator's `EmailValidator`: split at the last `@`; a local part of at most 64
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
    fn emails_follow_hibernate() {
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
        assert!(java_is_blank(" \u{2003}"));
        assert!(!java_is_blank("\u{00A0}"));
        assert_eq!(utf16_len("😀"), 2);
    }
}
