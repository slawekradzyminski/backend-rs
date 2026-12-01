//! `TrafficDataSanitizer`: masks secrets in captured traffic before it is stored or published.
//!
//! A value is secret when its JSON key, form or query parameter name, or header name ends in
//! password, secret, token, code, signature, key, cvc and the like (plus a few explicit names
//! such as `otpAuthUri`), except names known to carry public data (`zipCode`, `couponCode`, ...).
//! A bare `code` is a 2FA, recovery or gift card code everywhere except on the coupon and
//! currency endpoints. Gift card codes in request paths are masked too. Email addresses are
//! masked only with `app.traffic.obfuscate-emails`.
//!
//! Java's patterns use possessive quantifiers to stay linear on long strings; the `regex` crate
//! is linear by construction, and a JSON string body cannot contain an unescaped quote, so the
//! greedy forms below match exactly what the possessive ones do.

use std::sync::OnceLock;

use regex::{Captures, Regex};

/// `RULES_VERSION`: bump when the rules change, so stored history is masked again.
pub(crate) const RULES_VERSION: i32 = 1;
pub(crate) const MASK: &str = "***";

const JSON_STRING_BODY: &str = r#"[^"\\]*(?:\\.[^"\\]*)*"#;

fn json_member() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(&format!(
            r#""({JSON_STRING_BODY})"(\s*:\s*)("{JSON_STRING_BODY}"?|-?\d[\d.eE+-]*|true|false|null|\[[^\[\]{{}}]*\]?)"#
        ))
        .expect("the JSON member pattern")
    })
}

fn form_parameter() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"(^|[&;?])([^=&;]+)=([^&;]*)").expect("a pattern"))
}

fn secret_name() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"(?is)^.*(password|passwd|pwd|passphrase|secret|token|code|signature|apikey|api_key|api-key|accesskey|access_key|privatekey|private_key|cvc|cvv|cardnumber|card_number|otpauthuri|qrcodedatauri|authorization|cookie|otp)s?$",
        )
        .expect("a pattern")
    })
}

fn email_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?i)\b[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}\b").expect("a pattern")
    })
}

fn gift_card_path() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^(/api/v1/(?:admin/)?gift-cards/)([^/?]+)").expect("a pattern")
    })
}

const PUBLIC_NAME_SUFFIXES: [&str; 8] = [
    "zipcode",
    "postalcode",
    "countrycode",
    "couponcode",
    "currencycode",
    "statuscode",
    "errorcode",
    "tokentype",
];

const SECRET_HEADERS: [&str; 9] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-local-outbox-key",
    "x-payment-signature",
    "x-service-token",
    "x-webhook-signature",
    "x-api-key",
];

const PUBLIC_CODE_PATHS: [&str; 5] = [
    "/api/v1/coupons",
    "/api/v1/admin/coupons",
    "/api/v1/cart/coupon",
    "/api/v1/currencies",
    "/api/v1/admin/currencies",
];

/// A stored body: the text, whether it was cut, its length before and after (UTF-16 units).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Body {
    pub text: String,
    pub truncated: bool,
    pub original_length: i32,
    pub stored_length: i32,
}

/// The sanitizer of one configuration.
#[derive(Debug, Clone)]
pub(crate) struct Sanitizer {
    pub obfuscate_emails: bool,
    pub max_body_length: usize,
}

/// `String.length()`.
fn java_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first `max` UTF-16 units (`String.substring(0, max)`); a split surrogate pair keeps its
/// high half as Java would (written out as `?` in UTF-8, here the whole character is dropped).
fn java_prefix(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        if units + c.len_utf16() > max {
            return &text[..index];
        }
        units += c.len_utf16();
    }
    text
}

/// `isSecretName`.
#[must_use]
pub(crate) fn is_secret_name(path: Option<&str>, name: &str) -> bool {
    let normalized = crate::validation::java_trim(name).to_lowercase();
    if normalized.is_empty() || PUBLIC_NAME_SUFFIXES.iter().any(|s| normalized.ends_with(s)) {
        return false;
    }
    if normalized == "code"
        && path.is_some_and(|path| PUBLIC_CODE_PATHS.iter().any(|p| path.starts_with(p)))
    {
        return false;
    }
    secret_name().is_match(&normalized)
}

/// `String.isBlank`.
fn blank(text: &str) -> bool {
    text.chars().all(char::is_whitespace)
}

impl Sanitizer {
    /// `sanitizeHeaders`.
    #[must_use]
    pub(crate) fn headers(
        &self,
        headers: Vec<(String, Vec<String>)>,
    ) -> Vec<(String, Vec<String>)> {
        headers
            .into_iter()
            .map(|(name, values)| {
                let lower = name.to_lowercase();
                let masked =
                    if SECRET_HEADERS.contains(&lower.as_str()) || is_secret_name(None, &lower) {
                        values.iter().map(|_| MASK.to_owned()).collect()
                    } else if self.obfuscate_emails {
                        values.iter().map(|value| self.mask_emails(value)).collect()
                    } else {
                        values
                    };
                (name, masked)
            })
            .collect()
    }

    /// `sanitizeBody`: masked, then cut to `app.traffic.max-body-length` characters.
    #[must_use]
    pub(crate) fn body(&self, path: &str, body: &str) -> Body {
        if blank(body) {
            return Body {
                text: String::new(),
                truncated: false,
                original_length: 0,
                stored_length: 0,
            };
        }
        let sanitized = self.mask_stored_body(path, body);
        let original = java_len(&sanitized);
        if original > self.max_body_length {
            let cut = java_prefix(&sanitized, self.max_body_length).to_owned();
            let stored = java_len(&cut);
            return Body {
                text: cut,
                truncated: true,
                original_length: i32::try_from(original).unwrap_or(i32::MAX),
                stored_length: i32::try_from(stored).unwrap_or(i32::MAX),
            };
        }
        Body {
            stored_length: i32::try_from(original).unwrap_or(i32::MAX),
            original_length: i32::try_from(original).unwrap_or(i32::MAX),
            text: sanitized,
            truncated: false,
        }
    }

    /// `maskStoredBody`.
    #[must_use]
    pub(crate) fn mask_stored_body(&self, path: &str, body: &str) -> String {
        if blank(body) {
            return body.to_owned();
        }
        let mut sanitized = mask_json_members(path, body);
        let leading = sanitized.trim_start();
        if !leading.starts_with('{') && !leading.starts_with('[') {
            sanitized = mask_parameters(path, &sanitized);
        }
        self.mask_emails(&sanitized)
    }

    /// `sanitizeQuery`.
    #[must_use]
    pub(crate) fn query(&self, path: &str, query: Option<&str>) -> Option<String> {
        let query = query?;
        if query.is_empty() {
            return Some(String::new());
        }
        Some(self.mask_emails(&mask_parameters(path, query)))
    }

    fn mask_emails(&self, value: &str) -> String {
        if self.obfuscate_emails {
            email_pattern().replace_all(value, MASK).into_owned()
        } else {
            value.to_owned()
        }
    }
}

/// `sanitizePath`: the code of a gift card path masked.
#[must_use]
pub(crate) fn path(path: &str) -> String {
    gift_card_path()
        .replace(path, |caps: &Captures| format!("{}{MASK}", &caps[1]))
        .into_owned()
}

fn mask_json_members(path: &str, body: &str) -> String {
    json_member()
        .replace_all(body, |caps: &Captures| {
            if is_secret_name(Some(path), &caps[1]) {
                let value = &caps[3];
                let masked = if value == "null" {
                    value.to_owned()
                } else if value.starts_with('[') {
                    format!("[\"{MASK}\"]")
                } else {
                    format!("\"{MASK}\"")
                };
                format!("\"{}\"{}{masked}", &caps[1], &caps[2])
            } else {
                caps[0].to_owned()
            }
        })
        .into_owned()
}

/// `URLDecoder.decode` of a parameter name (the raw name when it does not decode).
fn decoded_name(raw: &str) -> String {
    crate::firewall::percent_decode(raw, true).unwrap_or_else(|| raw.to_owned())
}

fn mask_parameters(path: &str, value: &str) -> String {
    form_parameter()
        .replace_all(value, |caps: &Captures| {
            let name = decoded_name(&caps[2]);
            if is_secret_name(Some(path), &name) && !caps[3].is_empty() {
                format!("{}{}={MASK}", &caps[1], &caps[2])
            } else {
                caps[0].to_owned()
            }
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sanitizer() -> Sanitizer {
        Sanitizer {
            obfuscate_emails: true,
            max_body_length: 4000,
        }
    }

    #[test]
    fn secrets_are_masked_like_java() {
        let s = sanitizer();
        assert_eq!(
            s.mask_stored_body(
                "/api/v1/users/signin",
                r#"{"username":"u","password":"p\"q","codes":["a","b"],"zipCode":"00-001","token":null}"#
            ),
            r#"{"username":"u","password":"***","codes":["***"],"zipCode":"00-001","token":null}"#
        );
        assert_eq!(
            s.mask_stored_body("/api/v1/cart/coupon", r#"{"code":"SAVE10"}"#),
            r#"{"code":"SAVE10"}"#
        );
        assert_eq!(
            s.mask_stored_body("/api/v1/cart/gift-card", r#"{"code":"GC-1"}"#),
            r#"{"code":"***"}"#
        );
        assert_eq!(
            s.query("/x", Some("a=1&access_token=xyz&e=u@example.com")),
            Some("a=1&access_token=***&e=***".to_owned())
        );
        assert_eq!(path("/api/v1/gift-cards/GC-ABCD"), "/api/v1/gift-cards/***");
        let headers = s.headers(vec![
            ("Authorization".into(), vec!["Bearer x".into()]),
            ("X-Mail".into(), vec!["me@example.com".into()]),
        ]);
        assert_eq!(headers[0].1, vec!["***".to_owned()]);
        assert_eq!(headers[1].1, vec!["***".to_owned()]);
        let long = "x".repeat(4001);
        let body = s.body("/x", &long);
        assert!(body.truncated);
        assert_eq!((body.original_length, body.stored_length), (4001, 4000));
        assert!(!is_secret_name(None, "tokenType"));
        assert!(is_secret_name(None, "x-auth-token"));
    }

    #[test]
    fn secret_names_cover_suffixes_plurals_and_public_codes() {
        for secret in [
            "password",
            "newPassword",
            "Passwords",
            "client_secret",
            "refreshToken",
            "otp",
            "cardNumber",
            "CVV",
            "x-api-key",
            "recoveryCodes",
            "qrCodeDataUri",
        ] {
            assert!(is_secret_name(None, secret), "{secret}");
        }
        for public in [
            "",
            "  ",
            "username",
            "zipCode",
            "countryCode",
            "statusCode",
            "errorCode",
            "tokenType",
            "email",
            "codex",
        ] {
            assert!(!is_secret_name(None, public), "{public}");
        }
        assert!(is_secret_name(Some("/api/v1/orders"), "code"));
        assert!(!is_secret_name(Some("/api/v1/admin/coupons/5"), "code"));
        assert!(!is_secret_name(Some("/api/v1/currencies"), " CODE "));
        // Only the bare name is public on those paths.
        assert!(is_secret_name(Some("/api/v1/coupons"), "giftCode"));
    }

    #[test]
    fn json_members_of_every_value_type_are_masked() {
        let s = sanitizer();
        assert_eq!(
            s.mask_stored_body(
                "/x",
                r#"{"pin" : 1234, "secret": true, "token": [1, 2], "apiKey": -1.5e3, "nested": {"password": "a"}}"#
            ),
            r#"{"pin" : 1234, "secret": "***", "token": ["***"], "apiKey": "***", "nested": {"password": "***"}}"#
        );
        // A string that is not a member name is left alone.
        assert_eq!(
            s.mask_stored_body("/x", r#"["password"]"#),
            r#"["password"]"#
        );
    }

    #[test]
    fn form_bodies_and_queries_mask_secret_parameters() {
        let s = sanitizer();
        assert_eq!(
            s.mask_stored_body("/x", "user=a&pass%77ord=x&token=&otp=1"),
            "user=a&pass%77ord=***&token=&otp=***"
        );
        assert_eq!(s.query("/x", None), None);
        assert_eq!(s.query("/x", Some("")).as_deref(), Some(""));
        assert_eq!(
            s.query("/x", Some("q=1;secret=s")).as_deref(),
            Some("q=1;secret=***")
        );
    }

    #[test]
    fn emails_are_masked_only_when_configured() {
        let plain = Sanitizer {
            obfuscate_emails: false,
            max_body_length: 4000,
        };
        assert_eq!(plain.mask_stored_body("/x", "mail a@b.io"), "mail a@b.io");
        let headers = plain.headers(vec![("From".into(), vec!["a@b.io".into()])]);
        assert_eq!(headers[0].1, vec!["a@b.io".to_owned()]);
        assert_eq!(
            sanitizer().mask_stored_body("/x", "Mail: John.Doe+x@Example.co.uk!"),
            "Mail: ***!"
        );
        let headers = plain.headers(vec![
            ("Set-Cookie".into(), vec!["a=1".into(), "b=2".into()]),
            ("X-Service-Token".into(), vec!["t".into()]),
        ]);
        assert_eq!(headers[0].1, vec!["***".to_owned(), "***".to_owned()]);
        assert_eq!(headers[1].1, vec!["***".to_owned()]);
    }

    #[test]
    fn bodies_are_cut_by_utf16_length() {
        let s = Sanitizer {
            obfuscate_emails: false,
            max_body_length: 3,
        };
        assert_eq!(
            s.body("/x", "   "),
            Body {
                text: String::new(),
                truncated: false,
                original_length: 0,
                stored_length: 0
            }
        );
        let body = s.body("/x", "abc");
        assert!(!body.truncated);
        assert_eq!((body.original_length, body.stored_length), (3, 3));
        let body = s.body("/x", "ab\u{1F600}");
        assert!(body.truncated);
        assert_eq!(body.text, "ab");
        assert_eq!((body.original_length, body.stored_length), (4, 2));
        assert_eq!(java_len("\u{1F600}é"), 3);
        assert_eq!(java_prefix("héllo", 2), "hé");
    }

    #[test]
    fn gift_card_codes_in_paths_are_masked() {
        assert_eq!(path("/api/v1/products/1"), "/api/v1/products/1");
        assert_eq!(path("/api/v1/gift-cards"), "/api/v1/gift-cards");
    }
}
