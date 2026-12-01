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
//! * `GET /actuator` (administrators only, by the URL rules): the discovery document, links to
//!   the exposed endpoints in Spring's order, absolute URLs from the request.
//!
//! `/actuator/prometheus` is `crate::metrics`. The other administrator endpoints (`env`,
//! `beans`, `conditions`, `configprops`, `loggers`, `mappings`, `metrics`, `scheduledtasks`,
//! `threaddump`, `sbom`, `flyway`, `logfile`) describe the Java runtime itself and are not
//! ported: they answer 404 (`PORTING.md` section 9).

use axum::extract::State;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::AppState;
use crate::config::Config;
use crate::db;
use crate::routing::{Access, Routes};

pub(crate) const ACTUATOR_JSON: &str = "application/vnd.spring-boot.actuator.v3+json";

fn actuator<T: Serialize>(status: StatusCode, body: &T) -> Response {
    let mut response = (status, crate::json::to_bytes(body)).into_response();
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

/// The actuator routes that the configuration exposes. The public ones keep their URL rule
/// when they are not exposed (an anonymous caller then gets the 404, not a 401).
pub(crate) fn routes(config: &Config, routes: &mut Routes) {
    let management = &config.management;
    if management.exposes("health") {
        for path in ["/actuator/health", "/actuator/health/"] {
            routes.route(Method::GET, path, Access::Public, health);
        }
        routes.route(
            Method::GET,
            "/actuator/health/{*path}",
            Access::Public,
            health_path,
        );
    } else {
        routes.rule(&[], "/actuator/health", Access::Public);
        routes.rule(&[], "/actuator/health/{*path}", Access::Public);
    }
    if management.exposes("info") {
        routes.route(Method::GET, "/actuator/info", Access::Public, info);
    } else {
        routes.rule(&[], "/actuator/info", Access::Public);
    }
    if management.exposes("prometheus") {
        routes.route(
            Method::GET,
            "/actuator/prometheus",
            Access::Public,
            crate::metrics::prometheus,
        );
    } else {
        routes.rule(&[], "/actuator/prometheus", Access::Public);
    }
    routes.route(Method::GET, "/actuator", Access::Admin, discovery);
    // Every other actuator path, mapped or not.
    routes.rule(&[], "/actuator/{*rest}", Access::Admin);
}

/// The links of `GET /actuator`: (endpoint id, link name, path), in Spring Boot's order.
const LINKS: [(&str, &str, &str); 21] = [
    ("beans", "beans", "/beans"),
    ("conditions", "conditions", "/conditions"),
    ("configprops", "configprops-prefix", "/configprops/{prefix}"),
    ("configprops", "configprops", "/configprops"),
    ("env", "env-toMatch", "/env/{toMatch}"),
    ("env", "env", "/env"),
    ("info", "info", "/info"),
    ("logfile", "logfile", "/logfile"),
    ("loggers", "loggers-name", "/loggers/{name}"),
    ("loggers", "loggers", "/loggers"),
    ("threaddump", "threaddump", "/threaddump"),
    ("sbom", "sbom-id", "/sbom/{id}"),
    ("sbom", "sbom", "/sbom"),
    ("scheduledtasks", "scheduledtasks", "/scheduledtasks"),
    ("mappings", "mappings", "/mappings"),
    ("prometheus", "prometheus", "/prometheus"),
    ("flyway", "flyway", "/flyway"),
    ("health", "health", "/health"),
    ("health", "health-path", "/health/{*path}"),
    (
        "metrics",
        "metrics-requiredMetricName",
        "/metrics/{requiredMetricName}",
    ),
    ("metrics", "metrics", "/metrics"),
];

async fn discovery(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    let base = format!(
        "{}/actuator",
        crate::security::request_base_url(&state.config, &headers)
    );
    let link = |href: String, templated: bool| {
        let mut object = serde_json::Map::new();
        object.insert("href".into(), href.into());
        object.insert("templated".into(), templated.into());
        serde_json::Value::Object(object)
    };
    let mut links = serde_json::Map::new();
    links.insert("self".into(), link(base.clone(), false));
    for (id, name, path) in LINKS {
        if state.config.management.exposes(id) {
            links.insert(
                name.into(),
                link(format!("{base}{path}"), path.contains('{')),
            );
        }
    }
    let mut body = serde_json::Map::new();
    body.insert("_links".into(), serde_json::Value::Object(links));
    actuator(StatusCode::OK, &serde_json::Value::Object(body))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::Rule;
    use http_body_util::BodyExt;

    fn table(exposure: &str) -> crate::routing::RouteTable {
        let config = Config::from_vars(
            [
                ("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned()),
                (
                    "MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE".to_owned(),
                    exposure.to_owned(),
                ),
            ]
            .into(),
        )
        .unwrap();
        let mut routes = Routes::new();
        super::routes(&config, &mut routes);
        routes.build().1
    }

    async fn body(response: Response) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn only_exposed_endpoints_are_mapped() {
        let health_only = table("health");
        assert!(health_only.allowed("/actuator/health").is_some());
        assert!(health_only.allowed("/actuator/health/").is_some());
        assert!(health_only.allowed("/actuator/health/liveness").is_some());
        assert!(health_only.allowed("/actuator/info").is_none());
        assert!(health_only.allowed("/actuator/prometheus").is_none());
        // Unexposed public endpoints stay public, so anonymous callers get the 404.
        assert_eq!(
            health_only.access(&Method::GET, "/actuator/info").0,
            Rule::PermitAll
        );
        assert_eq!(
            health_only.access(&Method::GET, "/actuator/env").0,
            Rule::Admin
        );
        assert_eq!(health_only.access(&Method::GET, "/actuator").0, Rule::Admin);
        let everything = table("*");
        assert!(everything.allowed("/actuator/info").is_some());
        assert!(everything.allowed("/actuator/prometheus").is_some());
        let nothing = table("info");
        assert!(nothing.allowed("/actuator/health").is_none());
        assert_eq!(
            nothing.access(&Method::GET, "/actuator/health/liveness").0,
            Rule::PermitAll
        );
    }

    #[tokio::test]
    async fn health_groups_are_up_and_other_paths_404() {
        for group in ["liveness", "readiness"] {
            let response = health_path(axum::extract::Path(group.to_owned())).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], ACTUATOR_JSON);
            assert_eq!(body(response).await, r#"{"status":"UP"}"#);
        }
        for other in ["db", "LIVENESS", "liveness/x", ""] {
            let response = health_path(axum::extract::Path(other.to_owned())).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{other}");
            assert_eq!(body(response).await, "");
        }
    }

    #[tokio::test]
    async fn info_is_an_empty_object() {
        let response = info().await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], ACTUATOR_JSON);
        assert_eq!(body(response).await, "{}");
    }

    #[test]
    fn links_are_unique_and_templated_paths_have_variables() {
        let mut names: Vec<&str> = LINKS.iter().map(|(_, name, _)| *name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), LINKS.len());
        for (_, name, path) in LINKS {
            assert!(path.starts_with('/'), "{name}");
            assert_eq!(path.contains('{'), name.contains('-'), "{name}");
        }
    }
}
