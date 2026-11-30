//! The Spring Security part of the filter chain (`WebSecurityConfig`, `JwtTokenFilter`):
//! the caller ([`Principal`]), the URL authorization rules evaluated before any body is read,
//! and the headers Spring Security and the CORS filter add to every response.

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

use sqlx::PgPool;

use crate::config::Config;
use crate::error::{
    self, ACCESS_DENIED, DATABASE_UNAVAILABLE, INTERNAL_ERROR, INVALID_TOKEN, UNAUTHORIZED,
};
use crate::jwt::JwtKeys;

/// `com.awesome.testing.dto.user.Role`. The discriminants are the ordinals stored in
/// `user_entity_roles.roles` and must never change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i16)]
pub enum Role {
    Admin = 0,
    Client = 1,
    Warehouse = 2,
}

impl Role {
    /// The authority name (`ROLE_ADMIN`, ...), as JSON and the JWT `auth` claim carry it.
    #[must_use]
    pub fn authority(self) -> &'static str {
        match self {
            Role::Admin => "ROLE_ADMIN",
            Role::Client => "ROLE_CLIENT",
            Role::Warehouse => "ROLE_WAREHOUSE",
        }
    }

    #[must_use]
    pub fn from_ordinal(ordinal: i16) -> Option<Self> {
        match ordinal {
            0 => Some(Role::Admin),
            1 => Some(Role::Client),
            2 => Some(Role::Warehouse),
            _ => None,
        }
    }
}

/// An authenticated user (`CustomPrincipal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub username: String,
    pub roles: Vec<Role>,
}

impl User {
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.roles.contains(&Role::Admin)
    }
}

/// The caller of a request, stored in the request extensions by the pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Principal {
    #[default]
    Anonymous,
    User(User),
}

impl Principal {
    #[must_use]
    pub fn user(&self) -> Option<&User> {
        match self {
            Principal::Anonymous => None,
            Principal::User(user) => Some(user),
        }
    }

    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        matches!(self, Principal::User(_))
    }
}

/// The token of `Authorization: Bearer <token>` (exact, case-sensitive prefix); any other
/// scheme leaves the request anonymous.
#[must_use]
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?;
    let token = value.as_bytes().strip_prefix(b"Bearer ")?;
    // Tomcat decodes header bytes as ISO-8859-1; a token is ASCII when it is valid at all.
    Some(std::str::from_utf8(token).unwrap_or("\u{FFFD}"))
}

/// `JwtTokenFilter` with `JwtTokenProvider.getAuthentication`: no token stays anonymous; an
/// invalid, expired or revoked (`ver` differs from the user's `token_version`) token is 401
/// `Invalid or expired token`, even on public endpoints. A valid signature whose subject no
/// longer exists throws `UsernameNotFoundException`, which is not a `CustomException`: the
/// catch-all answers 500 `Internal server error` (the course's stale-JWT bug, kept). Roles come
/// from the database.
pub async fn authenticate(
    jwt: &JwtKeys,
    pool: &PgPool,
    headers: &HeaderMap,
) -> Result<Principal, AuthFailure> {
    let Some(token) = bearer_token(headers) else {
        return Ok(Principal::Anonymous);
    };
    let claims = jwt.verify(token).ok_or(AuthFailure::InvalidToken)?;
    // `getSubject` throws RequiredTypeException; no subject is a user that is not found.
    let Some(Ok(subject)) = claims.subject else {
        return Err(AuthFailure::Internal);
    };
    let user = match crate::users::store::find_by_sign_in_name(pool, &subject).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            tracing::error!("Unexpected error while authenticating: User '{subject}' not found");
            return Err(AuthFailure::Internal);
        }
        Err(error) if crate::db::is_unavailable(&error) => {
            tracing::warn!("Database unavailable while authenticating: {error}");
            return Err(AuthFailure::DatabaseUnavailable);
        }
        Err(error) => {
            tracing::error!("Unexpected error while authenticating: {error}");
            return Err(AuthFailure::Internal);
        }
    };
    if user.token_version != claims.version {
        return Err(AuthFailure::InvalidToken);
    }
    Ok(Principal::User(User {
        username: subject,
        roles: user.roles,
    }))
}

/// Why `JwtTokenFilter` stopped a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    /// A bad signature, a malformed or expired token, or a stale token version: 401.
    InvalidToken,
    /// The catch-all: 500 `Internal server error`.
    Internal,
    /// `DatabaseUnavailable.isCause`: 503 `Database unavailable`.
    DatabaseUnavailable,
}

impl AuthFailure {
    /// The filter's text-block response.
    #[must_use]
    pub fn response(self) -> Response {
        match self {
            AuthFailure::InvalidToken => {
                error::filter_error(StatusCode::UNAUTHORIZED, INVALID_TOKEN)
            }
            AuthFailure::Internal => {
                error::filter_error(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR)
            }
            AuthFailure::DatabaseUnavailable => {
                error::filter_error(StatusCode::SERVICE_UNAVAILABLE, DATABASE_UNAVAILABLE)
            }
        }
    }
}

/// `WebSecurityConfig.ALLOWED_ENDPOINTS` (any method).
const ALLOWED_ENDPOINTS: [&str; 17] = [
    "/api/v1/users/signin",
    "/api/v1/users/signin/2fa",
    "/api/v1/users/signup",
    "/api/v1/users/refresh",
    "/api/v1/users/password/forgot",
    "/api/v1/users/password/reset",
    "/v3/api-docs",
    "/v3/api-docs.yaml",
    "/v3/api-docs/**",
    "/swagger-ui/**",
    "/swagger-resources/**",
    "/webjars/**",
    "/actuator/health",
    "/actuator/health/**",
    "/actuator/info",
    "/actuator/prometheus",
    "/api/v1/ws-traffic/**",
];

/// What a URL rule requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    PermitAll,
    Admin,
    Authenticated,
    AdminOrSelf,
}

/// Spring's `PathPattern` matching for the patterns the rules use: literal segments, `{var}`
/// (one non-empty segment) and a trailing `/**` (zero or more segments).
#[must_use]
pub fn path_matches(pattern: &str, path: &str) -> bool {
    path_variables(pattern, path).is_some()
}

/// Like [`path_matches`], returning the `{var}` values.
#[must_use]
pub fn path_variables<'a>(pattern: &'a str, path: &'a str) -> Option<Vec<(&'a str, &'a str)>> {
    let mut variables = Vec::new();
    let (pattern, rest_wildcard) = match pattern.strip_suffix("/**") {
        Some(prefix) => (prefix, true),
        None => (pattern, false),
    };
    let pattern_segments: Vec<&str> = pattern.split('/').skip(1).collect();
    let pattern_segments = if pattern.is_empty() {
        Vec::new()
    } else {
        pattern_segments
    };
    let path_segments: Vec<&str> = path.split('/').skip(1).collect();
    if path_segments.len() < pattern_segments.len() {
        return None;
    }
    if !rest_wildcard && path_segments.len() != pattern_segments.len() {
        return None;
    }
    for (expected, actual) in pattern_segments.iter().zip(&path_segments) {
        if let Some(name) = expected
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
        {
            if actual.is_empty() {
                return None;
            }
            variables.push((name, *actual));
        } else if expected != actual {
            return None;
        }
    }
    Some(variables)
}

fn is_internal_path(path: &str) -> bool {
    crate::internal::is_internal_path(path)
}

fn is_api_docs(path: &str) -> bool {
    path == "/v3/api-docs" || path == "/v3/api-docs.yaml" || path.starts_with("/v3/api-docs/")
}

/// The first rule of `WebSecurityConfig.filterChain` that matches, with the `{username}` of
/// the `adminOrSelf` rule.
fn rule_for<'a>(config: &Config, method: &Method, path: &'a str) -> (Rule, Option<&'a str>) {
    if is_api_docs(path) {
        return (Rule::PermitAll, None);
    }
    if method == Method::GET && path == "/api/v1/graphiql" {
        return (Rule::PermitAll, None);
    }
    if ALLOWED_ENDPOINTS
        .iter()
        .any(|pattern| path_matches(pattern, path))
    {
        return (Rule::PermitAll, None);
    }
    if is_internal_path(path) {
        return (Rule::PermitAll, None);
    }
    if config.traffic.legacy_public_access && path_matches("/api/v1/traffic/**", path) {
        return (Rule::PermitAll, None);
    }
    if path_matches("/actuator/**", path) || path_matches("/api/v1/admin/**", path) {
        return (Rule::Admin, None);
    }
    let admin_rules: [(Method, &str); 6] = [
        (Method::POST, "/api/v1/products"),
        (Method::PUT, "/api/v1/products/{id}"),
        (Method::DELETE, "/api/v1/products/{id}"),
        (Method::PUT, "/api/v1/orders/{id}/status"),
        (Method::GET, "/api/v1/orders/admin"),
        (Method::DELETE, "/api/v1/users/{username}"),
    ];
    if admin_rules
        .iter()
        .any(|(rule_method, pattern)| rule_method == method && path_matches(pattern, path))
    {
        return (Rule::Admin, None);
    }
    if method == Method::PUT
        && (path == "/api/v1/users/chat-system-prompt"
            || path == "/api/v1/users/tool-system-prompt")
    {
        return (Rule::Authenticated, None);
    }
    if method == Method::PUT
        && let Some(variables) = path_variables("/api/v1/users/{username}", path)
    {
        return (
            Rule::AdminOrSelf,
            variables.first().map(|(_, value)| *value),
        );
    }
    (Rule::Authenticated, None)
}

/// The URL authorization of `WebSecurityConfig`: `None` lets the request through; otherwise the
/// entry point's 401 (anonymous caller) or the access-denied handler's 403, both as the filter
/// text block.
#[must_use]
pub fn authorize(
    config: &Config,
    method: &Method,
    path: &str,
    principal: &Principal,
) -> Option<Response> {
    let (rule, username) = rule_for(config, method, path);
    let allowed = match (rule, principal.user()) {
        (Rule::PermitAll, _) | (Rule::Authenticated, Some(_)) => true,
        (_, None) => false,
        (Rule::Admin, Some(user)) => user.is_admin(),
        (Rule::AdminOrSelf, Some(user)) => {
            // The path variable is matched decoded, as Spring's PathPattern does.
            let decoded = username.and_then(|name| crate::firewall::percent_decode(name, false));
            user.is_admin() || decoded.as_deref() == Some(user.username.as_str())
        }
    };
    if allowed {
        None
    } else if principal.is_authenticated() {
        Some(error::filter_error(StatusCode::FORBIDDEN, ACCESS_DENIED))
    } else {
        Some(error::filter_error(StatusCode::UNAUTHORIZED, UNAUTHORIZED))
    }
}

/// The response headers of Spring Security's `HeaderWriterFilter` (cache headers only when the
/// response has none) and the `Vary` headers of the CORS filter (not on `/internal/**`, which
/// has no CORS configuration).
pub fn add_headers(response: &mut Response, path: &str) {
    let headers = response.headers_mut();
    if !is_internal_path(path) {
        for vary in [
            "Origin",
            "Access-Control-Request-Method",
            "Access-Control-Request-Headers",
        ] {
            headers.append(header::VARY, HeaderValue::from_static(vary));
        }
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_XSS_PROTECTION, HeaderValue::from_static("0"));
    if !headers.contains_key(header::CACHE_CONTROL)
        && !headers.contains_key(header::EXPIRES)
        && !headers.contains_key(header::PRAGMA)
    {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-store, max-age=0, must-revalidate"),
        );
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    }
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
}

/// `scheme://host[:port]` of the request as Tomcat rebuilds it for absolute URLs (the port only
/// when it is not the scheme's default).
#[must_use]
pub fn request_base_url(config: &Config, headers: &HeaderMap) -> String {
    let (scheme, host, port) = request_origin(headers, config.trusts_forwarded_headers());
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host
    };
    if default_port(&scheme, None) == Some(port) {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

/// Spring Security's default `LogoutFilter` (left enabled by `WebSecurityConfig`): with CSRF
/// disabled, GET, POST, PUT and DELETE `/logout` redirect to `/login?logout` before any token is
/// read. Tomcat makes the location absolute.
#[must_use]
pub fn logout_filter(
    config: &Config,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Option<Response> {
    if path != "/logout"
        || ![Method::GET, Method::POST, Method::PUT, Method::DELETE].contains(method)
    {
        return None;
    }
    let location = format!("{}/login?logout", request_base_url(config, headers));
    let mut response = error::empty(StatusCode::FOUND);
    if let Ok(value) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    Some(response)
}

/// What Spring's `CorsFilter` decided before the rest of the chain runs.
#[derive(Debug)]
pub enum Cors {
    /// Go on; these headers go on whatever the request ends with.
    Continue(Vec<(HeaderName, HeaderValue)>),
    /// The filter answers itself: a preflight (200, empty) or `Invalid CORS request` (403).
    Respond(Response),
}

const CORS_METHODS: [&str; 6] = ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
const CORS_ALLOWED_HEADERS: [&str; 13] = [
    "Authorization",
    "Content-Type",
    "X-Requested-With",
    "X-Client-Session-Id",
    "Accept",
    "Cache-Control",
    "Last-Event-ID",
    "x-requested-with",
    "Idempotency-Key",
    "If-Match",
    "If-None-Match",
    "X-Request-Id",
    "traceparent",
];
const CORS_EXPOSED_HEADERS: &str = "Content-Type, X-Client-Session-Id, X-Requested-With, Cache-Control, Last-Event-ID, ETag, Idempotent-Replayed, Content-Disposition, X-Request-Id";

/// `CorsConfiguration.OriginPattern`: `*` matches anything, `:[*]` or `:[p1,p2]` a port list,
/// case-sensitive, trailing `/` ignored.
fn origin_matches(pattern: &str, origin: &str) -> bool {
    let pattern = pattern.trim();
    let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
    if pattern == "*" {
        return true;
    }
    let (base, ports) = match pattern.rfind(":[") {
        Some(at) if pattern.ends_with(']') => {
            let list = &pattern[at + 2..pattern.len() - 1];
            let valid = list == "*"
                || (!list.is_empty()
                    && list
                        .split(',')
                        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())));
            if valid {
                (&pattern[..at], Some(list))
            } else {
                (pattern, None)
            }
        }
        _ => (pattern, None),
    };
    let mut regex = String::from("^");
    for (index, piece) in base.split('*').enumerate() {
        if index > 0 {
            regex.push_str(".*");
        }
        regex.push_str(&regex::escape(piece));
    }
    match ports {
        Some("*") => regex.push_str(r"(:\d+)?"),
        Some(list) => {
            regex.push_str(":(");
            regex.push_str(&list.replace(',', "|"));
            regex.push(')');
        }
        None => {}
    }
    regex.push('$');
    regex::Regex::new(&regex).is_ok_and(|regex| regex.is_match(origin))
}

/// `scheme`, host and port of an `Origin` value (`UriComponentsBuilder.fromUriString`).
fn origin_parts(origin: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, rest) = origin.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(end) = authority.strip_prefix('[').and_then(|a| a.find(']')) {
        let host = &authority[..end + 2];
        let port = authority[end + 2..].strip_prefix(':');
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(port) => Some(port.parse().ok()?),
        None => None,
    };
    Some((scheme.to_owned(), host.to_owned(), port))
}

fn default_port(scheme: &str, port: Option<u16>) -> Option<u16> {
    port.or(match scheme.to_ascii_lowercase().as_str() {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    })
}

/// The request's own scheme, host and port (`getScheme`, `getServerName`, `getServerPort`),
/// honouring `X-Forwarded-*` when the server trusts them.
#[must_use]
pub fn request_origin(headers: &HeaderMap, trust_forwarded: bool) -> (String, String, u16) {
    let first = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let mut scheme = "http".to_owned();
    let mut host_header = first("host").unwrap_or_default();
    let mut forwarded_port = None;
    if trust_forwarded {
        if let Some(proto) = first("x-forwarded-proto") {
            scheme = proto.to_ascii_lowercase();
        }
        if let Some(host) = first("x-forwarded-host") {
            host_header = host;
        }
        forwarded_port = first("x-forwarded-port").and_then(|port| port.parse().ok());
    }
    let (host, port) = match origin_parts(&format!("{scheme}://{host_header}")) {
        Some((_, host, port)) => (host, port),
        None => (host_header.clone(), None),
    };
    let port = forwarded_port
        .or(port)
        .or_else(|| default_port(&scheme, None))
        .unwrap_or(80);
    (scheme, host, port)
}

fn invalid_cors() -> Response {
    let mut response = (StatusCode::FORBIDDEN, "Invalid CORS request").into_response();
    response.headers_mut().remove(header::CONTENT_TYPE);
    response
}

/// `CorsFilter` with `DefaultCorsProcessor` and the backend's configuration (none for
/// `/internal/**`).
#[must_use]
pub fn cors(config: &Config, method: &Method, path: &str, headers: &HeaderMap) -> Cors {
    let text = |name: &HeaderName| headers.get(name).and_then(|value| value.to_str().ok());
    let origin = text(&header::ORIGIN);
    let preflight = method == Method::OPTIONS
        && origin.is_some()
        && headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let empty = || error::empty(StatusCode::OK);
    if is_internal_path(path) {
        return if preflight {
            Cors::Respond(empty())
        } else {
            Cors::Continue(Vec::new())
        };
    }
    let Some(origin) = origin else {
        return Cors::Continue(Vec::new());
    };
    let (scheme, host, port) = request_origin(headers, config.trusts_forwarded_headers());
    if let Some((o_scheme, o_host, o_port)) = origin_parts(origin)
        && o_scheme == scheme
        && o_host == host
        && default_port(&o_scheme, o_port) == Some(port)
    {
        // Same origin: not a CORS request.
        return if preflight {
            Cors::Respond(empty())
        } else {
            Cors::Continue(Vec::new())
        };
    }
    if !crate::validation::has_text(origin) {
        return Cors::Respond(invalid_cors());
    }
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    if !config
        .cors_allowed_origin_patterns
        .iter()
        .flat_map(|patterns| patterns.split(','))
        .any(|pattern| origin_matches(pattern, trimmed))
    {
        return Cors::Respond(invalid_cors());
    }
    let requested_method = if preflight {
        text(&header::ACCESS_CONTROL_REQUEST_METHOD)
            .unwrap_or("")
            .to_owned()
    } else {
        method.as_str().to_owned()
    };
    if !CORS_METHODS.contains(&requested_method.as_str()) {
        return Cors::Respond(invalid_cors());
    }
    let mut allowed_headers: Vec<String> = Vec::new();
    if preflight {
        let requested: Vec<String> = headers
            .get_all(header::ACCESS_CONTROL_REQUEST_HEADERS)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        if !requested.is_empty() {
            let max = requested.len().min(CORS_ALLOWED_HEADERS.len());
            for name in &requested {
                if CORS_ALLOWED_HEADERS
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(name))
                {
                    allowed_headers.push(name.clone());
                }
                if allowed_headers.len() == max {
                    break;
                }
            }
            if allowed_headers.is_empty() {
                return Cors::Respond(invalid_cors());
            }
        }
    }
    let mut out: Vec<(HeaderName, HeaderValue)> = Vec::new();
    let mut push = |name: HeaderName, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            out.push((name, value));
        }
    };
    push(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    if preflight {
        push(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            &CORS_METHODS.join(","),
        );
        if !allowed_headers.is_empty() {
            push(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                &allowed_headers.join(", "),
            );
        }
    }
    push(header::ACCESS_CONTROL_EXPOSE_HEADERS, CORS_EXPOSED_HEADERS);
    push(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, "true");
    if preflight {
        push(header::ACCESS_CONTROL_MAX_AGE, "3600");
        let mut response = empty();
        for (name, value) in out {
            response.headers_mut().append(name, value);
        }
        return Cors::Respond(response);
    }
    Cors::Continue(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(legacy: bool) -> Config {
        let mut vars: HashMap<String, String> =
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into();
        if legacy {
            vars.insert("APP_TRAFFIC_LEGACY_PUBLIC_ACCESS".into(), "true".into());
        }
        Config::from_vars(vars).unwrap()
    }

    fn user(name: &str, roles: &[Role]) -> Principal {
        Principal::User(User {
            username: name.into(),
            roles: roles.to_vec(),
        })
    }

    fn status(config: &Config, method: &Method, path: &str, principal: &Principal) -> u16 {
        authorize(config, method, path, principal).map_or(200, |r| r.status().as_u16())
    }

    #[test]
    fn patterns_match_like_spring() {
        assert!(path_matches("/actuator/health/**", "/actuator/health"));
        assert!(path_matches("/actuator/health/**", "/actuator/health/"));
        assert!(path_matches("/actuator/health/**", "/actuator/health/a/b"));
        assert!(!path_matches("/actuator/health/**", "/actuator/healthz"));
        assert!(path_matches("/api/v1/products/{id}", "/api/v1/products/7"));
        assert!(!path_matches("/api/v1/products/{id}", "/api/v1/products/"));
        assert!(!path_matches(
            "/api/v1/products/{id}",
            "/api/v1/products/7/x"
        ));
        assert!(!path_matches(
            "/api/v1/users/signin",
            "/api/v1/users/signin/"
        ));
    }

    #[test]
    fn anonymous_callers_reach_only_public_endpoints() {
        let config = config(false);
        let anonymous = Principal::Anonymous;
        for path in [
            "/actuator/health",
            "/actuator/health/liveness",
            "/actuator/info",
            "/actuator/prometheus",
            "/api/v1/users/signin",
            "/v3/api-docs/swagger-config",
            "/swagger-ui/index.html",
            "/internal/v1/events",
            "/api/v1/ws-traffic/info",
        ] {
            assert_eq!(
                status(&config, &Method::GET, path, &anonymous),
                200,
                "{path}"
            );
        }
        for path in [
            "/nope",
            "/",
            "/actuator",
            "/actuator/env",
            "/api/v1/traffic/logs",
            "/ACTUATOR/health",
        ] {
            assert_eq!(
                status(&config, &Method::GET, path, &anonymous),
                401,
                "{path}"
            );
        }
        assert_eq!(
            status(&config, &Method::GET, "/api/v1/graphiql", &anonymous),
            200
        );
        assert_eq!(
            status(&config, &Method::POST, "/api/v1/graphiql", &anonymous),
            401
        );
        assert_eq!(
            status(
                &self::config(true),
                &Method::GET,
                "/api/v1/traffic/logs",
                &anonymous
            ),
            200
        );
    }

    #[test]
    fn admin_rules_answer_403_to_other_users() {
        let config = config(false);
        let client = user("client", &[Role::Client]);
        let admin = user("admin", &[Role::Admin]);
        for (method, path) in [
            (Method::GET, "/actuator/env"),
            (Method::GET, "/api/v1/admin/users/identity-issues"),
            (Method::POST, "/api/v1/products"),
            (Method::PUT, "/api/v1/products/1"),
            (Method::DELETE, "/api/v1/products/1"),
            (Method::PUT, "/api/v1/orders/1/status"),
            (Method::GET, "/api/v1/orders/admin"),
            (Method::DELETE, "/api/v1/users/someone"),
            (Method::PUT, "/api/v1/users/someone"),
        ] {
            assert_eq!(status(&config, &method, path, &client), 403, "{path}");
            assert_eq!(status(&config, &method, path, &admin), 200, "{path}");
        }
        assert_eq!(
            status(&config, &Method::PUT, "/api/v1/users/client", &client),
            200
        );
        assert_eq!(
            status(
                &config,
                &Method::PUT,
                "/api/v1/users/chat-system-prompt",
                &client
            ),
            200
        );
        assert_eq!(
            status(&config, &Method::GET, "/api/v1/products", &client),
            200
        );
        let response = authorize(&config, &Method::GET, "/actuator/env", &client).unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], error::FILTER_JSON);
    }

    #[test]
    fn only_bearer_tokens_are_read() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer_token(&headers), None);
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(bearer_token(&headers), None);
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer abc"),
        );
        assert_eq!(bearer_token(&headers), None);
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert_eq!(bearer_token(&headers), Some(""));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc"),
        );
        assert_eq!(bearer_token(&headers), Some("abc"));
    }

    #[test]
    fn origin_patterns_follow_spring() {
        assert!(origin_matches(
            "http://localhost:8081",
            "http://localhost:8081"
        ));
        assert!(!origin_matches(
            "http://localhost:8081",
            "http://LOCALHOST:8081"
        ));
        assert!(origin_matches(
            "https://*.byst.re",
            "https://awesome.byst.re"
        ));
        assert!(origin_matches("http://localhost:[*]", "http://localhost:1"));
        assert!(origin_matches("http://localhost:[*]", "http://localhost"));
        assert!(origin_matches(
            "http://localhost:[80,81]",
            "http://localhost:81"
        ));
        assert!(!origin_matches(
            "http://localhost:[80,81]",
            "http://localhost:82"
        ));
        assert!(origin_matches("*", "null"));
    }

    #[test]
    fn role_ordinals_are_frozen() {
        assert_eq!(Role::Admin as i16, 0);
        assert_eq!(Role::Client as i16, 1);
        assert_eq!(Role::Warehouse as i16, 2);
        assert_eq!(Role::from_ordinal(2), Some(Role::Warehouse));
        assert_eq!(Role::from_ordinal(3), None);
    }
}
