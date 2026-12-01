//! Access tokens (`JwtTokenProvider`): RS256 JWTs signed with the key from
//! `security.jwt.token.signing-key` (base64 PKCS#8 DER, PEM lines stripped, MIME base64) or an
//! ephemeral 2048-bit key per start, the RFC 7638 thumbprint as `kid`, and the JWK set served
//! at `/internal/v1/jwks.json`.
//!
//! Tokens are byte-compatible with jjwt's: header `{"kid":..,"alg":"RS256"}`, claims in builder
//! order `sub`, `auth` (`[{"authority":"ROLE_X"}]`), `ver`, `iat`, `exp`, compact JSON.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rsa::pkcs1v15::{Signature, SigningKey, VerifyingKey};
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::{SignatureEncoding, Signer, Verifier};
use rsa::traits::PublicKeyParts;
use rsa::{PrivateKey as RsaPrivateKey, PublicKey as RsaPublicKey};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::JwtConfig;
use crate::security::Role;

/// `JwtTokenProvider.MINIMUM_KEY_BITS`.
pub(crate) const MINIMUM_KEY_BITS: usize = 2048;

/// The signing key pair and its key id.
#[derive(Clone)]
pub struct JwtKeys {
    signing: SigningKey<Sha256>,
    verifying: VerifyingKey<Sha256>,
    public: RsaPublicKey,
    kid: String,
    validity_millis: u64,
}

impl std::fmt::Debug for JwtKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwtKeys")
            .field("kid", &self.kid)
            .finish_non_exhaustive()
    }
}

/// The claims the backend reads from a verified token.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Claims {
    /// `sub`: `None` when absent, `Some(Err(()))` when present but not a string (jjwt then fails
    /// with `RequiredTypeException`, which ends in the filter's 500).
    pub subject: Option<Result<String, ()>>,
    /// `ver` as Java's `Number.intValue()`, 0 when absent or not a number.
    pub version: i32,
}

/// Java's `BigInteger.toByteArray` without the sign byte, base64url without padding.
fn base64_url(value: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(value)
}

/// RFC 7638 thumbprint: SHA-256 over `{"e":..,"kty":"RSA","n":..}`, base64url.
#[must_use]
pub(crate) fn thumbprint(key: &RsaPublicKey) -> String {
    let canonical = format!(
        "{{\"e\":\"{}\",\"kty\":\"RSA\",\"n\":\"{}\"}}",
        base64_url(&key.e_bytes()),
        base64_url(&key.n_bytes())
    );
    URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()))
}

/// `Base64.getMimeDecoder()`: characters outside the alphabet (line breaks and anything else) are
/// ignored, decoding stops at the first `=`.
fn mime_decode(text: &str) -> Option<Vec<u8>> {
    let mut clean: String = text
        .chars()
        .take_while(|c| *c != '=')
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/')
        .collect();
    match clean.len() % 4 {
        0 => {}
        1 => return None,
        _ => {
            while !clean.len().is_multiple_of(4) {
                clean.push('=');
            }
        }
    }
    STANDARD.decode(clean).ok()
}

/// `JwtTokenProvider.parsePrivateKey`.
fn parse_private_key(text: &str) -> Result<RsaPrivateKey, String> {
    let stripped = text
        .replace("-----BEGIN PRIVATE KEY-----", "")
        .replace("-----END PRIVATE KEY-----", "");
    let invalid = || "JWT signing key must be a base64 PKCS#8 RSA private key".to_owned();
    let der = mime_decode(&stripped).ok_or_else(invalid)?;
    RsaPrivateKey::from_pkcs8_der(&der).map_err(|_| invalid())
}

impl JwtKeys {
    /// `JwtTokenProvider.init`: the configured key, or an ephemeral one when it is blank and a
    /// configured key is not required.
    pub fn from_config(config: &JwtConfig) -> Result<Self, String> {
        let key = if config.signing_key.trim().is_empty() {
            if config.require_secure_key {
                return Err("JWT signing key must be configured".into());
            }
            tracing::warn!(
                "No JWT signing key configured; using an ephemeral RSA key that changes on every restart"
            );
            RsaPrivateKey::new(&mut rand::rng(), MINIMUM_KEY_BITS)
                .map_err(|error| format!("RSA is unavailable: {error}"))?
        } else {
            parse_private_key(config.signing_key.trim())?
        };
        if usize::try_from(key.n().bit_width()).unwrap_or(0) < MINIMUM_KEY_BITS {
            return Err("JWT signing key must be an RSA key of at least 2048 bits".into());
        }
        let validity_millis = u64::try_from(config.expire_length.as_millis()).unwrap_or(u64::MAX);
        Ok(Self::from_key(key, validity_millis))
    }

    #[must_use]
    pub(crate) fn from_key(key: RsaPrivateKey, validity_millis: u64) -> Self {
        let public = key.to_public_key();
        JwtKeys {
            kid: thumbprint(&public),
            verifying: VerifyingKey::new(public.clone()),
            signing: SigningKey::new(key),
            public,
            validity_millis,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn kid(&self) -> &str {
        &self.kid
    }

    /// `createToken(username, roles, tokenVersion)`, issued now.
    #[must_use]
    pub(crate) fn create_token(
        &self,
        username: &str,
        roles: &[Role],
        token_version: i32,
    ) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        self.create_token_at(username, roles, token_version, now)
    }

    /// The token as jjwt builds it at `now_millis`.
    #[must_use]
    pub(crate) fn create_token_at(
        &self,
        username: &str,
        roles: &[Role],
        token_version: i32,
        now_millis: u64,
    ) -> String {
        #[derive(Serialize)]
        struct Header<'a> {
            kid: &'a str,
            alg: &'static str,
        }
        #[derive(Serialize)]
        struct Authority {
            authority: &'static str,
        }
        #[derive(Serialize)]
        struct Payload<'a> {
            sub: &'a str,
            auth: Vec<Authority>,
            ver: i32,
            iat: u64,
            exp: u64,
        }
        let header = crate::json::to_bytes(&Header {
            kid: &self.kid,
            alg: "RS256",
        });
        let payload = crate::json::to_bytes(&Payload {
            sub: username,
            auth: roles
                .iter()
                .map(|role| Authority {
                    authority: role.authority(),
                })
                .collect(),
            ver: token_version,
            iat: now_millis / 1000,
            exp: now_millis.saturating_add(self.validity_millis) / 1000,
        });
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header),
            URL_SAFE_NO_PAD.encode(payload)
        );
        let signature = self.signing.sign(signing_input.as_bytes());
        format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        )
    }

    /// jjwt's `parseSignedClaims` with this public key at the current time: `None` for anything
    /// jjwt rejects (malformed, unsigned, bad signature, not a claims payload, expired, not yet
    /// valid).
    #[must_use]
    pub(crate) fn verify(&self, token: &str) -> Option<Claims> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i128::try_from(d.as_millis()).unwrap_or(i128::MAX));
        self.verify_at(token, now)
    }

    #[must_use]
    pub(crate) fn verify_at(&self, token: &str, now_millis: i128) -> Option<Claims> {
        let mut parts = token.split('.');
        let (header, payload, signature) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || header.is_empty() || signature.is_empty() {
            return None;
        }
        let header: Value = serde_json::from_slice(&decode_part(header)?).ok()?;
        let header = header.as_object()?;
        if header.contains_key("enc") || header.get("alg").and_then(Value::as_str) != Some("RS256")
        {
            // RS384/RS512/PS* signed with this key would pass in jjwt; no issuer uses them.
            return None;
        }
        if header
            .get("b64")
            .is_some_and(|b64| b64 != &Value::Bool(true))
        {
            return None;
        }
        let signature = Signature::try_from(decode_part(signature)?.as_slice()).ok()?;
        let signing_input = &token[..token.rfind('.')?];
        self.verifying
            .verify(signing_input.as_bytes(), &signature)
            .ok()?;
        let claims: Value = serde_json::from_slice(&decode_part(payload)?).ok()?;
        let claims = claims.as_object()?;
        if let Some(exp) = claims.get("exp") {
            let exp = date_millis(exp)?;
            if now_millis > exp {
                return None;
            }
        }
        if let Some(nbf) = claims.get("nbf") {
            let nbf = date_millis(nbf)?;
            if now_millis < nbf {
                return None;
            }
        }
        let subject = match claims.get("sub") {
            None | Some(Value::Null) => None,
            Some(Value::String(sub)) => Some(Ok(sub.clone())),
            Some(_) => Some(Err(())),
        };
        let version = claims.get("ver").map_or(0, java_int_value);
        Some(Claims { subject, version })
    }

    /// `jwks()`: `{"keys":[{"kty","use","alg","kid","n","e"}]}`.
    #[must_use]
    pub(crate) fn jwks(&self) -> Value {
        let mut jwk = serde_json::Map::new();
        jwk.insert("kty".into(), "RSA".into());
        jwk.insert("use".into(), "sig".into());
        jwk.insert("alg".into(), "RS256".into());
        jwk.insert("kid".into(), self.kid.clone().into());
        jwk.insert("n".into(), base64_url(&self.public.n_bytes()).into());
        jwk.insert("e".into(), base64_url(&self.public.e_bytes()).into());
        let mut keys = serde_json::Map::new();
        keys.insert("keys".into(), Value::Array(vec![Value::Object(jwk)]));
        Value::Object(keys)
    }
}

/// jjwt's base64url decoder: the URL alphabet, padding tolerated.
fn decode_part(part: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok()
}

/// A `NumericDate` claim in milliseconds (seconds, possibly fractional, as jjwt reads it).
fn date_millis(value: &Value) -> Option<i128> {
    let number = value.as_number()?;
    if let Some(seconds) = number.as_i64() {
        return Some(i128::from(seconds) * 1000);
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a date in milliseconds fits easily"
    )]
    number.as_f64().map(|seconds| (seconds * 1000.0) as i128)
}

/// Java's `Number.intValue()` for a JSON number; 0 for anything else.
fn java_int_value(value: &Value) -> i32 {
    let Some(number) = value.as_number() else {
        return 0;
    };
    if let Some(integer) = number.as_i64() {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Long.intValue keeps the low 32 bits"
        )]
        return integer as i32;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Double.intValue rounds towards zero and saturates, like `as`"
    )]
    number.as_f64().map_or(0, |float| float as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> JwtKeys {
        let key = RsaPrivateKey::new(&mut rand::rng(), 2048).unwrap();
        JwtKeys::from_key(key, 3_600_000)
    }

    #[test]
    fn tokens_round_trip_and_expire() {
        let keys = keys();
        let token = keys.create_token_at("client", &[Role::Client], 3, 1_000_000_000_500);
        let mut parts = token.split('.');
        let header = String::from_utf8(decode_part(parts.next().unwrap()).unwrap()).unwrap();
        assert_eq!(
            header,
            format!("{{\"kid\":\"{}\",\"alg\":\"RS256\"}}", keys.kid())
        );
        let payload = String::from_utf8(decode_part(parts.next().unwrap()).unwrap()).unwrap();
        assert_eq!(
            payload,
            r#"{"sub":"client","auth":[{"authority":"ROLE_CLIENT"}],"ver":3,"iat":1000000000,"exp":1000003600}"#
        );
        let claims = keys.verify_at(&token, 1_000_003_600_000).unwrap();
        assert_eq!(claims.subject, Some(Ok("client".into())));
        assert_eq!(claims.version, 3);
        assert!(keys.verify_at(&token, 1_000_003_600_001).is_none());
        assert!(keys.verify(&format!("{token}x")).is_none());
        assert!(keys.verify("").is_none());
        assert!(keys.verify("a.b").is_none());
        assert!(self::keys().verify_at(&token, 0).is_none());
    }

    #[test]
    fn versions_read_like_java_numbers() {
        assert_eq!(java_int_value(&serde_json::json!(7)), 7);
        assert_eq!(java_int_value(&serde_json::json!(1.9)), 1);
        assert_eq!(java_int_value(&serde_json::json!("7")), 0);
        assert_eq!(java_int_value(&serde_json::json!(4_294_967_297_i64)), 1);
    }

    fn config(key: &str, require: bool) -> JwtConfig {
        let mut config = crate::config::Config::from_vars(
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into(),
        )
        .unwrap()
        .jwt;
        config.signing_key = key.into();
        config.require_secure_key = require;
        config
    }

    fn pkcs8_base64(bits: usize) -> String {
        use rsa::pkcs8::EncodePrivateKey;
        let key = RsaPrivateKey::new(&mut rand::rng(), bits).unwrap();
        STANDARD.encode(key.to_pkcs8_der().unwrap().as_bytes())
    }

    #[test]
    fn signing_keys_load_like_java() {
        let encoded = pkcs8_base64(2048);
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            encoded
                .as_bytes()
                .chunks(64)
                .map(|line| std::str::from_utf8(line).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let plain = JwtKeys::from_config(&config(&encoded, true)).unwrap();
        let wrapped = JwtKeys::from_config(&config(&pem, true)).unwrap();
        assert_eq!(plain.kid(), wrapped.kid());
        assert_eq!(plain.kid().len(), 43);
        assert_eq!(
            JwtKeys::from_config(&config(&pkcs8_base64(1024), false)).unwrap_err(),
            "JWT signing key must be an RSA key of at least 2048 bits"
        );
        assert_eq!(
            JwtKeys::from_config(&config("bm90IGEga2V5", false)).unwrap_err(),
            "JWT signing key must be a base64 PKCS#8 RSA private key"
        );
        assert_eq!(
            JwtKeys::from_config(&config("  ", true)).unwrap_err(),
            "JWT signing key must be configured"
        );
        assert!(JwtKeys::from_config(&config("", false)).is_ok());
    }

    #[test]
    fn mime_base64_ignores_line_breaks() {
        assert_eq!(mime_decode("aGVs\nbG8=").unwrap(), b"hello");
        assert_eq!(mime_decode("aGVsbG8").unwrap(), b"hello");
        assert!(parse_private_key("not a key").is_err());
    }
    /// A token with this header and payload, signed with `keys`.
    fn signed(keys: &JwtKeys, header: &str, payload: &str) -> String {
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header),
            URL_SAFE_NO_PAD.encode(payload)
        );
        let signature = keys.signing.sign(input.as_bytes());
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
    }

    #[test]
    fn tokens_signed_with_other_algorithms_or_headers_are_rejected() {
        let keys = keys();
        let payload = r#"{"sub":"a","ver":0}"#;
        assert!(
            keys.verify_at(&signed(&keys, r#"{"alg":"RS256"}"#, payload), 0)
                .is_some()
        );
        for header in [
            r#"{"alg":"none"}"#,
            r#"{"alg":"HS256"}"#,
            r#"{"alg":"rs256"}"#,
            r"{}",
            r#"{"alg":"RS256","enc":"A128GCM"}"#,
            r#"{"alg":"RS256","b64":false}"#,
            r#"{"alg":"RS256","b64":"true"}"#,
            r#"["RS256"]"#,
            "not json",
        ] {
            assert!(
                keys.verify_at(&signed(&keys, header, payload), 0).is_none(),
                "{header}"
            );
        }
        assert!(
            keys.verify_at(&signed(&keys, r#"{"alg":"RS256","b64":true}"#, payload), 0)
                .is_some()
        );
    }

    #[test]
    fn unsigned_and_malformed_tokens_are_rejected() {
        let keys = keys();
        let token = keys.create_token_at("a", &[], 0, 0);
        let (input, _) = token.rsplit_once('.').unwrap();
        assert!(keys.verify_at(&format!("{input}."), 0).is_none());
        assert!(keys.verify_at(&format!("{token}.x"), 0).is_none());
        assert!(
            keys.verify_at(&format!(".{}", &token[token.find('.').unwrap() + 1..]), 0)
                .is_none()
        );
        assert!(keys.verify_at("a.b.c", 0).is_none());
        assert!(keys.verify_at("!!.??.**", 0).is_none());
        // A payload that is not an object.
        assert!(
            keys.verify_at(&signed(&keys, r#"{"alg":"RS256"}"#, "[1]"), 0)
                .is_none()
        );
        assert!(
            keys.verify_at(&signed(&keys, r#"{"alg":"RS256"}"#, "x"), 0)
                .is_none()
        );
    }

    #[test]
    fn padded_parts_are_tolerated() {
        let keys = keys();
        let token = keys.create_token_at("a", &[], 0, 0);
        let parts: Vec<&str> = token.split('.').collect();
        let padded = format!("{}==.{}.{}", parts[0], parts[1], parts[2]);
        // The signature covers the padded input, so it no longer verifies.
        assert!(keys.verify_at(&padded, 0).is_none());
        assert_eq!(decode_part("YQ=="), Some(b"a".to_vec()));
        assert_eq!(decode_part("YQ"), Some(b"a".to_vec()));
        assert_eq!(decode_part("Y+=="), None);
    }

    #[test]
    fn expiry_and_not_before_are_checked_in_milliseconds() {
        let keys = keys();
        let header = r#"{"alg":"RS256"}"#;
        let token = signed(&keys, header, r#"{"sub":"a","nbf":100}"#);
        assert!(keys.verify_at(&token, 99_999).is_none());
        assert!(keys.verify_at(&token, 100_000).is_some());
        let token = signed(&keys, header, r#"{"sub":"a","exp":100.5}"#);
        assert!(keys.verify_at(&token, 100_500).is_some());
        assert!(keys.verify_at(&token, 100_501).is_none());
        for bad in [r#"{"exp":"100"}"#, r#"{"nbf":null}"#, r#"{"exp":true}"#] {
            assert!(
                keys.verify_at(&signed(&keys, header, bad), 0).is_none(),
                "{bad}"
            );
        }
        // No exp: never expires.
        let token = signed(&keys, header, r#"{"sub":"a"}"#);
        assert!(keys.verify_at(&token, i128::from(i64::MAX)).is_some());
    }

    #[test]
    fn subjects_and_versions_are_read_leniently() {
        let keys = keys();
        let claims = |payload: &str| {
            keys.verify_at(&signed(&keys, r#"{"alg":"RS256"}"#, payload), 0)
                .unwrap()
        };
        assert_eq!(
            claims("{}"),
            Claims {
                subject: None,
                version: 0
            }
        );
        assert_eq!(claims(r#"{"sub":null}"#).subject, None);
        assert_eq!(claims(r#"{"sub":5}"#).subject, Some(Err(())));
        assert_eq!(claims(r#"{"sub":"żółw"}"#).subject, Some(Ok("żółw".into())));
        assert_eq!(claims(r#"{"ver":-2}"#).version, -2);
        assert_eq!(claims(r#"{"ver":1e10}"#).version, i32::MAX);
        assert_eq!(claims(r#"{"ver":[1]}"#).version, 0);
    }

    #[test]
    fn roles_are_written_in_order_and_expiry_saturates() {
        let keys = JwtKeys::from_key(
            RsaPrivateKey::new(&mut rand::rng(), 2048).unwrap(),
            u64::MAX,
        );
        let token = keys.create_token_at("u", &[Role::Admin, Role::Warehouse], 1, 5_999);
        let payload = token.split('.').nth(1).unwrap();
        let payload = String::from_utf8(decode_part(payload).unwrap()).unwrap();
        assert_eq!(
            payload,
            format!(
                r#"{{"sub":"u","auth":[{{"authority":"ROLE_ADMIN"}},{{"authority":"ROLE_WAREHOUSE"}}],"ver":1,"iat":5,"exp":{}}}"#,
                u64::MAX / 1000
            )
        );
    }

    #[test]
    fn the_jwk_set_publishes_the_public_key() {
        let keys = keys();
        let jwks = keys.jwks();
        let jwk = &jwks["keys"][0];
        let names: Vec<&str> = jwk
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(names, ["kty", "use", "alg", "kid", "n", "e"]);
        assert_eq!(jwk["kid"], keys.kid());
        assert_eq!(jwk["e"], "AQAB");
        assert_eq!(jwks["keys"].as_array().unwrap().len(), 1);
        assert_eq!(thumbprint(&keys.public), keys.kid());
        assert!(format!("{keys:?}").contains(keys.kid()));
    }

    #[test]
    fn mime_decoding_stops_at_padding_and_skips_noise() {
        assert_eq!(mime_decode("aG Vs*bG8").unwrap(), b"hello");
        assert_eq!(mime_decode("YQ==garbage").unwrap(), b"a");
        assert_eq!(mime_decode("").unwrap(), b"");
        assert!(mime_decode("a").is_none());
        assert!(mime_decode("abcde").is_none());
    }
}
