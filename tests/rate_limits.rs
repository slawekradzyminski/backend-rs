//! The sign-up, sign-in, refresh, MFA, password-reset and email rate limits with small
//! capacities: which requests count, which buckets they share, and the 429 answer.

mod common;

use common::{Reply, json_field, request, seeded_app, send, send_json};

use axum::body::Body;
use axum::http::Request;

const TOO_MANY: &str = "{\"message\":\"Too many requests. Please try again later.\"}";

fn assert_blocked(reply: &Reply) {
    assert_eq!(reply.status, 429, "{}", reply.text());
    assert_eq!(reply.text(), TOO_MANY);
    assert_eq!(reply.header("content-type"), Some("application/json"));
}

async fn signin(app: &axum::Router, username: &str, password: &str) -> Reply {
    let body = format!(r#"{{"username":"{username}","password":"{password}"}}"#);
    send_json(app, "POST", "/api/v1/users/signin", None, &body).await
}

#[tokio::test]
async fn signup_counts_valid_requests_per_ip() {
    let Some(app) = seeded_app(&[
        ("SECURITY_RATE_LIMIT_ENABLED", "true"),
        ("SECURITY_RATE_LIMIT_SIGNUP_IP_CAPACITY", "2"),
    ])
    .await
    else {
        return;
    };
    // An invalid body is rejected before the limiter counts it.
    for _ in 0..3 {
        assert_eq!(
            send_json(&app, "POST", "/api/v1/users/signup", None, "{}")
                .await
                .status,
            400
        );
    }
    let body = r#"{"username":"ratelimited","email":"rl@example.com","password":"password123","firstName":"Rate","lastName":"Limit"}"#;
    let first = send_json(&app, "POST", "/api/v1/users/signup", None, body).await;
    assert_eq!(first.status, 201);
    // A duplicate still counts.
    let duplicate = send_json(&app, "POST", "/api/v1/users/signup", None, body).await;
    assert_eq!(duplicate.status, 400);
    assert_eq!(
        duplicate.text(),
        "{\"message\":\"Username is already in use\"}"
    );
    let other = r#"{"username":"ratelimited2","email":"rl2@example.com","password":"password123","firstName":"Rate","lastName":"Limit"}"#;
    let blocked = send_json(&app, "POST", "/api/v1/users/signup", None, other).await;
    assert_blocked(&blocked);
    assert!(blocked.headers.get("retry-after").is_none());
}

#[tokio::test]
async fn signin_limits_the_ip_the_username_and_the_pair() {
    let Some(app) = seeded_app(&[
        ("SECURITY_RATE_LIMIT_ENABLED", "true"),
        ("SECURITY_RATE_LIMIT_SIGNIN_IP_CAPACITY", "6"),
        ("SECURITY_RATE_LIMIT_SIGNIN_USERNAME_CAPACITY", "3"),
        ("SECURITY_RATE_LIMIT_SIGNIN_IP_USERNAME_CAPACITY", "2"),
    ])
    .await
    else {
        return;
    };
    // Invalid bodies are not counted.
    for _ in 0..8 {
        let invalid = signin(&app, "abc", "abc").await;
        assert_eq!(invalid.status, 400);
        assert_eq!(
            invalid.text(),
            "{\"password\":\"Minimum password length: 4 characters\",\"username\":\"Minimum username length: 4 characters\"}"
        );
    }
    // Two wrong passwords exhaust the IP and username pair.
    for _ in 0..2 {
        let wrong = signin(&app, "client", "wrong").await;
        assert_eq!(wrong.status, 422);
        assert_eq!(
            wrong.text(),
            "{\"message\":\"Invalid username/password supplied\"}"
        );
    }
    assert_blocked(&signin(&app, "client", "client").await);
    // The username is trimmed and case-folded into the same bucket.
    assert_blocked(&signin(&app, " CLIENT ", "client").await);
    // Another user from the same IP still signs in, until the IP bucket (6) is used up.
    for _ in 0..2 {
        let other = signin(&app, "client2", "client2").await;
        assert_eq!(other.status, 200, "{}", other.text());
    }
    assert_blocked(&signin(&app, "client3", "client3").await);
    // X-Forwarded-For is not trusted by default, so it does not open a new IP bucket.
    let forwarded = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/v1/users/signin")
            .header("content-type", "application/json")
            .header("x-forwarded-for", "203.0.113.9")
            .body(Body::from(
                r#"{"username":"admin","password":"LocalDemoAdmin123!"}"#,
            ))
            .unwrap(),
    )
    .await;
    assert_blocked(&forwarded);
}

#[tokio::test]
async fn refresh_counts_well_formed_requests_per_ip() {
    let Some(app) = seeded_app(&[
        ("SECURITY_RATE_LIMIT_ENABLED", "true"),
        ("SECURITY_RATE_LIMIT_REFRESH_IP_CAPACITY", "2"),
    ])
    .await
    else {
        return;
    };
    for _ in 0..3 {
        let blank = send_json(
            &app,
            "POST",
            "/api/v1/users/refresh",
            None,
            r#"{"refreshToken":""}"#,
        )
        .await;
        assert_eq!(blank.status, 400);
        assert_eq!(blank.text(), "{\"refreshToken\":\"must not be blank\"}");
    }
    let unknown = r#"{"refreshToken":"nope"}"#;
    for _ in 0..2 {
        let reply = send_json(&app, "POST", "/api/v1/users/refresh", None, unknown).await;
        assert_eq!(reply.status, 401);
        assert_eq!(reply.text(), "{\"message\":\"Invalid refresh token\"}");
    }
    assert_blocked(&send_json(&app, "POST", "/api/v1/users/refresh", None, unknown).await);
    // The 429 stays JSON when the client asks for HTML.
    let html = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/v1/users/refresh")
            .header("content-type", "application/json")
            .header("accept", "text/html")
            .body(Body::from(unknown))
            .unwrap(),
    )
    .await;
    assert_blocked(&html);
}

#[tokio::test]
async fn mfa_password_reset_and_email_limits() {
    let Some(app) = seeded_app(&[
        ("SECURITY_RATE_LIMIT_ENABLED", "true"),
        ("SECURITY_RATE_LIMIT_MFA_USER_CAPACITY", "2"),
        ("SECURITY_RATE_LIMIT_MFA_IP_CAPACITY", "2"),
        (
            "SECURITY_RATE_LIMIT_PASSWORD_FORGOT_IDENTIFIER_CAPACITY",
            "2",
        ),
        ("SECURITY_RATE_LIMIT_PASSWORD_RESET_IP_CAPACITY", "2"),
        ("SECURITY_RATE_LIMIT_EMAIL_USER_CAPACITY", "2"),
    ])
    .await
    else {
        return;
    };
    let signed_in = signin(&app, "client", "client").await;
    assert_eq!(signed_in.status, 200);
    let token = json_field(&signed_in, "token");
    let auth = format!("Bearer {token}");

    // MFA setup: per user.
    let mut setups = Vec::new();
    for _ in 0..3 {
        setups.push(send_json(&app, "POST", "/api/v1/users/2fa/setup", Some(&token), "").await);
    }
    assert!(setups[..2].iter().all(|reply| reply.status == 200));
    assert_blocked(&setups[2]);
    // An invalid confirm body is answered 400 before the limiter, and the status read is not limited.
    let confirm = send_json(
        &app,
        "POST",
        "/api/v1/users/2fa/confirm",
        Some(&token),
        "{}",
    )
    .await;
    assert_eq!(confirm.status, 400);
    assert_eq!(confirm.text(), "{\"code\":\"must not be blank\"}");
    let status = request(
        &app,
        "GET",
        "/api/v1/users/2fa/status",
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(status.status, 200);

    // The MFA sign-in step: per IP.
    let challenge = r#"{"challengeToken":"a","code":"123456"}"#;
    let mut steps = Vec::new();
    for _ in 0..3 {
        steps.push(send_json(&app, "POST", "/api/v1/users/signin/2fa", None, challenge).await);
    }
    assert!(steps[..2].iter().all(|reply| reply.status != 429));
    assert_blocked(&steps[2]);

    // Forgot password: per normalised identifier; another identifier has its own bucket.
    let mut forgot = Vec::new();
    for _ in 0..3 {
        forgot.push(
            send_json(
                &app,
                "POST",
                "/api/v1/users/password/forgot",
                None,
                r#"{"identifier":"Someone "}"#,
            )
            .await,
        );
    }
    assert!(forgot[..2].iter().all(|reply| reply.status == 202));
    assert_blocked(&forgot[2]);
    let other = send_json(
        &app,
        "POST",
        "/api/v1/users/password/forgot",
        None,
        r#"{"identifier":"other"}"#,
    )
    .await;
    assert_eq!(other.status, 202);
    assert_eq!(
        other.text(),
        "{\"message\":\"If the account exists, password reset instructions have been sent.\",\"token\":null}"
    );

    // Password reset: per IP.
    let reset =
        r#"{"token":"x","newPassword":"New-password-1","confirmPassword":"New-password-1"}"#;
    let mut resets = Vec::new();
    for _ in 0..3 {
        resets.push(send_json(&app, "POST", "/api/v1/users/password/reset", None, reset).await);
    }
    assert!(resets[..2].iter().all(|reply| reply.status != 429));
    assert_blocked(&resets[2]);

    // Sending an email: per user.
    let email = r#"{"to":"a@b.cd","subject":"s","message":"m"}"#;
    let mut emails = Vec::new();
    for _ in 0..3 {
        emails.push(send_json(&app, "POST", "/api/v1/email", Some(&token), email).await);
    }
    assert!(emails[..2].iter().all(|reply| reply.status != 429));
    assert_blocked(&emails[2]);
}
