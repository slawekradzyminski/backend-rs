//! Identity end to end (in process, against a migrated and seeded database): the seeded
//! accounts, sign-in, token verification and revocation, refresh-token rotation and replay, the
//! stale-JWT 500 after right-to-be-forgotten, and the start-up data.

mod common;

use common::{json_field, request, seeded_app, send_json};

const SIGNIN: &str = "/api/v1/users/signin";

#[tokio::test]
async fn seeded_users_sign_in_and_tokens_are_revoked_by_logout() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let signin = send_json(
        &app,
        "POST",
        SIGNIN,
        None,
        r#"{"username":"client","password":"client"}"#,
    )
    .await;
    assert_eq!(signin.status, 200);
    let token = json_field(&signin, "token");
    let refresh = json_field(&signin, "refreshToken");
    assert_eq!(refresh.len(), 43);
    assert!(signin.text().contains("\"roles\":[\"ROLE_CLIENT\"]"));
    let me = request(
        &app,
        "GET",
        "/api/v1/users/me",
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(me.status, 200);
    assert!(me.text().contains("\"email\":\"alice.smith@yahoo.com\""));

    // Rotation, then a replay of the rotated token revokes the whole family.
    let body = format!(r#"{{"refreshToken":"{refresh}"}}"#);
    let rotated = send_json(&app, "POST", "/api/v1/users/refresh", None, &body).await;
    assert_eq!(rotated.status, 200);
    let successor = json_field(&rotated, "refreshToken");
    let replay = send_json(&app, "POST", "/api/v1/users/refresh", None, &body).await;
    assert_eq!(replay.status, 401);
    assert_eq!(replay.text(), "{\"message\":\"Invalid refresh token\"}");
    let after = send_json(
        &app,
        "POST",
        "/api/v1/users/refresh",
        None,
        &format!(r#"{{"refreshToken":"{successor}"}}"#),
    )
    .await;
    assert_eq!(after.status, 401);

    let logout = send_json(&app, "POST", "/api/v1/users/logout", Some(&token), "").await;
    assert_eq!(logout.status, 200);
    assert_eq!(logout.body, b"");
    let stale = request(
        &app,
        "GET",
        "/api/v1/users/me",
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(stale.status, 401);
    assert_eq!(
        stale.text(),
        "{\n    \"message\": \"Invalid or expired token\"\n}\n"
    );
    // A stale token is rejected even on a public endpoint.
    let public = send_json(
        &app,
        "POST",
        SIGNIN,
        Some(&token),
        r#"{"username":"client","password":"client"}"#,
    )
    .await;
    assert_eq!(public.status, 401);
}

#[tokio::test]
async fn a_deleted_users_token_answers_500_everywhere() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let signup = send_json(
        &app,
        "POST",
        "/api/v1/users/signup",
        None,
        r#"{"username":"forgetme","email":"Forget@Example.com","password":"password123","firstName":"Forget","lastName":"Meme"}"#,
    )
    .await;
    assert_eq!(signup.status, 201);
    assert_eq!(signup.body, b"");
    assert!(signup.headers.get("content-type").is_none());
    let signin = send_json(
        &app,
        "POST",
        SIGNIN,
        None,
        r#"{"username":"forgetme","password":"password123"}"#,
    )
    .await;
    assert!(signin.text().contains("\"email\":\"forget@example.com\""));
    let token = json_field(&signin, "token");
    let path = "/api/v1/users/forgetme/right-to-be-forgotten";
    let auth = format!("Bearer {token}");
    let first = request(&app, "DELETE", path, &[("authorization", &auth)]).await;
    assert_eq!(first.status, 204);
    for (method, path) in [
        ("DELETE", path),
        ("GET", "/api/v1/users/me"),
        ("GET", "/actuator/health"),
    ] {
        let reply = request(&app, method, path, &[("authorization", &auth)]).await;
        assert_eq!(reply.status, 500, "{method} {path}");
        assert_eq!(
            reply.header("content-type"),
            Some("application/json;charset=UTF-8")
        );
        assert_eq!(
            reply.text(),
            "{\n    \"message\": \"Internal server error\"\n}\n"
        );
    }
    let gone = send_json(
        &app,
        "POST",
        SIGNIN,
        None,
        r#"{"username":"forgetme","password":"password123"}"#,
    )
    .await;
    assert_eq!(gone.status, 422);
}

#[tokio::test]
async fn validation_and_authorization_errors() {
    let Some(app) = seeded_app(&[
        ("SPRING_PROFILES_ACTIVE", "aitesters"),
        ("LOCAL_EMAIL_OUTBOX_ACCESS_KEY", "k"),
    ])
    .await
    else {
        return;
    };
    let invalid = send_json(
        &app,
        "POST",
        "/api/v1/users/signup",
        None,
        r#"{"username":"abc","email":"invalid-email","password":"short","firstName":"abc","lastName":"abc"}"#,
    )
    .await;
    assert_eq!(invalid.status, 400);
    assert_eq!(
        invalid.text(),
        r#"{"email":"Email should be valid","firstName":"Minimum firstName length: 4 characters","lastName":"Minimum lastName length: 4 characters","password":"Minimum password length: 8 characters","username":"Minimum username length: 4 characters"}"#
    );
    let typed = send_json(
        &app,
        "POST",
        SIGNIN,
        None,
        r#"{"username":1,"password":"x"}"#,
    )
    .await;
    assert_eq!(typed.text(), r#"{"username":"Must be a string"}"#);
    let client = send_json(
        &app,
        "POST",
        SIGNIN,
        None,
        r#"{"username":"client","password":"client"}"#,
    )
    .await;
    let token = json_field(&client, "token");
    let auth = format!("Bearer {token}");
    // URL rule: the filter's text block; method-level rule: `ErrorDto`.
    let url_rule = send_json(&app, "PUT", "/api/v1/users/client2", Some(&token), "{}").await;
    assert_eq!(url_rule.status, 403);
    assert_eq!(
        url_rule.text(),
        "{\n    \"message\": \"Access denied\"\n}\n"
    );
    let method_rule = request(
        &app,
        "DELETE",
        "/api/v1/users/admin/right-to-be-forgotten",
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(method_rule.status, 403);
    assert_eq!(method_rule.text(), r#"{"message":"Access denied"}"#);
    let missing = request(
        &app,
        "DELETE",
        "/api/v1/users/nobody/right-to-be-forgotten",
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(missing.text(), r#"{"message":"The user doesn't exist"}"#);
    let listed = request(
        &app,
        "GET",
        "/api/v1/users/client2",
        &[("authorization", &auth)],
    )
    .await;
    assert!(listed.text().contains(r#""email":"b***@google.com""#));
}

#[tokio::test]
async fn the_internal_api_needs_a_service_token() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let missing = request(&app, "GET", "/internal/v1/jwks.json", &[]).await;
    assert_eq!(missing.status, 401);
    assert_eq!(
        missing.text(),
        "{\n    \"message\": \"Invalid service token\"\n}\n"
    );
    assert!(missing.headers.get("x-frame-options").is_none());
    let jwks = request(
        &app,
        "GET",
        "/internal/v1/jwks.json",
        &[("x-service-token", "local-warehouse-token")],
    )
    .await;
    assert_eq!(jwks.status, 200);
    assert!(
        jwks.text().starts_with(
            "{\"keys\":[{\"kty\":\"RSA\",\"use\":\"sig\",\"alg\":\"RS256\",\"kid\":\""
        )
    );
    // The payment callback path accepts only the payment service's token.
    let other_caller = request(
        &app,
        "POST",
        "/internal/v1/orders/1/payment",
        &[("x-service-token", "local-warehouse-token")],
    )
    .await;
    assert_eq!(other_caller.status, 401);
}

#[tokio::test]
async fn the_server_profile_issues_uuid_refresh_tokens_and_hides_reset_tokens() {
    let Some(app) = seeded_app(&[
        ("SPRING_PROFILES_ACTIVE", "local,server"),
        ("PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE", "false"),
    ])
    .await
    else {
        return;
    };
    let signin = send_json(
        &app,
        "POST",
        SIGNIN,
        None,
        r#"{"username":"client","password":"client"}"#,
    )
    .await;
    assert_eq!(signin.status, 200);
    let refresh = json_field(&signin, "refreshToken");
    assert!(uuid::Uuid::parse_str(&refresh).is_ok(), "{refresh}");

    let body = format!(r#"{{"refreshToken":"{refresh}"}}"#);
    let rotated = send_json(&app, "POST", "/api/v1/users/refresh", None, &body).await;
    assert_eq!(rotated.status, 200);
    assert!(uuid::Uuid::parse_str(&json_field(&rotated, "refreshToken")).is_ok());
    let replay = send_json(&app, "POST", "/api/v1/users/refresh", None, &body).await;
    assert_eq!(replay.status, 401);

    let forgot = send_json(
        &app,
        "POST",
        "/api/v1/users/password/forgot",
        None,
        r#"{"identifier":"client"}"#,
    )
    .await;
    assert_eq!(forgot.status, 202);
    assert_eq!(
        forgot.text(),
        "{\"message\":\"If the account exists, password reset instructions have been sent.\",\"token\":null}"
    );
}
