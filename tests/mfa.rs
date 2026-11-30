//! Slice 3 end to end, in process: TOTP enrolment, the sign-in challenge with a recovery code,
//! failed attempts committed before the 401, replay protection, disabling, and password reset
//! with its email events. The parity harness (`scripts/parity/cases/20-mfa-reset-email.json`)
//! checks the same paths byte for byte against the Java image.

mod common;

use common::{json_field, request, seeded_app, send_json};
use hmac::{Hmac, Mac};

/// RFC 6238 with the Base32 secret the backend returns.
fn totp(secret: &str, step: u64) -> String {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut key = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for byte in secret.bytes() {
        let value = alphabet.iter().position(|c| *c == byte).unwrap() as u64;
        buffer = buffer << 5 | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            key.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    let mut mac = <Hmac<sha1::Sha1> as Mac>::new_from_slice(&key).unwrap();
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = usize::from(hash[19] & 15);
    let value = u32::from_be_bytes([
        hash[offset] & 0x7f,
        hash[offset + 1],
        hash[offset + 2],
        hash[offset + 3],
    ]);
    format!("{:06}", value % 1_000_000)
}

fn step() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 30
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

#[tokio::test]
async fn enrolment_challenge_attempts_and_disable() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let signin = send_json(
        &app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client2","password":"client2"}"#,
    )
    .await;
    let token = json_field(&signin, "token");
    let setup = send_json(&app, "POST", "/api/v1/users/2fa/setup", Some(&token), "").await;
    assert_eq!(setup.status, 200, "{}", setup.text());
    let secret = json_field(&setup, "secret");
    assert_eq!(secret.len(), 32);
    assert!(json_field(&setup, "otpAuthUri").starts_with(&format!(
        "otpauth://totp/Awesome%20Testing:client2?period=30&digits=6&secret={secret}&"
    )));
    assert!(json_field(&setup, "qrCodeDataUri").starts_with("data:image/png;base64,iVBORw0KGgo"));

    let now = step();
    let confirm = send_json(
        &app,
        "POST",
        "/api/v1/users/2fa/confirm",
        Some(&token),
        &format!(r#"{{"code":"{}"}}"#, totp(&secret, now)),
    )
    .await;
    assert_eq!(confirm.status, 200, "{}", confirm.text());
    let codes: serde_json::Value = serde_json::from_slice(&confirm.body).unwrap();
    let codes: Vec<String> = codes["recoveryCodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(codes.len(), 8);
    // The confirmation step cannot be used again.
    let replay = send_json(
        &app,
        "POST",
        "/api/v1/users/2fa/recovery-codes",
        Some(&token),
        &format!(
            r#"{{"password":"client2","code":"{}"}}"#,
            totp(&secret, now)
        ),
    )
    .await;
    assert_eq!(replay.status, 401);

    // Five wrong codes consume the challenge; each failure is committed.
    let challenge = send_json(
        &app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client2","password":"client2"}"#,
    )
    .await;
    assert!(challenge.text().contains("\"mfaRequired\" : true"));
    let challenge_token = json_field(&challenge, "challengeToken");
    for _ in 0..5 {
        let wrong = send_json(
            &app,
            "POST",
            "/api/v1/users/signin/2fa",
            None,
            &format!(r#"{{"challengeToken":"{challenge_token}","code":"wrong-code"}}"#),
        )
        .await;
        assert_eq!(
            wrong.text(),
            "{\n  \"message\" : \"Invalid authenticator or recovery code\"\n}"
        );
    }
    let consumed = send_json(
        &app,
        "POST",
        "/api/v1/users/signin/2fa",
        None,
        &format!(
            r#"{{"challengeToken":"{challenge_token}","code":"{}"}}"#,
            codes[0]
        ),
    )
    .await;
    assert_eq!(
        consumed.text(),
        "{\n  \"message\" : \"Invalid or expired MFA challenge\"\n}"
    );

    // A recovery code completes a new challenge once.
    let challenge = send_json(
        &app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client2","password":"client2"}"#,
    )
    .await;
    let challenge_token = json_field(&challenge, "challengeToken");
    let done = send_json(
        &app,
        "POST",
        "/api/v1/users/signin/2fa",
        None,
        &format!(
            r#"{{"challengeToken":"{challenge_token}","code":"{}"}}"#,
            codes[0].to_lowercase()
        ),
    )
    .await;
    assert_eq!(done.status, 200, "{}", done.text());
    let token = json_field(&done, "token");
    let status = request(
        &app,
        "GET",
        "/api/v1/users/2fa/status",
        &[("authorization", &bearer(&token))],
    )
    .await;
    assert_eq!(
        status.text(),
        "{\n  \"enabled\" : true,\n  \"unusedRecoveryCodes\" : 7\n}"
    );

    let disable = send_json(
        &app,
        "POST",
        "/api/v1/users/2fa/disable",
        Some(&token),
        &format!(r#"{{"password":"client2","code":"{}"}}"#, codes[1]),
    )
    .await;
    assert_eq!(disable.status, 200);
    assert_eq!(disable.body, b"");
    let plain = send_json(
        &app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client2","password":"client2"}"#,
    )
    .await;
    assert!(plain.text().contains("\"mfaRequired\" : false"));
}

#[tokio::test]
async fn password_reset_records_email_events_and_revokes_tokens() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let signin = send_json(
        &app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client3","password":"client3"}"#,
    )
    .await;
    let token = json_field(&signin, "token");
    // `local` exposes the token.
    let forgot = send_json(
        &app,
        "POST",
        "/api/v1/users/password/forgot",
        None,
        r#"{"identifier":"client3"}"#,
    )
    .await;
    assert_eq!(forgot.status, 202);
    let reset_token = json_field(&forgot, "token");
    assert_eq!(reset_token.len(), 43);
    let unknown = send_json(
        &app,
        "POST",
        "/api/v1/users/password/forgot",
        None,
        r#"{"identifier":"nobody-here"}"#,
    )
    .await;
    assert_eq!(
        unknown.text(),
        "{\n  \"message\" : \"If the account exists, password reset instructions have been sent.\",\n  \"token\" : null\n}"
    );
    let events = request(
        &app,
        "GET",
        "/api/v1/users/me/email-events",
        &[("authorization", &bearer(&token))],
    )
    .await;
    assert!(
        events
            .text()
            .contains("\"type\" : \"PASSWORD_RESET_REQUESTED\"")
    );
    assert!(events.text().contains("\"status\" : \"QUEUED\""));

    let reset = send_json(
        &app,
        "POST",
        "/api/v1/users/password/reset",
        None,
        &format!(
            r#"{{"token":"{reset_token}","newPassword":"brand-new-pass","confirmPassword":"brand-new-pass"}}"#
        ),
    )
    .await;
    assert_eq!(reset.status, 200, "{}", reset.text());
    let stale = request(
        &app,
        "GET",
        "/api/v1/users/me",
        &[("authorization", &bearer(&token))],
    )
    .await;
    assert_eq!(stale.status, 401);
    let again = send_json(
        &app,
        "POST",
        "/api/v1/users/password/reset",
        None,
        &format!(
            r#"{{"token":"{reset_token}","newPassword":"brand-new-pass","confirmPassword":"brand-new-pass"}}"#
        ),
    )
    .await;
    assert_eq!(
        again.text(),
        "{\n  \"message\" : \"Invalid password reset token\"\n}"
    );
    let fresh = send_json(
        &app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client3","password":"brand-new-pass"}"#,
    )
    .await;
    assert_eq!(fresh.status, 200);
}
