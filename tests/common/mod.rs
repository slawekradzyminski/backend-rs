//! Test harness: one disposable PostgreSQL container per machine (`backend-rs-tests-postgres`,
//! host port 20543) with one fresh database per test, or the server named by
//! `BACKEND_TEST_DATABASE_URL` (`postgres://user:password@host:port`). Without Docker the
//! database tests are skipped with a message, except under `CI`, where they fail.

#![allow(dead_code)] // every test binary uses a different part of the harness

use std::collections::HashMap;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, Response};
use backend_rs::config::Config;
use backend_rs::{AppState, db, routes};
use http_body_util::BodyExt;
use tower::ServiceExt;

const CONTAINER: &str = "backend-rs-tests-postgres";
const HOST_PORT: u16 = 20543;
pub const IMAGE: &str = "postgres:16.14-bookworm";

/// `postgres://user:password@host:port` of the test server; `None` without Docker.
pub fn server_url() -> Option<String> {
    static URL: OnceLock<Option<String>> = OnceLock::new();
    URL.get_or_init(|| {
        if let Ok(url) = std::env::var("BACKEND_TEST_DATABASE_URL") {
            return Some(url.trim_end_matches('/').to_owned());
        }
        let running = Command::new("docker")
            .args(["port", CONTAINER, "5432"])
            .output()
            .ok()?;
        if !running.status.success() {
            let _ = Command::new("docker")
                .args(["rm", "-f", CONTAINER])
                .output();
            let started = Command::new("docker")
                .args([
                    "run",
                    "-d",
                    "--name",
                    CONTAINER,
                    "--tmpfs",
                    "/var/lib/postgresql/data",
                    "-e",
                    "POSTGRES_PASSWORD=postgres",
                    "-p",
                    &format!("127.0.0.1:{HOST_PORT}:5432"),
                    IMAGE,
                    "-c",
                    "max_connections=300",
                    "-c",
                    "fsync=off",
                ])
                .output()
                .ok()?;
            if !started.status.success() {
                eprintln!(
                    "cannot start test Postgres: {}",
                    String::from_utf8_lossy(&started.stderr)
                );
                return None;
            }
            for _ in 0..60 {
                let ready = Command::new("docker")
                    .args(["exec", CONTAINER, "pg_isready", "-U", "postgres"])
                    .output()
                    .ok()?;
                if ready.status.success() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Some(format!(
            "postgres://postgres:postgres@127.0.0.1:{HOST_PORT}"
        ))
    })
    .clone()
}

/// A fresh, empty database on the test server: its name and a JDBC URL for
/// `SPRING_DATASOURCE_URL`.
pub async fn fresh_database() -> Option<(String, String)> {
    let Some(server) = server_url() else {
        // CI must run them: a missing Docker there is a failure, not a skip.
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no test database is available: start Docker or set BACKEND_TEST_DATABASE_URL"
        );
        eprintln!(
            "SKIPPED (no database): Docker with {IMAGE} or BACKEND_TEST_DATABASE_URL is needed for this test"
        );
        return None;
    };
    let name = format!("t_{}", uuid::Uuid::new_v4().simple());
    let mut admin = None;
    for _ in 0..40 {
        match sqlx::PgPool::connect(&format!("{server}/postgres")).await {
            Ok(pool) => {
                admin = Some(pool);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    let admin = admin.expect("test Postgres");
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    let rest = server.strip_prefix("postgres://").unwrap();
    let (_, host) = rest.split_once('@').unwrap();
    Some((name.clone(), format!("jdbc:postgresql://{host}/{name}")))
}

/// Environment variables of a `local` start against `jdbc_url`.
pub fn local_env(jdbc_url: &str, extra: &[(&str, &str)]) -> HashMap<String, String> {
    let mut vars: HashMap<String, String> = [
        ("SPRING_PROFILES_ACTIVE", "local"),
        ("SPRING_DATASOURCE_URL", jdbc_url),
        ("SPRING_DATASOURCE_USERNAME", "postgres"),
        ("SPRING_DATASOURCE_PASSWORD", "postgres"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    for (key, value) in extra {
        vars.insert((*key).to_owned(), (*value).to_owned());
    }
    vars
}

/// The application router for `vars`, without a listener.
pub fn app(vars: HashMap<String, String>) -> axum::Router {
    let config = Config::from_vars(vars).unwrap();
    let pool = db::pool(&config.datasource);
    routes::router(&AppState::new(config, pool))
}

/// One response with its body bytes.
pub struct Reply {
    pub status: u16,
    pub headers: axum::http::HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

pub async fn send(app: &axum::Router, request: Request<Body>) -> Reply {
    let response: Response<Body> = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

pub async fn get(app: &axum::Router, path: &str, headers: &[(&str, &str)]) -> Reply {
    request(app, "GET", path, headers).await
}

pub async fn request(
    app: &axum::Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    for (key, value) in headers {
        builder = builder.header(*key, *value);
    }
    send(app, builder.body(Body::empty()).unwrap()).await
}

/// A migrated and seeded database (Flyway and the start-up data of `vars`' profile) and the
/// application on it; `None` without Docker.
pub async fn seeded_app(extra: &[(&str, &str)]) -> Option<axum::Router> {
    let (_, url) = fresh_database().await?;
    let config = Config::from_vars(local_env(&url, extra)).unwrap();
    backend_rs::flyway::migrate(&config.datasource, &config.flyway)
        .await
        .unwrap();
    let pool = db::pool(&config.datasource);
    backend_rs::seed::run(&config, &pool).await.unwrap();
    Some(routes::router(&AppState::new(config, pool)))
}

pub async fn send_json(
    app: &axum::Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    send(app, builder.body(Body::from(body.to_owned())).unwrap()).await
}

pub fn json_field(reply: &Reply, field: &str) -> String {
    let value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    value[field].as_str().unwrap_or_default().to_owned()
}
