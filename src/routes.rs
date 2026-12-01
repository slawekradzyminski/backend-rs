//! The HTTP front: the Java backend's filter chain as one middleware ([`pipeline`]), the route
//! table behind Spring MVC's 404, 405 and `OPTIONS` answers, and the router.
//!
//! Order of the Java chain, each step observed on the v3.25.2 image:
//!
//! 1. Tomcat rejects malformed request targets (HTML 400) and `CONNECT` (501).
//! 2. `CorrelationFilter` keeps or generates `X-Request-Id` and returns it on every response
//!    from here on.
//! 3. Tomcat refuses `TRACE` (405 `/error` body, no security headers).
//! 4. `ServiceTokenFilter` guards `/internal/**` (401 or 404 text block, no security headers).
//! 5. `StrictHttpFirewall` rejects odd methods and unnormalised or suspiciously encoded paths
//!    (400 `/error` body, no security headers).
//! 6. Spring Security adds its headers to everything below; `CorsFilter` answers preflights and
//!    refuses foreign origins; the default `LogoutFilter` redirects `/logout`; `JwtTokenFilter`
//!    authenticates a `Bearer` token (401 text block when invalid, even on public endpoints;
//!    500 for a deleted user); the URL rules answer 401 or 403 before any body is read.
//! 7. Tomcat's lazy parameter parsing fails on an invalid query escape: the filter's catch-all
//!    500 text block.
//! 8. Spring MVC: a handler; `OPTIONS` answered from the mappings; a known path with another
//!    method 405 with `Allow`; anything else 404 `Resource not found`.
//!
//! Tomcat closes the connection after 400, 408, 411, 413, 414, 500, 501 and 503
//! (`Connection: close`).

use std::net::SocketAddr;

use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;

use crate::AppState;
use crate::correlation::{self, REQUEST_ID_HEADER, TRACEPARENT_HEADER};
use crate::error::{self, ApiError, INTERNAL_ERROR, Pending, RESOURCE_NOT_FOUND};
use crate::firewall;
use crate::internal;
use crate::ratelimit::Client;
use crate::routing::{Access, Routes};
use crate::security::{self, Principal};

fn join(methods: &[Method], separator: &str) -> String {
    methods
        .iter()
        .map(Method::as_str)
        .collect::<Vec<_>>()
        .join(separator)
}

/// Spring MVC's answer when no handler took the request (axum's fallback and its
/// method-not-allowed fallback both end here).
fn unmatched(state: &AppState, method: &Method, path: &str) -> Response {
    if path == crate::graphql::PATH {
        return crate::graphql::unmatched(method);
    }
    let Some(methods) = state.routes.allowed(path) else {
        return crate::error::message(StatusCode::NOT_FOUND, RESOURCE_NOT_FOUND);
    };
    if method == Method::OPTIONS {
        // `HttpOptionsHandler`: the declared methods, HEAD with GET, and OPTIONS.
        let mut allow = methods.clone();
        if allow.contains(&Method::GET) && !allow.contains(&Method::HEAD) {
            let at = allow.iter().position(|m| m == Method::GET).unwrap_or(0) + 1;
            allow.insert(at, Method::HEAD);
        }
        if !allow.contains(&Method::OPTIONS) {
            allow.push(Method::OPTIONS);
        }
        let mut response = error::empty(StatusCode::OK);
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&join(&allow, ",")) {
            headers.insert(header::ALLOW, value);
        }
        headers.insert("accept-patch", HeaderValue::from_static(""));
        return response;
    }
    let effective = if method == Method::HEAD {
        &Method::GET
    } else {
        method
    };
    if methods.contains(effective) {
        // Another mapping should have taken it: two patterns match and the router picked the
        // other one. Every such pair must be registered on both paths.
        tracing::error!("No handler for {method} {path} although a mapping declares it");
        return crate::error::message(StatusCode::NOT_FOUND, RESOURCE_NOT_FOUND);
    }
    let mut response = crate::error::message(
        StatusCode::METHOD_NOT_ALLOWED,
        &format!("Method {method} is not supported for this endpoint"),
    );
    if let Ok(value) = HeaderValue::from_str(&join(&methods, ",")) {
        response.headers_mut().insert(header::ALLOW, value);
    }
    response
}

async fn fallback(State(state): State<AppState>, request: Request) -> Response {
    let mut response = unmatched(&state, request.method(), request.uri().path());
    response.extensions_mut().insert(crate::traffic::Unmatched);
    response
}

fn closes_connection(status: StatusCode) -> bool {
    matches!(
        status.as_u16(),
        400 | 408 | 411 | 413 | 414 | 500 | 501 | 503
    )
}

/// The Java filter chain in front of every handler (see the module documentation).
pub(crate) async fn pipeline(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = if let Some(rejected) = firewall::tomcat(request.method(), request.uri()) {
        rejected
    } else {
        // `http.server.requests` observes everything Tomcat hands to the filter chain.
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        let started = std::time::Instant::now();
        let metrics = std::sync::Arc::clone(&state.metrics);
        let response = correlated(state, request, next).await;
        metrics.record(&method, &path, &response, started.elapsed());
        response
    };
    if closes_connection(response.status()) {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

async fn correlated(state: AppState, request: Request, next: Next) -> Response {
    let (request_id, traceparent) = {
        let header_text = |name: &str| {
            request
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        (
            header_text(REQUEST_ID_HEADER),
            header_text(TRACEPARENT_HEADER),
        )
    };
    let name = format!("http {}", request.method().as_str().to_ascii_lowercase());
    let scope =
        correlation::for_request(request_id.as_deref(), traceparent.as_deref(), name.clone());
    let id = scope.ids.request_id.clone();
    let path = request.uri().path().to_owned();
    let capture = state.traffic.may_capture(&path);
    let (request, seen) = if capture {
        let (parts, body) = request.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap_or_default();
        let seen = (
            parts.method.clone(),
            parts.uri.query().map(str::to_owned),
            parts.headers.clone(),
            bytes.to_vec(),
        );
        // `ContentCachingRequestWrapper` keeps only the bytes something read: without
        // Logbook buffering, a request refused before its handler read the body is recorded
        // with none.
        let read = (!state.config.logging.logbook_buffers_bodies())
            .then(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let body = match &read {
            Some(flag) => axum::body::Body::new(ReadMarker {
                inner: http_body_util::Full::new(bytes),
                read: std::sync::Arc::clone(flag),
            }),
            None => axum::body::Body::from(bytes),
        };
        (Request::from_parts(parts, body), Some((seen, read)))
    } else {
        (request, None)
    };
    let started = std::time::Instant::now();
    let traffic = std::sync::Arc::clone(&state.traffic);
    let mut response = if path == crate::graphql::PATH {
        let filters = state.clone();
        correlation::run(
            scope.clone(),
            crate::graphql::filter(&filters, request, |request| secured(state, request, next)),
        )
        .await
    } else {
        correlation::run(scope.clone(), secured(state, request, next)).await
    };
    if let Some(route) = response.extensions().get::<crate::metrics::RouteTemplate>() {
        correlation::rename_span(&scope, format!("{name} {}", route.0));
    }
    correlation::end_span(
        &scope,
        response
            .status()
            .is_server_error()
            .then_some(response.status().as_str()),
    );
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    if let Some(((method, query, request_headers, request_body), read)) = seen
        && let Some(handled) = response
            .extensions()
            .get::<crate::traffic::Handled>()
            .cloned()
    {
        let accept = request_headers
            .get(header::ACCEPT)
            .and_then(|value| value.to_str().ok());
        let with_body = crate::traffic::Traffic::captures_response_body(&path, accept);
        let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let sent_error = response
            .extensions()
            .get::<crate::traffic::SentError>()
            .is_some();
        let body_unread = response
            .extensions()
            .get::<crate::traffic::BodyUnread>()
            .is_some();
        let (parts, body) = response.into_parts();
        let (body, response_body) = if sent_error {
            (body, Some(Vec::new()))
        } else if with_body {
            let bytes = axum::body::to_bytes(body, usize::MAX)
                .await
                .unwrap_or_default();
            (axum::body::Body::from(bytes.clone()), Some(bytes.to_vec()))
        } else {
            (body, None)
        };
        traffic.capture(crate::traffic::Exchange {
            method,
            raw_path: path,
            query,
            request_headers,
            request_body: match read {
                Some(flag) if body_unread || !flag.load(std::sync::atomic::Ordering::Relaxed) => {
                    Vec::new()
                }
                _ => request_body,
            },
            status: parts.status.as_u16(),
            response_headers: {
                let mut headers = parts.headers.clone();
                if sent_error {
                    headers.remove(header::CONTENT_TYPE);
                }
                headers
            },
            response_body,
            duration_ms,
            owner: handled.owner,
        });
        response = Response::from_parts(parts, body);
    }
    response
}

pin_project_lite::pin_project! {
    /// A buffered request body that notes whether anything polled it.
    struct ReadMarker {
        #[pin]
        inner: http_body_util::Full<axum::body::Bytes>,
        read: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
}

impl http_body::Body for ReadMarker {
    type Data = axum::body::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.project();
        this.read.store(true, std::sync::atomic::Ordering::Relaxed);
        this.inner.poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

async fn secured(state: AppState, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    if let Some(rejected) = firewall::trace(&method, &path) {
        return rejected;
    }
    // ServiceTokenFilter sits in front of Spring Security (and its firewall).
    if let Some(rejected) = internal::filter(&state.service_tokens, &path, request.headers()) {
        return rejected;
    }
    if let Some(rejected) = firewall::strict(&method, &path) {
        return rejected;
    }
    let mut response = match security::cors(&state.config, &method, &path, request.headers()) {
        security::Cors::Respond(response) => response,
        security::Cors::Continue(cors_headers) => {
            let mut response = authenticated(&state, request, next, &method, &path).await;
            for (name, value) in cors_headers {
                response.headers_mut().insert(name, value);
            }
            response
        }
    };
    security::add_headers(&mut response, &path);
    response
}

/// From Spring Security's `LogoutFilter` to the handler.
async fn authenticated(
    state: &AppState,
    mut request: Request,
    next: Next,
    method: &Method,
    path: &str,
) -> Response {
    if let Some(redirect) = security::logout_filter(&state.config, method, path, request.headers())
    {
        return redirect;
    }
    let principal = match security::authenticate(&state.jwt, &state.pool, request.headers()).await {
        Err(failure) => return failure.response(),
        Ok(principal) => principal,
    };
    if let Some(denied) = security::authorize(&state.routes, method, path, &principal) {
        return denied;
    }
    if request
        .uri()
        .query()
        .is_some_and(|query| !firewall::query_decodes(query))
    {
        tracing::error!("Unexpected error while processing {method} {path}");
        return error::filter_error(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR);
    }
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let client = Client::from_request(
        request.headers(),
        peer,
        state.config.trusts_forwarded_headers(),
    );
    request.extensions_mut().insert::<Principal>(principal);
    request.extensions_mut().insert::<Client>(client);
    let html = error::prefers_html(request.headers());
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let owner = request
        .extensions()
        .get::<Principal>()
        .and_then(Principal::user)
        .map(|user| user.username.clone());
    let response = next.run(request).await;
    let unmatched = response
        .extensions()
        .get::<crate::traffic::Unmatched>()
        .is_some();
    let template = response
        .extensions()
        .get::<crate::metrics::RouteTemplate>()
        .cloned();
    let assigned = response
        .extensions()
        .get::<crate::traffic::Owner>()
        .cloned();
    // Spring Boot's error page is written by the error dispatch, after the traffic filter took
    // its copy (`sendError`): the capture sees the status without a body or content type.
    let sent_error = matches!(
        response.extensions().get::<Pending>(),
        Some(Pending(ApiError::BootError(_)))
    );
    let body_unread = match response.extensions().get::<Pending>() {
        // Spring reads the body of an unsupported but valid media type (and of none) before
        // it refuses; a content type that does not parse is refused unread.
        Some(Pending(ApiError::Custom(status, _))) => {
            *status == axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE
                && content_type
                    .as_deref()
                    .is_some_and(|value| !crate::body::parses_as_media_type(value))
        }
        Some(Pending(ApiError::Argument(message))) => crate::params::is_conversion_error(message),
        _ => false,
    };
    let mut response = match response.extensions().get::<Pending>() {
        // `BasicErrorController.errorHtml` answers browsers with the Whitelabel page.
        Some(Pending(ApiError::BootError(status))) if html => error::whitelabel(*status),
        Some(Pending(failure)) => failure.render(path),
        None => response,
    };
    if let Some(template) = template {
        response.extensions_mut().insert(template);
    }
    if let Some(assigned) = assigned {
        response.extensions_mut().insert(assigned);
    }
    if sent_error {
        response.extensions_mut().insert(crate::traffic::SentError);
    }
    if body_unread {
        response.extensions_mut().insert(crate::traffic::BodyUnread);
    }
    if !unmatched {
        // `TrafficOwner`: a handler ran; the capture after the response needs the user (the
        // handler's own choice first, as the sign-in assigns the verified user).
        let owner = response
            .extensions()
            .get::<crate::traffic::Owner>()
            .map(|owner| owner.0.clone())
            .or(owner);
        response
            .extensions_mut()
            .insert(crate::traffic::Handled { owner });
    }
    response
}

/// Every declaration of the application ([`crate::routing`]): the handlers and URL rules of
/// each module, then the URL rules of paths whose handlers belong to later slices.
#[must_use]
pub(crate) fn routes(config: &crate::config::Config) -> Routes {
    let mut routes = Routes::new();
    crate::actuator::routes(config, &mut routes);
    crate::users::routes(&mut routes);
    crate::mfa::routes(&mut routes);
    crate::password_reset::routes(&mut routes);
    crate::email::routes(&mut routes);
    crate::catalog::routes(&mut routes);
    crate::cart::routes(&mut routes);
    crate::orders::routes(&mut routes);
    crate::events::routes(&mut routes);
    crate::webhooks::routes(&mut routes);
    crate::ollama::routes(&mut routes);
    crate::graphql::routes(&mut routes);
    crate::openapi::routes(&mut routes);
    crate::traffic::routes(&mut routes, config.traffic.legacy_public_access);
    crate::qr::routes(&mut routes);
    internal::routes(&mut routes);
    chain_rules(&mut routes);
    routes
}

/// The rest of `WebSecurityConfig`: rules for paths without a ported handler yet (each moves to
/// its module with the slice that ports it) and the prefix rules that guard unmapped paths.
fn chain_rules(routes: &mut Routes) {
    use Access::{Admin, Public};
    for path in [
        "/v3/api-docs",
        "/v3/api-docs.yaml",
        "/v3/api-docs/{*rest}",
        "/swagger-ui/{*rest}",
        "/swagger-resources/{*rest}",
        "/webjars/{*rest}",
        "/api/v1/ws-traffic/{*rest}",
    ] {
        routes.rule(&[], path, Public);
    }
    routes.rule(&[], "/api/v1/admin/{*rest}", Admin);
    routes.rule(&[Method::PUT], "/api/v1/orders/{id}/status", Admin);
    routes.rule(&[Method::GET], "/api/v1/orders/admin", Admin);
}

/// The whole application behind [`pipeline`]. Handler errors ([`crate::error::ApiError`]) are
/// rendered in the profile's JSON style by the pipeline.
pub fn router(state: &AppState) -> Router {
    let (routes, table) = routes(&state.config).build();
    let state = state.with_routes(table);
    let inner = routes
        .fallback(fallback)
        .method_not_allowed_fallback(fallback)
        .layer(catch_panics())
        .with_state(state.clone());
    // The pipeline wraps the whole router rather than each route: a route's method router adds
    // its own `Allow` header to whatever its fallback answers, including firewall rejections.
    Router::new()
        .fallback_service(inner)
        .layer(middleware::from_fn_with_state(state, pipeline))
}

/// A panicking handler ends like an unhandled `RuntimeException` in Java: `JwtTokenFilter`'s
/// catch-all 500 text block, inside the pipeline (so the security headers, `X-Request-Id` and
/// `Connection: close` are added). The panic itself is logged by the hook of
/// [`crate::logging::install_panic_hook`].
#[must_use]
pub(crate) fn catch_panics()
-> tower_http::catch_panic::CatchPanicLayer<fn(Box<dyn std::any::Any + Send + 'static>) -> Response>
{
    fn respond(_panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
        error::filter_error(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR)
    }
    tower_http::catch_panic::CatchPanicLayer::custom(
        respond as fn(Box<dyn std::any::Any + Send + 'static>) -> Response,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panic_now() -> &'static str {
        panic!("handler failed")
    }

    #[tokio::test]
    async fn a_panicking_handler_answers_the_filter_500() {
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let app: Router = Router::new()
            .route("/boom", axum::routing::get(|| async { panic_now() }))
            .layer(catch_panics());
        let response = app
            .oneshot(
                axum::http::Request::get("/boom")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response.headers()[header::CONTENT_TYPE], error::FILTER_JSON);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, error::filter_body(INTERNAL_ERROR).as_bytes());
    }

    #[test]
    fn every_route_has_exactly_one_rule_and_it_applies() {
        use crate::config::Config;
        for profile in ["local", "aitesters", "local,server"] {
            let config = Config::from_vars(
                [("SPRING_PROFILES_ACTIVE".to_owned(), profile.to_owned())].into(),
            )
            .unwrap();
            let (_, table) = routes(&config).build();
            let mut seen: Vec<(Option<&Method>, &str)> = Vec::new();
            for (method, pattern, access) in table.mounted() {
                assert!(
                    !seen.contains(&(method, pattern)),
                    "{method:?} {pattern} is declared twice"
                );
                seen.push((method, pattern));
                let sample = pattern
                    .replace("/**", "/sample")
                    .split('/')
                    .map(|s| if s.starts_with('{') { "sample" } else { s })
                    .collect::<Vec<_>>()
                    .join("/");
                let method = method.cloned().unwrap_or(Method::GET);
                assert_eq!(
                    table.access(&method, &sample).0,
                    access.rule(),
                    "{method} {pattern}: another rule shadows the declared {access:?}"
                );
            }
        }
    }

    #[test]
    fn the_application_table_guards_the_key_paths() {
        use crate::config::Config;
        use crate::routing::Rule::{Admin, AdminOrSelf, Authenticated, PermitAll};
        let config =
            Config::from_vars([("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into())
                .unwrap();
        let (_, table) = routes(&config).build();
        for (method, path, rule) in [
            (Method::POST, "/api/v1/users/signin", PermitAll),
            (Method::POST, "/api/v1/users/signup", PermitAll),
            (Method::POST, "/api/v1/users/refresh", PermitAll),
            (Method::POST, "/api/v1/users/password/forgot", PermitAll),
            (Method::POST, "/api/v1/users/signin/2fa", PermitAll),
            (Method::GET, "/api/v1/users/me", Authenticated),
            (Method::GET, "/api/v1/users", Authenticated),
            (Method::DELETE, "/api/v1/users/bob", Admin),
            (Method::GET, "/api/v1/admin/anything", Admin),
            (Method::POST, "/api/v1/admin/products/import", Admin),
            (Method::PUT, "/api/v1/orders/7/status", Admin),
            (Method::GET, "/api/v1/orders/admin", Admin),
            (Method::GET, "/internal/v1/events", PermitAll),
            (Method::POST, "/internal/v1/unknown", PermitAll),
            (Method::GET, "/v3/api-docs/x", PermitAll),
            (Method::GET, "/swagger-ui/index.html", PermitAll),
            (Method::GET, "/actuator/health", PermitAll),
            (Method::GET, "/actuator/health/liveness", PermitAll),
            (Method::GET, "/actuator/prometheus", PermitAll),
            (Method::GET, "/actuator/env", Admin),
            (Method::POST, "/api/v1/ollama/chat", Authenticated),
            (Method::GET, "/no/such/path", Authenticated),
        ] {
            assert_eq!(table.access(&method, path).0, rule, "{method} {path}");
        }
        assert_eq!(
            table.access(&Method::PUT, "/api/v1/users/bob"),
            (AdminOrSelf, Some("bob"))
        );
        // A literal path is not a username.
        assert_eq!(
            table
                .access(&Method::PUT, "/api/v1/users/chat-system-prompt")
                .0,
            Authenticated
        );
    }

    #[test]
    fn allow_lists_follow_spring_registration_order() {
        use crate::config::Config;
        let config =
            Config::from_vars([("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into())
                .unwrap();
        let (_, table) = routes(&config).build();
        let allow = |path: &str| table.allowed(path).map(|methods| join(&methods, ","));
        assert_eq!(
            allow("/api/v1/users/signin").as_deref(),
            Some("GET,POST,PUT,DELETE")
        );
        assert_eq!(
            allow("/api/v1/users/signup").as_deref(),
            Some("GET,PUT,DELETE,POST")
        );
        assert_eq!(
            allow("/api/v1/users/tool-system-prompt").as_deref(),
            Some("PUT,GET,DELETE")
        );
        assert_eq!(allow("/definitely/not/here"), None);
    }

    #[test]
    fn errors_that_close_the_connection() {
        for code in [400, 408, 411, 413, 414, 500, 501, 503] {
            assert!(
                closes_connection(StatusCode::from_u16(code).unwrap()),
                "{code}"
            );
        }
        for code in [200, 401, 403, 404, 405, 409, 429, 502, 504] {
            assert!(
                !closes_connection(StatusCode::from_u16(code).unwrap()),
                "{code}"
            );
        }
        assert_eq!(join(&[Method::GET, Method::HEAD], ", "), "GET, HEAD");
        assert_eq!(join(&[], ","), "");
    }
}
