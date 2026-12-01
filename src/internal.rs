//! The internal service API's guard and its JWK set endpoint.
//!
//! The filter runs before the security chain (and so before the firewall) on `/internal` and
//! everything below it. Each path accepts the callers of the first rule whose regular expression
//! matches the whole raw path; 404 `Not found` when none of those callers has a token, 401
//! `Invalid service token` for a missing or wrong `X-Service-Token`. Both are the filter text
//! block, without the security headers.

use std::sync::LazyLock;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use regex::Regex;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::AppState;
use crate::config::ServiceTokens;
use crate::error;
use crate::routing::{Access, Routes};

pub(crate) const TOKEN_HEADER: &str = "x-service-token";

/// `ServiceCaller`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Caller {
    Warehouse,
    Payment,
    Notification,
    Llm,
    Delivery,
}

use Caller::{Delivery, Llm, Notification, Payment, Warehouse};

/// `InternalApiConfig.internalRoutes`, first full match wins; other paths are the warehouse's.
static ROUTES: LazyLock<Vec<(Regex, &'static [Caller])>> = LazyLock::new(|| {
    let rules: [(&str, &'static [Caller]); 9] = [
        (r"/internal/v1/orders/\d+/payment", &[Payment]),
        // GET only is mapped on this path, so delivery-service can only read the order.
        (r"/internal/v1/orders/\d+", &[Warehouse, Payment, Delivery]),
        (
            r"/internal/v1/jwks\.json",
            &[Warehouse, Payment, Notification, Delivery],
        ),
        (
            r"/internal/v1/events",
            &[Warehouse, Payment, Notification, Delivery],
        ),
        (r"/internal/v1/webhooks/export", &[Notification]),
        (r"/internal/v1/inventory/(levels|export)", &[Warehouse]),
        (r"/internal/v1/orders/by-reservation/[^/]+", &[Warehouse]),
        (r"/internal/v1/llm/.*", &[Llm]),
        (r"/internal/v1/traffic/records", &[Llm]),
    ];
    rules
        .into_iter()
        .map(|(pattern, callers)| {
            (
                Regex::new(&format!("^(?:{pattern})$")).expect("internal route"),
                callers,
            )
        })
        .collect()
});

/// `InternalApi.isInternalPath`.
#[must_use]
pub(crate) fn is_internal_path(path: &str) -> bool {
    path == "/internal" || path.starts_with("/internal/")
}

/// The callers a path accepts.
#[must_use]
pub(crate) fn callers_for(path: &str) -> &'static [Caller] {
    ROUTES
        .iter()
        .find(|(regex, _)| regex.is_match(path))
        .map_or(&[Warehouse], |(_, callers)| *callers)
}

/// `ServiceTokenGuard`: the SHA-256 of each configured (non-blank) token.
#[derive(Debug, Clone)]
pub(crate) struct ServiceTokenGuard {
    digests: Vec<(Caller, [u8; 32])>,
}

/// The guard's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Disabled,
    Rejected,
    Accepted,
}

impl ServiceTokenGuard {
    #[must_use]
    pub(crate) fn new(tokens: &ServiceTokens) -> Self {
        let mut digests = Vec::new();
        for (caller, token) in [
            (Warehouse, &tokens.warehouse),
            (Payment, &tokens.payment),
            (Notification, &tokens.notification),
            (Llm, &tokens.llm),
            (Delivery, &tokens.delivery),
        ] {
            if !crate::validation::is_blank(token) {
                digests.push((caller, Sha256::digest(token.as_bytes()).into()));
            }
        }
        ServiceTokenGuard { digests }
    }

    /// `check`: every enabled accepted caller is compared, in constant time.
    #[must_use]
    pub(crate) fn check(&self, accepted: &[Caller], presented: Option<&[u8]>) -> Decision {
        let presented: Option<[u8; 32]> = presented
            .filter(|token| !token.is_empty())
            .map(|token| Sha256::digest(token).into());
        let mut enabled = false;
        let mut matched = false;
        for (caller, digest) in &self.digests {
            if accepted.contains(caller) {
                enabled = true;
                if let Some(presented) = &presented {
                    matched |= bool::from(digest.ct_eq(presented));
                }
            }
        }
        if !enabled {
            Decision::Disabled
        } else if matched {
            Decision::Accepted
        } else {
            Decision::Rejected
        }
    }
}

/// The path Tomcat maps servlet filters with: decoded, dot segments removed.
#[must_use]
pub(crate) fn mapping_path(path: &str) -> String {
    let decoded = crate::firewall::percent_decode(path, false).unwrap_or_else(|| path.to_owned());
    let mut segments: Vec<&str> = Vec::new();
    for segment in decoded.split('/').skip(1) {
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    format!("/{}", segments.join("/"))
}

/// The filter: `None` lets the request through. It is registered for `/internal` and
/// `/internal/*` (matched on the normalised path) and skips itself unless the raw path is
/// internal too.
#[must_use]
pub(crate) fn filter(
    guard: &ServiceTokenGuard,
    path: &str,
    headers: &HeaderMap,
) -> Option<Response> {
    if !is_internal_path(path) || !is_internal_path(&mapping_path(path)) {
        return None;
    }
    let presented = headers
        .get(TOKEN_HEADER)
        .map(axum::http::HeaderValue::as_bytes);
    match guard.check(callers_for(path), presented) {
        Decision::Disabled => Some(error::filter_error(StatusCode::NOT_FOUND, "Not found")),
        Decision::Rejected => Some(error::filter_error(
            StatusCode::UNAUTHORIZED,
            "Invalid service token",
        )),
        Decision::Accepted => None,
    }
}

/// `InternalJwksController`.
pub(crate) fn routes(routes: &mut Routes) {
    routes.route(
        Method::GET,
        "/internal/v1/jwks.json",
        Access::ServiceToken,
        jwks,
    );
    // The service-token filter guards every `/internal/**` path; the URL rules permit them.
    routes.rule(&[], "/internal/{*rest}", Access::ServiceToken);
}

async fn jwks(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !crate::body::accepts_json(&headers) {
        return crate::body::not_acceptable().render("");
    }
    crate::error::response(StatusCode::OK, &state.jwt.jwks())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_pick_the_first_full_match() {
        assert_eq!(callers_for("/internal/v1/orders/12/payment"), &[Payment]);
        assert_eq!(
            callers_for("/internal/v1/orders/12"),
            &[Warehouse, Payment, Delivery]
        );
        assert_eq!(callers_for("/internal/v1/jwks.json").len(), 4);
        assert_eq!(callers_for("/internal/v1/jwksxjson"), &[Warehouse]);
        assert_eq!(callers_for("/internal/v1/orders/12/x"), &[Warehouse]);
        assert!(!is_internal_path("/internalx"));
        assert_eq!(mapping_path("/internal/../api/x"), "/api/x");
        assert_eq!(
            mapping_path("/internal/v1/./jwks.json"),
            "/internal/v1/jwks.json"
        );
    }

    #[test]
    fn blank_tokens_disable_their_callers() {
        let guard = ServiceTokenGuard::new(&ServiceTokens {
            warehouse: "w".into(),
            payment: "  ".into(),
            notification: "n".into(),
            llm: "".into(),
            delivery: "".into(),
        });
        assert_eq!(guard.check(&[Payment], Some(b"w")), Decision::Disabled);
        assert_eq!(guard.check(&[Warehouse], None), Decision::Rejected);
        assert_eq!(guard.check(&[Warehouse], Some(b"")), Decision::Rejected);
        assert_eq!(
            guard.check(&[Warehouse, Payment], Some(b"w")),
            Decision::Accepted
        );
        assert_eq!(guard.check(&[Warehouse], Some(b"n")), Decision::Rejected);
    }

    fn guard() -> ServiceTokenGuard {
        ServiceTokenGuard::new(&ServiceTokens {
            warehouse: "w-token".into(),
            payment: "p-token".into(),
            notification: "".into(),
            llm: "".into(),
            delivery: "".into(),
        })
    }

    fn token(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(TOKEN_HEADER, axum::http::HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn every_internal_route_names_its_callers() {
        assert_eq!(
            callers_for("/internal/v1/events"),
            &[Warehouse, Payment, Notification, Delivery]
        );
        assert_eq!(callers_for("/internal/v1/webhooks/export"), &[Notification]);
        assert_eq!(callers_for("/internal/v1/inventory/levels"), &[Warehouse]);
        assert_eq!(callers_for("/internal/v1/inventory/export"), &[Warehouse]);
        assert_eq!(
            callers_for("/internal/v1/orders/by-reservation/abc-1"),
            &[Warehouse]
        );
        // The digit rule needs digits.
        assert_eq!(callers_for("/internal/v1/orders/x/payment"), &[Warehouse]);
        assert_eq!(callers_for("/internal/v1/orders/"), &[Warehouse]);
        assert_eq!(callers_for("/internal/v1/events/"), &[Warehouse]);
    }

    #[test]
    fn internal_paths_start_with_the_internal_segment() {
        assert!(is_internal_path("/internal"));
        assert!(is_internal_path("/internal/"));
        assert!(is_internal_path("/internal/v1/events"));
        assert!(!is_internal_path("/Internal/v1"));
        assert!(!is_internal_path("/api/internal/x"));
        assert!(!is_internal_path(""));
    }

    #[test]
    fn mapping_paths_decode_and_resolve_dot_segments() {
        assert_eq!(mapping_path("/"), "/");
        assert_eq!(mapping_path("/a/b/../../.."), "/");
        assert_eq!(mapping_path("/%69nternal/v1"), "/internal/v1");
        assert_eq!(mapping_path("/internal/%2e%2e/api"), "/api");
        assert_eq!(mapping_path("/a//b"), "/a//b");
        assert_eq!(mapping_path("/a/%zz"), "/a/%zz");
    }

    #[test]
    fn the_filter_answers_404_401_or_lets_through() {
        let guard = guard();
        let none = HeaderMap::new();
        assert!(filter(&guard, "/api/v1/products", &none).is_none());
        // A raw internal path that normalises elsewhere is not filtered.
        assert!(filter(&guard, "/internal/../api/v1/products", &none).is_none());
        assert_eq!(
            filter(&guard, "/internal/v1/events", &none)
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            filter(&guard, "/internal/v1/events", &token("nope"))
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(filter(&guard, "/internal/v1/events", &token("p-token")).is_none());
        assert!(filter(&guard, "/internal/v1/orders/1/payment", &token("w-token")).is_some());
        // Only the notification service may export webhooks, and it has no token.
        assert_eq!(
            filter(&guard, "/internal/v1/webhooks/export", &token("w-token"))
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn tokens_are_compared_exactly() {
        let guard = guard();
        assert_eq!(
            guard.check(&[Warehouse], Some(b"w-token ")),
            Decision::Rejected
        );
        assert_eq!(
            guard.check(&[Warehouse], Some(b"W-TOKEN")),
            Decision::Rejected
        );
        assert_eq!(guard.check(&[], Some(b"w-token")), Decision::Disabled);
        // A token with surrounding blanks is kept as configured.
        let padded = ServiceTokenGuard::new(&ServiceTokens {
            warehouse: " w ".into(),
            payment: "".into(),
            notification: "".into(),
            llm: "".into(),
            delivery: "".into(),
        });
        assert_eq!(padded.check(&[Warehouse], Some(b" w ")), Decision::Accepted);
        assert_eq!(padded.check(&[Warehouse], Some(b"w")), Decision::Rejected);
    }
}
