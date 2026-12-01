//! llm-service's internal API end to end (in process, against a migrated and seeded database):
//! token introspection with every outcome, the effective prompts, the product reads of the tool
//! functions (the same JSON as `/api/v1/products/{id}`) and traffic records stored as captured.

mod common;

use common::{json_field, request, seeded_app, send, send_json};

const TOKEN: &str = "local-llm-token";

fn service() -> [(&'static str, &'static str); 1] {
    [("x-service-token", TOKEN)]
}

async fn internal_json(app: &axum::Router, path: &str, body: &str) -> common::Reply {
    let request = axum::http::Request::post(path)
        .header("content-type", "application/json")
        .header("x-service-token", TOKEN)
        .body(axum::body::Body::from(body.to_owned()))
        .unwrap();
    send(app, request).await
}

async fn sign_in(app: &axum::Router, username: &str, password: &str) -> String {
    let body = format!(r#"{{"username":"{username}","password":"{password}"}}"#);
    let signin = send_json(app, "POST", "/api/v1/users/signin", None, &body).await;
    assert_eq!(signin.status, 200);
    json_field(&signin, "token")
}

fn json(reply: &common::Reply) -> serde_json::Value {
    serde_json::from_slice(&reply.body).unwrap()
}

#[tokio::test]
async fn the_llm_api_needs_the_llm_token_and_is_off_without_one() {
    let Some(app) = seeded_app(&[("LLM_SERVICE_TOKEN", TOKEN)]).await else {
        return;
    };
    let prompts = "/internal/v1/llm/prompts?username=client";
    assert_eq!(request(&app, "GET", prompts, &[]).await.status, 401);
    let warehouse = [("x-service-token", "local-warehouse-token")];
    assert_eq!(request(&app, "GET", prompts, &warehouse).await.status, 401);
    let records = request(&app, "POST", "/internal/v1/traffic/records", &warehouse).await;
    assert_eq!(records.status, 401);
    // The LLM token opens nothing else.
    let jwks = request(&app, "GET", "/internal/v1/jwks.json", &service()).await;
    assert_eq!(jwks.status, 401);

    let Some(off) = seeded_app(&[]).await else {
        return;
    };
    let disabled = request(&off, "GET", prompts, &service()).await;
    assert_eq!(disabled.status, 404);
}

#[tokio::test]
async fn introspection_answers_what_the_jwt_filter_decides() {
    let Some(app) = seeded_app(&[("LLM_SERVICE_TOKEN", TOKEN)]).await else {
        return;
    };
    let path = "/internal/v1/llm/introspect";
    let token = sign_in(&app, "client", "client").await;
    let user = internal_json(&app, path, &format!(r#"{{"token":"{token}"}}"#)).await;
    assert_eq!(user.status, 200);
    assert_eq!(
        json(&user),
        serde_json::json!({"outcome": "user", "username": "client", "roles": ["ROLE_CLIENT"]})
    );
    let forged = internal_json(&app, path, r#"{"token":"not.a.jwt"}"#).await;
    assert_eq!(json(&forged)["outcome"], "invalid");

    // Logout revokes the token.
    let logout = send_json(&app, "POST", "/api/v1/users/logout", Some(&token), "").await;
    assert_eq!(logout.status, 200);
    let revoked = internal_json(&app, path, &format!(r#"{{"token":"{token}"}}"#)).await;
    assert_eq!(json(&revoked)["outcome"], "invalid");

    // A valid token of a deleted user: the filter's catch-all (the course's stale-JWT 500).
    let signup = send_json(
        &app,
        "POST",
        "/api/v1/users/signup",
        None,
        r#"{"username":"llmgone","email":"llmgone@example.com","password":"password123","firstName":"Gone","lastName":"Soon"}"#,
    )
    .await;
    assert_eq!(signup.status, 201);
    let gone = sign_in(&app, "llmgone", "password123").await;
    let forgotten = request(
        &app,
        "DELETE",
        "/api/v1/users/llmgone/right-to-be-forgotten",
        &[("authorization", &format!("Bearer {gone}"))],
    )
    .await;
    assert_eq!(forgotten.status, 204);
    let deleted = internal_json(&app, path, &format!(r#"{{"token":"{gone}"}}"#)).await;
    assert_eq!(json(&deleted)["outcome"], "internal");

    let unreadable = internal_json(&app, path, "{}").await;
    assert_eq!(unreadable.status, 400);
}

#[tokio::test]
async fn prompts_are_the_effective_ones() {
    let Some(app) = seeded_app(&[("LLM_SERVICE_TOKEN", TOKEN)]).await else {
        return;
    };
    let token = sign_in(&app, "client", "client").await;
    let update = send_json(
        &app,
        "PUT",
        "/api/v1/users/chat-system-prompt",
        Some(&token),
        r#"{"chatSystemPrompt":"Answer in haiku."}"#,
    )
    .await;
    assert_eq!(update.status, 200, "{}", update.text());
    let prompts = request(
        &app,
        "GET",
        "/internal/v1/llm/prompts?username=client",
        &service(),
    )
    .await;
    assert_eq!(prompts.status, 200);
    let body = json(&prompts);
    assert_eq!(body["chatSystemPrompt"], "Answer in haiku.");
    assert!(
        body["toolSystemPrompt"]
            .as_str()
            .unwrap()
            .starts_with("You are a tool-calling shopping assistant")
    );
    let missing = request(
        &app,
        "GET",
        "/internal/v1/llm/prompts?username=nobody",
        &service(),
    )
    .await;
    assert_eq!(missing.status, 404);
}

#[tokio::test]
async fn products_are_the_public_product_json() {
    let Some(app) = seeded_app(&[("LLM_SERVICE_TOKEN", TOKEN)]).await else {
        return;
    };
    let token = sign_in(&app, "client", "client").await;
    let public = request(
        &app,
        "GET",
        "/api/v1/products/1",
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(public.status, 200);
    let by_id = request(&app, "GET", "/internal/v1/llm/products/1", &service()).await;
    assert_eq!(by_id.status, 200);
    assert_eq!(by_id.text(), public.text());
    let name = json(&public)["name"].as_str().unwrap().to_uppercase();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let by_name = request(
        &app,
        "GET",
        &format!("/internal/v1/llm/products?name={encoded}"),
        &service(),
    )
    .await;
    assert_eq!(by_name.text(), public.text());
    let none = request(&app, "GET", "/internal/v1/llm/products/999999", &service()).await;
    assert_eq!(none.status, 404);

    let all = request(
        &app,
        "GET",
        "/internal/v1/llm/product-summaries?category=&inStockOnly=false&limit=2&offset=0",
        &service(),
    )
    .await;
    assert_eq!(all.status, 200);
    let all = json(&all);
    assert_eq!(all["products"].as_array().unwrap().len(), 2);
    assert!(all["total"].as_i64().unwrap() > 2);
    let category = json(&public)["category"].as_str().unwrap().to_lowercase();
    let filtered = request(
        &app,
        "GET",
        &format!(
            "/internal/v1/llm/product-summaries?category={}&inStockOnly=true&limit=100&offset=0",
            category.replace(' ', "%20")
        ),
        &service(),
    )
    .await;
    let filtered = json(&filtered);
    assert!(filtered["total"].as_i64().unwrap() >= 1);
    assert!(filtered["total"].as_i64().unwrap() <= all["total"].as_i64().unwrap());
}

#[tokio::test]
async fn traffic_records_are_stored_for_their_owner() {
    let Some(app) = seeded_app(&[("LLM_SERVICE_TOKEN", TOKEN)]).await else {
        return;
    };
    let token = sign_in(&app, "client", "client").await;
    let session = "llm-session-0123456789";
    let record = serde_json::json!({
        "method": "POST",
        "path": "/api/v1/ollama/chat",
        "query": null,
        "requestHeaders": [
            ["content-type", "application/json"],
            ["x-client-session-id", session],
            ["authorization", format!("Bearer {token}")]
        ],
        "requestBody": "eyJtb2RlbCI6Im0ifQ==",
        "status": 200,
        "responseHeaders": [["content-type", "text/event-stream"]],
        "responseBody": null,
        "durationMs": 12,
        "owner": "client"
    });
    let stored = internal_json(&app, "/internal/v1/traffic/records", &record.to_string()).await;
    assert_eq!(stored.status, 202);
    let logs = request(
        &app,
        "GET",
        "/api/v1/traffic/logs?pathContains=/ollama",
        &[
            ("authorization", &format!("Bearer {token}")),
            ("x-client-session-id", session),
        ],
    )
    .await;
    assert_eq!(logs.status, 200, "{}", logs.text());
    let body = json(&logs);
    let entry = &body["content"][0];
    assert_eq!(entry["method"], "POST");
    assert_eq!(entry["path"], "/api/v1/ollama/chat");
    assert_eq!(entry["status"], 200);
    assert_eq!(entry["durationMs"], 12);
    assert!(!logs.text().contains(&token), "the token is masked");

    let broken = internal_json(&app, "/internal/v1/traffic/records", "{}").await;
    assert_eq!(broken.status, 400);
}
