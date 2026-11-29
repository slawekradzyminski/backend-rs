//! The request pipeline end to end (in process): health against a real database, the security
//! headers, correlation, the firewall, routing errors and the profile-dependent JSON style.
//! The parity harness (`scripts/parity/run.py`) checks the same cases against the Java image.

mod common;

use common::{app, fresh_database, get, local_env, request};

const SECURITY_HEADERS: [(&str, &str); 6] = [
    ("x-content-type-options", "nosniff"),
    ("x-xss-protection", "0"),
    (
        "cache-control",
        "no-cache, no-store, max-age=0, must-revalidate",
    ),
    ("pragma", "no-cache"),
    ("expires", "0"),
    ("x-frame-options", "DENY"),
];

fn unreachable_app(extra: &[(&str, &str)]) -> axum::Router {
    // Port 20999 is in the project's range and nothing listens there.
    let mut vars = local_env("jdbc:postgresql://127.0.0.1:20999/none", extra);
    vars.insert(
        "SPRING_DATASOURCE_HIKARI_CONNECTION_TIMEOUT".into(),
        "300".into(),
    );
    app(vars)
}

#[tokio::test]
async fn health_is_up_with_the_database() {
    let Some((_, url)) = fresh_database().await else {
        return;
    };
    let app = app(local_env(&url, &[]));
    for path in ["/actuator/health", "/actuator/health/"] {
        let reply = get(&app, path, &[]).await;
        assert_eq!(reply.status, 200);
        assert_eq!(
            reply.header("content-type"),
            Some("application/vnd.spring-boot.actuator.v3+json")
        );
        assert_eq!(
            reply.text(),
            r#"{"groups":["liveness","readiness"],"status":"UP"}"#
        );
        for (name, value) in SECURITY_HEADERS {
            assert_eq!(reply.header(name), Some(value), "{name}");
        }
        let vary: Vec<&str> = reply
            .headers
            .get_all("vary")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(
            vary,
            [
                "Origin",
                "Access-Control-Request-Method",
                "Access-Control-Request-Headers"
            ]
        );
    }
}

#[tokio::test]
async fn health_is_down_with_503_when_the_database_is_unreachable() {
    let app = unreachable_app(&[]);
    let reply = get(&app, "/actuator/health", &[]).await;
    assert_eq!(reply.status, 503);
    assert_eq!(reply.header("connection"), Some("close"));
    assert_eq!(
        reply.text(),
        r#"{"groups":["liveness","readiness"],"status":"DOWN"}"#
    );
    // The probes groups do not include the database.
    for group in ["liveness", "readiness"] {
        let reply = get(&app, &format!("/actuator/health/{group}"), &[]).await;
        assert_eq!(
            (reply.status, reply.text().as_str()),
            (200, r#"{"status":"UP"}"#)
        );
    }
    let reply = get(&app, "/actuator/health/db", &[]).await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.body, Vec::<u8>::new());
    assert!(reply.header("content-type").is_none());
}

#[tokio::test]
async fn request_ids_are_echoed_or_generated() {
    let app = unreachable_app(&[]);
    let reply = get(&app, "/actuator/info", &[("X-Request-Id", "smoke.req_1-A")]).await;
    assert_eq!(reply.header("x-request-id"), Some("smoke.req_1-A"));
    assert_eq!(reply.text(), "{}");
    let reply = get(&app, "/actuator/info", &[("X-Request-Id", "not valid!")]).await;
    let generated = reply.header("x-request-id").unwrap();
    assert!(uuid::Uuid::parse_str(generated).is_ok(), "{generated}");
    // Even firewall rejections carry it, but Tomcat-level ones do not.
    let reply = get(&app, "//x", &[("X-Request-Id", "abc")]).await;
    assert_eq!(
        (reply.status, reply.header("x-request-id")),
        (400, Some("abc"))
    );
    assert!(reply.header("x-frame-options").is_none());
    let reply = get(&app, "/a%2Fb", &[("X-Request-Id", "abc")]).await;
    assert_eq!(reply.status, 400);
    assert!(reply.header("x-request-id").is_none());
    assert_eq!(
        reply.header("content-type"),
        Some("text/html;charset=utf-8")
    );
}

#[tokio::test]
async fn unknown_paths_need_authentication_first() {
    let app = unreachable_app(&[]);
    let reply = get(&app, "/nope", &[]).await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.header("content-type"),
        Some("application/json;charset=UTF-8")
    );
    assert_eq!(reply.text(), "{\n    \"message\": \"Unauthorized\"\n}\n");
    let reply = get(&app, "/nope", &[("Authorization", "Bearer x.y.z")]).await;
    assert_eq!(
        reply.text(),
        "{\n    \"message\": \"Invalid or expired token\"\n}\n"
    );
    // Permitted prefixes reach Spring MVC and get its 404, printed by Jackson.
    let reply = get(&app, "/swagger-ui/nope", &[]).await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.text(), "{\n  \"message\" : \"Resource not found\"\n}");
}

#[tokio::test]
async fn wrong_methods_get_405_with_allow_and_options_the_mapping() {
    let app = unreachable_app(&[]);
    let reply = request(&app, "POST", "/actuator/health", &[]).await;
    assert_eq!(reply.status, 405);
    assert_eq!(reply.header("allow"), Some("GET"));
    assert_eq!(
        reply.text(),
        "{\n  \"message\" : \"Method POST is not supported for this endpoint\"\n}"
    );
    let reply = request(&app, "OPTIONS", "/actuator/health", &[]).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("allow"), Some("GET,HEAD,OPTIONS"));
    assert_eq!(reply.header("accept-patch"), Some(""));
    assert_eq!(reply.body, Vec::<u8>::new());
    let reply = request(&app, "TRACE", "/actuator/health", &[]).await;
    assert_eq!(
        (reply.status, reply.header("allow")),
        (405, Some("OPTIONS"))
    );
    assert!(reply.header("x-frame-options").is_none());
    let reply = request(&app, "FOO", "/actuator/health", &[]).await;
    assert_eq!(reply.status, 400);
    assert!(reply.header("allow").is_none());
    assert!(reply.text().contains("\"error\" : \"Bad Request\""));
}

#[tokio::test]
async fn a_bad_query_escape_is_the_filters_500_after_authorization() {
    let app = unreachable_app(&[]);
    let reply = get(&app, "/actuator/info?x=%zz", &[]).await;
    assert_eq!(reply.status, 500);
    assert_eq!(reply.header("connection"), Some("close"));
    assert_eq!(
        reply.text(),
        "{\n    \"message\": \"Internal server error\"\n}\n"
    );
    assert_eq!(get(&app, "/nope?x=%zz", &[]).await.status, 401);
}

#[tokio::test]
async fn aitesters_prints_compact_json() {
    let mut vars = local_env("jdbc:postgresql://127.0.0.1:20999/none", &[]);
    vars.insert("SPRING_PROFILES_ACTIVE".into(), "aitesters".into());
    vars.insert("LOCAL_EMAIL_OUTBOX_ACCESS_KEY".into(), "k".into());
    let app = app(vars);
    let reply = get(&app, "/webjars/x", &[]).await;
    assert_eq!(reply.text(), r#"{"message":"Resource not found"}"#);
    let reply = get(&app, "//x", &[]).await;
    let body = reply.text();
    assert!(body.starts_with(r#"{"timestamp":""#), "{body}");
    assert!(
        body.ends_with(r#"Z","status":400,"error":"Bad Request","path":"//x"}"#),
        "{body}"
    );
}
