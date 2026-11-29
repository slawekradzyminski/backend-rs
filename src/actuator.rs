//! Spring Boot Actuator as the backend exposes it (observed on the v3.25.2 image):
//!
//! * `GET /actuator/health` (also with a trailing `/`): `{"groups":["liveness","readiness"],
//!   "status":"UP"}`, or `DOWN` with 503 when the database does not answer within the pool's
//!   5 s connection timeout. Compact JSON in every profile (the actuator has its own mapper),
//!   content type `application/vnd.spring-boot.actuator.v3+json`.
//! * `GET /actuator/health/liveness` and `/readiness`: `{"status":"UP"}` (the database is not
//!   part of either group). Any other `/actuator/health/**` path: an empty 404 (components are
//!   not shown).
//! * `GET /actuator/info`: `{}` (no info contributors).
//! * An endpoint left out of `management.endpoints.web.exposure.include` is not mapped.
//!
//! `/actuator/prometheus` (slice 13) and the admin-only endpoints (`/actuator`, `env`, `beans`,
//! ...) are not ported yet.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Serialize;

use crate::AppState;
use crate::db;
use crate::routes::RouteTable;

pub const ACTUATOR_JSON: &str = "application/vnd.spring-boot.actuator.v3+json";

fn actuator<T: Serialize>(status: StatusCode, body: &T) -> Response {
    let mut response = (status, crate::json::to_bytes(body, false)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(ACTUATOR_JSON),
    );
    response
}

#[derive(Serialize)]
struct Health {
    groups: [&'static str; 2],
    status: &'static str,
}

#[derive(Serialize)]
struct Status {
    status: &'static str,
}

#[derive(Serialize)]
struct Empty {}

/// The actuator routes that the configuration exposes.
pub fn router(state: &AppState, table: &mut RouteTable) -> Router<AppState> {
    let management = &state.config.management;
    let mut router = Router::new();
    if management.exposes("health") {
        for path in ["/actuator/health", "/actuator/health/"] {
            router = router.route(path, get(health));
            table.add(path, &[Method::GET]);
        }
        router = router.route("/actuator/health/{*path}", get(health_path));
        table.add("/actuator/health/{*path}", &[Method::GET]);
    }
    if management.exposes("info") {
        router = router.route("/actuator/info", get(info));
        table.add("/actuator/info", &[Method::GET]);
    }
    router
}

async fn health(State(state): State<AppState>) -> Response {
    let up = db::is_up(&state.pool).await;
    let (status, text) = if up {
        (StatusCode::OK, "UP")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "DOWN")
    };
    actuator(
        status,
        &Health {
            groups: ["liveness", "readiness"],
            status: text,
        },
    )
}

async fn health_path(axum::extract::Path(path): axum::extract::Path<String>) -> Response {
    match path.as_str() {
        "liveness" | "readiness" => actuator(StatusCode::OK, &Status { status: "UP" }),
        _ => crate::error::empty(StatusCode::NOT_FOUND),
    }
}

async fn info() -> Response {
    actuator(StatusCode::OK, &Empty {})
}
