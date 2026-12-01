//! `RecoveryCodeService`: one-time codes of 20 characters from an alphabet without look-alikes,
//! shown as five groups of four. The first 8 characters are a plain selector, the other 12 are
//! stored as a BCrypt(12) verifier.

use rand::RngExt;

const ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub(crate) const RAW_LENGTH: usize = 20;
pub(crate) const SELECTOR_LENGTH: usize = 8;

/// A new code without separators.
#[must_use]
pub(crate) fn generate_compact() -> String {
    let mut random = rand::rng();
    (0..RAW_LENGTH)
        .map(|_| char::from(ALPHABET[random.random_range(0..ALPHABET.len())]))
        .collect()
}

/// `XXXX-XXXX-XXXX-XXXX-XXXX`.
#[must_use]
pub(crate) fn format(compact: &str) -> String {
    compact
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

/// `normalize`: `-` and spaces removed, upper case (`Locale.ROOT`).
#[must_use]
pub(crate) fn normalize(submitted: &str) -> String {
    submitted.replace(['-', ' '], "").to_uppercase()
}

/// The selector and verifier of a submitted code, when it has the right length (Java's
/// `String.length()`, UTF-16 units).
#[must_use]
pub(crate) fn split(submitted: &str) -> Option<(String, String)> {
    let compact = normalize(submitted);
    let units: Vec<u16> = compact.encode_utf16().collect();
    if units.len() != RAW_LENGTH {
        return None;
    }
    let selector = String::from_utf16_lossy(&units[..SELECTOR_LENGTH]);
    let verifier = String::from_utf16_lossy(&units[SELECTOR_LENGTH..]);
    Some((selector, verifier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_have_the_java_shape() {
        let code = generate_compact();
        assert_eq!(code.len(), RAW_LENGTH);
        assert!(code.bytes().all(|b| ALPHABET.contains(&b)));
        let shown = format(&code);
        assert_eq!(shown.len(), 24);
        assert_eq!(shown.matches('-').count(), 4);
        assert_eq!(
            split(&shown.to_lowercase()),
            Some((code[..8].to_owned(), code[8..].to_owned()))
        );
        assert_eq!(
            split(" pxlm-2xa4 zt2m-k4un-7urx "),
            Some(("PXLM2XA4".into(), "ZT2MK4UN7URX".into()))
        );
        assert_eq!(split("PXLM-2XA4"), None);
        assert_eq!(split("123456"), None);
    }

    #[test]
    fn formatting_groups_by_four() {
        assert_eq!(format("ABCDEFGHJKLMNPQRSTUV"), "ABCD-EFGH-JKLM-NPQR-STUV");
        assert_eq!(format("ABCDE"), "ABCD-E");
        assert_eq!(format(""), "");
        assert_ne!(generate_compact(), generate_compact());
    }

    #[test]
    fn normalisation_removes_dashes_and_spaces_only() {
        assert_eq!(normalize("ab-cd ef"), "ABCDEF");
        assert_eq!(normalize("a_b\tc"), "A_B\tC");
        assert_eq!(normalize("ß"), "SS");
    }

    #[test]
    fn lengths_count_utf16_units() {
        assert!(split(&"A".repeat(21)).is_none());
        assert!(split(&"A".repeat(19)).is_none());
        // Ten emoji are twenty UTF-16 units.
        let (selector, verifier) = split(&"😀".repeat(10)).unwrap();
        assert_eq!(selector, "😀".repeat(4));
        assert_eq!(verifier, "😀".repeat(6));
        // Upper-casing can change the length.
        assert_eq!(
            split(&format!("{}ß", "A".repeat(18))).map(|(s, _)| s),
            Some("AAAAAAAA".into())
        );
    }
}
