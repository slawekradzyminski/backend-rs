//! `TotpService` with otp-java 2.2.0's generator: RFC 6238 TOTP with HMAC-SHA1, 6 digits and a
//! 30-second period. The secret is otp-java's `SecretGenerator.generate(bits)`: random bytes in
//! Apache commons-codec Base32 (RFC 4648 alphabet, `=` padding), and the generator Base32-decodes
//! the ASCII text again before using it as the HMAC key.

use std::fmt::Write;

use hmac::{Hmac, Mac};
use rand::Rng as _;
use sha1::Sha1;

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
pub(crate) const PASSWORD_LENGTH: usize = 6;

/// Apache `Base32.encode`: RFC 4648, padded to a multiple of 8 characters.
#[must_use]
pub(crate) fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(5) {
        let mut buffer = [0u8; 5];
        buffer[..chunk.len()].copy_from_slice(chunk);
        let bits = buffer
            .iter()
            .fold(0u64, |acc, byte| acc << 8 | u64::from(*byte));
        let symbols = (chunk.len() * 8).div_ceil(5);
        for index in 0..8 {
            if index < symbols {
                let value = (bits >> (35 - 5 * index)) & 31;
                out.push(char::from(ALPHABET[usize::try_from(value).unwrap_or(0)]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Apache `Base32.decode` (lenient): lower case is accepted, other characters outside the
/// alphabet are skipped, padding ends
/// the input, and trailing bits that do not fill a byte are dropped.
#[must_use]
pub(crate) fn base32_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buffer: u64 = 0;
    let mut bits = 0u32;
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        let Some(value) = ALPHABET
            .iter()
            .position(|c| *c == byte.to_ascii_uppercase())
        else {
            continue;
        };
        buffer = buffer << 5 | u64::try_from(value).unwrap_or(0);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((buffer >> bits) & 0xff).unwrap_or(0));
        }
    }
    out
}

/// `generateSecret`: `bits / 8` random bytes in Base32.
#[must_use]
pub(crate) fn generate_secret(bits: i32) -> String {
    let length = usize::try_from(bits / 8).unwrap_or(20);
    let mut bytes = vec![0u8; length];
    rand::rng().fill_bytes(&mut bytes);
    base32_encode(&bytes)
}

/// The code of one time step.
#[must_use]
pub(crate) fn code_at_step(secret: &str, step: u64) -> String {
    let key = base32_decode(secret);
    let mut mac =
        <Hmac<Sha1> as hmac::KeyInit>::new_from_slice(&key).expect("HMAC takes any key length");
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = usize::from(hash[hash.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        hash[offset] & 0x7f,
        hash[offset + 1],
        hash[offset + 2],
        hash[offset + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
}

/// `submittedCode.matches("\\d{6}")` (Java's `\d` is ASCII only).
#[must_use]
pub(crate) fn is_six_digits(code: &str) -> bool {
    code.len() == PASSWORD_LENGTH && code.bytes().all(|b| b.is_ascii_digit())
}

/// `findMatchingTimeStep`: the step whose code equals `code`, checked in the order 0, -1, +1,
/// -2, +2 ... up to `adjacent` steps; steps at or below `last_accepted` are refused (replay
/// protection).
#[must_use]
pub(crate) fn find_matching_step(
    secret: &str,
    code: &str,
    last_accepted: Option<i64>,
    epoch_seconds: i64,
    period_seconds: i64,
    adjacent: i32,
) -> Option<i64> {
    if !is_six_digits(code) || period_seconds <= 0 {
        return None;
    }
    let current = epoch_seconds.div_euclid(period_seconds);
    let matches = |step: i64| {
        if step < 0 || last_accepted.is_some_and(|last| step <= last) {
            return false;
        }
        let expected = code_at_step(secret, u64::try_from(step).unwrap_or(0));
        subtle::ConstantTimeEq::ct_eq(expected.as_bytes(), code.as_bytes()).into()
    };
    for offset in 0..=i64::from(adjacent.max(0)) {
        if matches(current - offset) {
            return Some(current - offset);
        }
        if offset > 0 && matches(current + offset) {
            return Some(current + offset);
        }
    }
    None
}

/// `URLEncoder.encode(value, UTF_8)` with `+` turned into `%20` (otp-java's `URIHelper`).
#[must_use]
pub(crate) fn url_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'*' | b'_' => {
                out.push(char::from(byte));
            }
            b' ' => out.push_str("%20"),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// `TOTPGenerator.getURI(issuer, account)`: the label is `issuer:account`, the query keeps the
/// iteration order of otp-java's `HashMap` for these keys.
#[must_use]
pub(crate) fn otp_auth_uri(
    secret: &str,
    issuer: &str,
    account: &str,
    period_seconds: i64,
) -> String {
    let issuer = url_encode(issuer);
    format!(
        "otpauth://totp/{issuer}:{}?period={period_seconds}&digits={PASSWORD_LENGTH}&secret={}&issuer={issuer}&algorithm=SHA1",
        url_encode(account),
        url_encode(secret),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_matches_commons_codec() {
        assert_eq!(base32_encode(b""), "");
        assert_eq!(base32_encode(b"f"), "MY======");
        assert_eq!(base32_encode(b"fooba"), "MZXW6YTB");
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI======");
        assert_eq!(base32_decode("MZXW6YTBOI======"), b"foobar");
        assert_eq!(base32_decode("mzxw6ytb"), b"fooba");
        assert_eq!(generate_secret(160).len(), 32);
        assert!(generate_secret(160).bytes().all(|b| ALPHABET.contains(&b)));
    }

    #[test]
    fn codes_match_rfc_6238_and_the_java_image() {
        // RFC 6238 appendix B, SHA1 key "12345678901234567890", 8 digits truncated to 6.
        let secret = base32_encode(b"12345678901234567890");
        assert_eq!(code_at_step(&secret, 59 / 30), "287082");
        assert_eq!(code_at_step(&secret, 1_111_111_109 / 30), "081804");
        assert_eq!(code_at_step(&secret, 2_000_000_000 / 30), "279037");
        // Accepted by the v3.25.2 image for a secret it generated (step 59867391).
        assert_eq!(
            code_at_step("2E7SPMJI3GPZ5PZR6XPBFFIJIT2AUIDT", 59_867_391),
            "707608"
        );
    }

    #[test]
    fn matching_checks_the_window_and_replays() {
        let secret = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        let now = 1_800_000_015;
        let step = now / 30;
        let at = |s: i64| code_at_step(secret, u64::try_from(s).unwrap());
        assert_eq!(
            find_matching_step(secret, &at(step), None, now, 30, 1),
            Some(step)
        );
        assert_eq!(
            find_matching_step(secret, &at(step + 1), None, now, 30, 1),
            Some(step + 1)
        );
        assert_eq!(
            find_matching_step(secret, &at(step - 1), None, now, 30, 1),
            Some(step - 1)
        );
        assert_eq!(
            find_matching_step(secret, &at(step + 2), None, now, 30, 1),
            None
        );
        assert_eq!(
            find_matching_step(secret, &at(step), Some(step), now, 30, 1),
            None
        );
        assert_eq!(
            find_matching_step(secret, &at(step + 1), Some(step), now, 30, 1),
            Some(step + 1)
        );
        assert_eq!(find_matching_step(secret, "12345", None, now, 30, 1), None);
        assert!(!is_six_digits("١٢٣٤٥٦"));
    }

    #[test]
    fn uris_match_otp_java() {
        let secret = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        // Printed by otp-java 2.2.0 `TOTPGenerator.getURI`.
        assert_eq!(
            otp_auth_uri(secret, "Awesome Testing", "client", 30),
            "otpauth://totp/Awesome%20Testing:client?period=30&digits=6&secret=ABCDEFGHIJKLMNOPQRSTUVWXYZ234567&issuer=Awesome%20Testing&algorithm=SHA1"
        );
        assert_eq!(
            otp_auth_uri(secret, "", "client", 30),
            "otpauth://totp/:client?period=30&digits=6&secret=ABCDEFGHIJKLMNOPQRSTUVWXYZ234567&issuer=&algorithm=SHA1"
        );
        assert_eq!(
            otp_auth_uri(secret, "A&B=C/D?é", "us er+x@y", 30),
            "otpauth://totp/A%26B%3DC%2FD%3F%C3%A9:us%20er%2Bx%40y?period=30&digits=6&secret=ABCDEFGHIJKLMNOPQRSTUVWXYZ234567&issuer=A%26B%3DC%2FD%3F%C3%A9&algorithm=SHA1"
        );
        assert_eq!(
            otp_auth_uri(secret, "Iss:uer", "acc:ount", 30),
            "otpauth://totp/Iss%3Auer:acc%3Aount?period=30&digits=6&secret=ABCDEFGHIJKLMNOPQRSTUVWXYZ234567&issuer=Iss%3Auer&algorithm=SHA1"
        );
        assert_eq!(
            otp_auth_uri(secret, "Awesome Testing", "user.name_x-y", 30),
            "otpauth://totp/Awesome%20Testing:user.name_x-y?period=30&digits=6&secret=ABCDEFGHIJKLMNOPQRSTUVWXYZ234567&issuer=Awesome%20Testing&algorithm=SHA1"
        );
    }

    #[test]
    fn base32_round_trips_every_length() {
        for length in 0..=12 {
            let bytes: Vec<u8> = (0..length)
                .map(|i| u8::try_from((i * 37 + 11) % 256).unwrap())
                .collect();
            let encoded = base32_encode(&bytes);
            assert_eq!(encoded.len() % 8, 0);
            assert_eq!(base32_decode(&encoded), bytes, "{length}");
        }
    }

    #[test]
    fn decoding_is_lenient() {
        assert_eq!(base32_decode("MZ XW-6Y\nTB"), b"fooba");
        assert_eq!(base32_decode("MY=garbage"), b"f");
        assert_eq!(base32_decode(""), b"");
        assert_eq!(base32_decode("M"), b"");
        assert_eq!(base32_decode("0189"), b"");
    }

    #[test]
    fn secrets_take_whole_bytes() {
        assert_eq!(generate_secret(80).len(), 16);
        assert_eq!(base32_decode(&generate_secret(160)).len(), 20);
        assert_eq!(generate_secret(7), "");
        // A negative size falls back to 20 bytes.
        assert_eq!(base32_decode(&generate_secret(-8)).len(), 20);
        assert_ne!(generate_secret(160), generate_secret(160));
    }

    #[test]
    fn six_digit_codes() {
        assert!(is_six_digits("000000"));
        assert!(!is_six_digits("00000"));
        assert!(!is_six_digits("0000000"));
        assert!(!is_six_digits("00000a"));
        assert!(!is_six_digits(""));
        assert_eq!(code_at_step("", 0).len(), 6);
        assert!(is_six_digits(&code_at_step("JBSWY3DPEHPK3PXP", u64::MAX)));
    }

    #[test]
    fn the_window_is_searched_outwards_and_bounded() {
        let secret = "JBSWY3DPEHPK3PXP";
        let now = 1_700_000_000;
        let step = now / 30;
        let at = |s: i64| code_at_step(secret, u64::try_from(s).unwrap());
        assert_eq!(
            find_matching_step(secret, &at(step - 3), None, now, 30, 3),
            Some(step - 3)
        );
        assert_eq!(
            find_matching_step(secret, &at(step + 3), None, now, 30, 3),
            Some(step + 3)
        );
        assert_eq!(
            find_matching_step(secret, &at(step - 4), None, now, 30, 3),
            None
        );
        // A negative window checks the current step only.
        assert_eq!(
            find_matching_step(secret, &at(step), None, now, 30, -5),
            Some(step)
        );
        assert_eq!(
            find_matching_step(secret, &at(step + 1), None, now, 30, -5),
            None
        );
        assert_eq!(find_matching_step(secret, &at(step), None, now, 0, 1), None);
        assert_eq!(
            find_matching_step(secret, &at(step), None, now, -30, 1),
            None
        );
        // Steps before the epoch never match.
        assert_eq!(find_matching_step(secret, &at(0), None, -1, 30, 1), Some(0));
        assert_eq!(find_matching_step(secret, &at(0), Some(0), -1, 30, 1), None);
        // An older accepted step does not block newer ones.
        assert_eq!(
            find_matching_step(secret, &at(step), Some(step - 1), now, 30, 1),
            Some(step)
        );
    }

    #[test]
    fn url_encoding_is_javas_with_percent_20() {
        assert_eq!(url_encode("a b+c*d~e"), "a%20b%2Bc*d%7Ee");
        assert_eq!(url_encode(""), "");
        assert_eq!(url_encode("😀"), "%F0%9F%98%80");
    }
}
