//! `VersionedMfaTextEncryptor`: the encryption of TOTP secrets at rest (also used for webhook
//! signing secrets in a later slice).
//!
//! - New values: `"v2:" + hex(iv || AES-256-GCM(plaintext) || tag)`, a random 16-byte IV, a
//!   128-bit tag, no associated data; the key is PBKDF2-HMAC-SHA256 of the password over the
//!   hex-decoded salt, 600 000 rounds, 256 bits (Spring Security 7.1
//!   `AesGcmBytesEncryptor.withPassword`).
//! - Values without the prefix are the retired `Encryptors.delux` format: the same layout with a
//!   PBKDF2-HMAC-SHA1 key of 1024 rounds. They are only ever decrypted.
//!
//! Deriving the current key takes a noticeable fraction of a second, so both keys are derived
//! once, on first use (the binary forces that at start-up, as Java builds the bean).

use std::sync::OnceLock;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::aes::Aes256;
use aes_gcm::{AesGcm, Nonce};
use rand::Rng as _;

/// AES-256-GCM with Spring's 16-byte IV.
type Cipher = AesGcm<Aes256, aes_gcm::aead::consts::U16>;

const PREFIX: &str = "v2:";
const IV_LENGTH: usize = 16;
const CURRENT_ROUNDS: u32 = 600_000;
const LEGACY_ROUNDS: u32 = 1024;

/// Why a stored value cannot be decrypted (Java throws; the request ends in a 500).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecryptError(pub String);

impl std::fmt::Display for DecryptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The encryptor of one start: the password and salt of `app.mfa.encryption-*`.
pub(crate) struct MfaEncryptor {
    password: String,
    salt: Vec<u8>,
    current: OnceLock<Cipher>,
    legacy: OnceLock<Cipher>,
}

impl std::fmt::Debug for MfaEncryptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MfaEncryptor")
    }
}

/// `HexFormat.parseHex`: an even number of hex digits.
pub(crate) fn parse_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err(format!(
            "string length not even: {}",
            text.encode_utf16().count()
        ));
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    text.as_bytes()
        .chunks(2)
        .map(|pair| match (digit(pair[0]), digit(pair[1])) {
            (Some(high), Some(low)) => Ok(high << 4 | low),
            _ => Err(format!(
                "not a hexadecimal digit: \"{}\"",
                char::from(if digit(pair[0]).is_none() {
                    pair[0]
                } else {
                    pair[1]
                })
            )),
        })
        .collect()
}

fn cipher(key: &[u8; 32]) -> Cipher {
    Cipher::new(key.into())
}

impl MfaEncryptor {
    /// Fails like the Java constructor when the salt is not hexadecimal.
    pub(crate) fn new(password: &str, salt: &str) -> Result<Self, String> {
        Ok(MfaEncryptor {
            password: password.to_owned(),
            salt: parse_hex(salt)?,
            current: OnceLock::new(),
            legacy: OnceLock::new(),
        })
    }

    fn current(&self) -> &Cipher {
        self.current.get_or_init(|| {
            let mut key = [0u8; 32];
            // PBEKeySpec takes the password as chars; PBKDF2 encodes them as UTF-8.
            pbkdf2::pbkdf2_hmac::<sha2::Sha256>(
                self.password.as_bytes(),
                &self.salt,
                CURRENT_ROUNDS,
                &mut key,
            );
            cipher(&key)
        })
    }

    fn legacy(&self) -> &Cipher {
        self.legacy.get_or_init(|| {
            let mut key = [0u8; 32];
            pbkdf2::pbkdf2_hmac::<sha1::Sha1>(
                self.password.as_bytes(),
                &self.salt,
                LEGACY_ROUNDS,
                &mut key,
            );
            cipher(&key)
        })
    }

    /// Derives both keys now (the start-up cost Java pays when it creates the bean).
    pub(crate) fn warm_up(&self) {
        let _ = self.current();
        let _ = self.legacy();
    }

    /// `encrypt`: always the current format.
    #[must_use]
    pub(crate) fn encrypt(&self, text: &str) -> String {
        let mut iv = [0u8; IV_LENGTH];
        rand::rng().fill_bytes(&mut iv);
        let sealed = self
            .current()
            .encrypt(&Nonce::from(iv), text.as_bytes())
            .expect("AES-GCM encryption of a short text");
        let mut out = String::with_capacity(PREFIX.len() + 2 * (IV_LENGTH + sealed.len()));
        out.push_str(PREFIX);
        out.push_str(&crate::ratelimit::hex(&iv));
        out.push_str(&crate::ratelimit::hex(&sealed));
        out
    }

    /// `decrypt`: the current format with the `v2:` prefix, else the retired one.
    pub(crate) fn decrypt(&self, text: &str) -> Result<String, DecryptError> {
        let (cipher, hex) = match text.strip_prefix(PREFIX) {
            Some(rest) => (self.current(), rest),
            None => (self.legacy(), text),
        };
        let bytes = parse_hex(hex).map_err(DecryptError)?;
        if bytes.len() < IV_LENGTH {
            return Err(DecryptError("Unable to decrypt".into()));
        }
        let (iv, sealed) = bytes.split_at(IV_LENGTH);
        let iv: [u8; IV_LENGTH] = iv.try_into().expect("16 bytes");
        let plain = cipher
            .decrypt(&Nonce::from(iv), sealed)
            .map_err(|_| DecryptError("Unable to decrypt".into()))?;
        String::from_utf8(plain).map_err(|_| DecryptError("Unable to decrypt".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &str = "local-development-mfa-key-change-me";
    const SALT: &str = "8f9c82cf1d4a63b107a82fc60e0c27ab";
    const SECRET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

    #[test]
    fn decrypts_values_written_by_java() {
        let encryptor = MfaEncryptor::new(PASSWORD, SALT).unwrap();
        // Spring Security 7.1.2 `AesGcmBytesEncryptor.withPassword(...)`, hex, "v2:" prefix.
        let current = "v2:1476f354af3066a03f90c82b94fcda5141a2abc7663b83cc6bf88d2a2d2a496d2262355bbdbc4b6100032186211899f0b2e43a269d89dda61339e90df38d5e07";
        assert_eq!(encryptor.decrypt(current).unwrap(), SECRET);
        // The retired format: `Encryptors.delux(password, salt).encrypt(...)`.
        let delux = "f6d1b2520f751ecd1b114d6aef640126ee106cb81acf6ab6f8a2a80272e6ea6de85e3efb311c702412a8d091df73594554f1e1675a25619a6204386300e9667b";
        assert_eq!(encryptor.decrypt(delux).unwrap(), SECRET);
        // The Java backend's own legacy decryptor key (PBKDF2WithHmacSHA1, 1024 rounds).
        let legacy = "217cdedf11cd7ad5fccf2c4300d99f28e4d693b36993cadf69b1b1499938a5769d326f0e578437ce1eba48009d796503388427a1be65e9eb2a7a9ec85ebfe418";
        assert_eq!(encryptor.decrypt(legacy).unwrap(), SECRET);
        // A secret stored by the v3.25.2 image (`mfa_credential.secret_ciphertext`).
        let stored = "v2:3d45dbf4e976b0efdbced5c1704f853a11870840c2199993cc6b0e72bc2b3611d76ac4c46fa718ea87a53e5efd45cb7676be039119183d37ee8e730142e9f82c";
        assert_eq!(
            encryptor.decrypt(stored).unwrap(),
            "2E7SPMJI3GPZ5PZR6XPBFFIJIT2AUIDT"
        );
        // Another password (non-ASCII) and salt; a non-ASCII plaintext.
        let other =
            MfaEncryptor::new("another-password-ążś", "00112233445566778899aabbccddeeff").unwrap();
        let value =
            "v2:7bfb8d1809fb7cd50e162aee9ca7686c8d8bbbefeddc6b757179b47f78cbf2b01492d89700aa752630";
        assert_eq!(other.decrypt(value).unwrap(), "é secret");
        assert!(other.decrypt(current).is_err());
    }

    #[test]
    fn new_values_have_the_java_layout() {
        let encryptor = MfaEncryptor::new(PASSWORD, SALT).unwrap();
        let value = encryptor.encrypt(SECRET);
        assert!(value.starts_with("v2:"));
        assert_eq!(value.len(), 131);
        assert_ne!(value, encryptor.encrypt(SECRET));
        assert_eq!(encryptor.decrypt(&value).unwrap(), SECRET);
        assert!(encryptor.decrypt("v2:zz").is_err());
        assert!(encryptor.decrypt("v2:00").is_err());
        assert!(MfaEncryptor::new(PASSWORD, "abc").is_err());
        assert!(MfaEncryptor::new(PASSWORD, "zz").is_err());
    }

    #[test]
    fn hex_errors_name_the_bad_input() {
        assert_eq!(parse_hex("").unwrap(), b"");
        assert_eq!(parse_hex("0aFf").unwrap(), [10, 255]);
        assert_eq!(parse_hex("abc").unwrap_err(), "string length not even: 3");
        assert_eq!(
            parse_hex("0g").unwrap_err(),
            "not a hexadecimal digit: \"g\""
        );
        assert_eq!(
            parse_hex("x0").unwrap_err(),
            "not a hexadecimal digit: \"x\""
        );
    }

    #[test]
    fn tampered_or_short_values_do_not_decrypt() {
        let encryptor = MfaEncryptor::new(PASSWORD, SALT).unwrap();
        let value = encryptor.encrypt("");
        assert_eq!(encryptor.decrypt(&value).unwrap(), "");
        let unicode = encryptor.encrypt("zażółć 😀");
        assert_eq!(encryptor.decrypt(&unicode).unwrap(), "zażółć 😀");
        let mut tampered = value.clone().into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'0' { b'1' } else { b'0' };
        let tampered = String::from_utf8(tampered).unwrap();
        assert_eq!(
            encryptor.decrypt(&tampered),
            Err(DecryptError("Unable to decrypt".into()))
        );
        assert_eq!(
            encryptor.decrypt(&format!("v2:{}", "00".repeat(15))),
            Err(DecryptError("Unable to decrypt".into()))
        );
        // Without the prefix the value is read as the retired format and fails.
        assert!(encryptor.decrypt(&value[3..]).is_err());
        assert_eq!(DecryptError("x".into()).to_string(), "x");
        assert_eq!(format!("{encryptor:?}"), "MfaEncryptor");
    }

    #[test]
    fn keys_depend_on_password_and_salt() {
        let one = MfaEncryptor::new("p", "00").unwrap();
        let other_salt = MfaEncryptor::new("p", "01").unwrap();
        let value = one.encrypt("x");
        assert!(other_salt.decrypt(&value).is_err());
        one.warm_up();
        assert_eq!(one.decrypt(&value).unwrap(), "x");
    }
}
