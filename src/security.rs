//! The Spring Security part of the filter chain (`WebSecurityConfig`, `JwtTokenFilter`):
//! the caller ([`Principal`]), the URL authorization rules evaluated before any body is read,
//! and the headers Spring Security and the CORS filter add to every response.

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;

use crate::config::Config;
use crate::error::{self, ACCESS_DENIED, INVALID_TOKEN, UNAUTHORIZED};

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

/// `JwtTokenFilter`: a `Bearer` token authenticates the request; any other scheme is ignored
/// and the request stays anonymous; an invalid token answers 401 even on public endpoints.
///
/// Slice 0 has no signing key and no users yet, so every presented token is invalid; slice 2
/// verifies RS256 tokens and loads the user (and keeps the 500 for a deleted user).
pub fn authenticate(headers: &HeaderMap) -> Result<Principal, AuthFailure> {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return Ok(Principal::Anonymous);
    };
    let Some(_token) = value.as_bytes().strip_prefix(b"Bearer ") else {
        return Ok(Principal::Anonymous);
    };
    Err(AuthFailure::InvalidToken)
}

/// Why `JwtTokenFilter` stopped a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    /// A bad signature, a malformed or expired token, or a stale token version: 401.
    InvalidToken,
}

impl AuthFailure {
    /// The filter's text-block response.
    #[must_use]
    pub fn response(self) -> Response {
        match self {
            AuthFailure::InvalidToken => {
                error::filter_error(StatusCode::UNAUTHORIZED, INVALID_TOKEN)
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
    path == "/internal" || path.starts_with("/internal/")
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
    fn bearer_tokens_are_checked_and_other_schemes_ignored() {
        let mut headers = HeaderMap::new();
        assert_eq!(authenticate(&headers).unwrap(), Principal::Anonymous);
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(authenticate(&headers).unwrap(), Principal::Anonymous);
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer abc"),
        );
        assert_eq!(authenticate(&headers).unwrap(), Principal::Anonymous);
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc"),
        );
        assert_eq!(authenticate(&headers).unwrap_err().response().status(), 401);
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
