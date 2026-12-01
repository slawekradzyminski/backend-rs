//! `POST /api/v1/graphql` (Spring for GraphQL over graphql-java) and the `GraphiQL` page.
//!
//! In front of Spring Security, `GraphQlTrafficFilter` traces calls of a valid client session
//! (one summary row, `X-Correlation-Id`) and `GraphQlRequestLimitFilter` refuses bodies over
//! 64 KiB (413) and HTTP batches (400): see [`filter`]. Behind it, the handler parses, validates,
//! applies the depth (20) and complexity (1000) limits of `CommerceGraphQlConfig` and executes.

mod errors;
mod introspection;
mod limits;
pub(crate) mod resolvers;
pub(crate) mod schema;

use std::sync::OnceLock;

use async_graphql::Variables;
use async_graphql::dynamic::Schema;
use async_graphql::parser::types::{OperationType, Selection};
use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use crate::AppState;
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::traffic::protocol::Summary;

pub(crate) const PATH: &str = "/api/v1/graphql";
const GRAPHIQL_PATH: &str = "/api/v1/graphiql";
const MAX_BYTES: usize = 65_536;
const GRAPHQL_RESPONSE: &str = "application/graphql-response+json";

/// The root fields the traffic summary may name (`GraphQlTrafficInterceptor.FIELDS`).
const SUMMARY_FIELDS: [&str; 23] = [
    "products",
    "product",
    "cart",
    "carts",
    "orders",
    "order",
    "inventory",
    "inventoryItem",
    "inventoryMovements",
    "addCartItem",
    "updateCartItem",
    "removeCartItem",
    "clearCart",
    "checkout",
    "cancelOrder",
    "updateOrderStatus",
    "createProduct",
    "updateProduct",
    "deleteProduct",
    "adjustInventory",
    "__schema",
    "__type",
    "__typename",
];
const SUMMARY_CODES: [&str; 9] = [
    "BAD_REQUEST",
    "FORBIDDEN",
    "UNAUTHORIZED",
    "NOT_FOUND",
    "CONFLICT",
    "INTERNAL_ERROR",
    "VALIDATIONERROR",
    "INVALIDSYNTAX",
    "EXECUTIONABORTED",
];

fn commerce_schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| schema::build().expect("the commerce schema builds"))
}

pub(crate) fn routes(routes: &mut Routes) {
    routes.route(Method::POST, PATH, Access::Authenticated, execute);
    // The functional route declares POST only: GET is refused with 405, every other method is
    // Spring MVC's 404 (no `Allow`, no `OPTIONS` answer).
    for method in [
        Method::GET,
        Method::PUT,
        Method::DELETE,
        Method::PATCH,
        Method::OPTIONS,
        Method::HEAD,
    ] {
        routes.route(method, PATH, Access::Authenticated, other_method);
    }
    routes.route(Method::GET, GRAPHIQL_PATH, Access::PublicMethod, graphiql);
}

/// The two servlet filters in front of Spring Security, around the rest of the chain (`inner`).
pub(crate) async fn filter<F, Fut>(state: &AppState, request: Request, inner: F) -> Response
where
    F: FnOnce(Request) -> Fut,
    Fut: std::future::Future<Output = Response>,
{
    let session = request
        .headers()
        .get(crate::traffic::SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let trace = crate::traffic::Traffic::start_protocol(session.as_deref());
    let mut response = limited(request, inner).await;
    let Some(trace) = trace else {
        return response;
    };
    if let Ok(value) = HeaderValue::from_str(&trace.id) {
        response.headers_mut().insert("X-Correlation-Id", value);
    }
    let mut summary = response
        .extensions()
        .get::<Summary>()
        .cloned()
        .unwrap_or_else(transport_error);
    let status = response.status().as_u16();
    if status >= 400 && summary.outcome == "SUCCESS" {
        summary = Summary {
            operation: summary.operation,
            ..transport_error()
        };
    }
    let owner = response
        .extensions()
        .get::<crate::traffic::Handled>()
        .and_then(|handled| handled.owner.clone());
    state
        .traffic
        .complete_protocol(trace, owner, "GRAPHQL", PATH, status, summary);
    response
}

fn transport_error() -> Summary {
    Summary {
        operation: "request".into(),
        outcome: "ERROR".into(),
        codes: vec!["TRANSPORT_ERROR".into()],
    }
}

/// `GraphQlRequestLimitFilter`.
async fn limited<F, Fut>(request: Request, inner: F) -> Response
where
    F: FnOnce(Request) -> Fut,
    Fut: std::future::Future<Output = Response>,
{
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BYTES).await else {
        return limit_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "GraphQL request exceeds 64 KiB",
        );
    };
    if String::from_utf8_lossy(&bytes)
        .trim_start_matches(java_strip_leading)
        .starts_with('[')
    {
        return limit_error(
            StatusCode::BAD_REQUEST,
            "GraphQL HTTP batching is not supported",
        );
    }
    inner(Request::from_parts(parts, axum::body::Body::from(bytes))).await
}

/// `String.stripLeading` removes `Character.isWhitespace` characters.
fn java_strip_leading(c: char) -> bool {
    c.is_whitespace() && c != '\u{a0}' && c != '\u{2007}' && c != '\u{202f}'
}

fn limit_error(status: StatusCode, message: &str) -> Response {
    let body = format!(r#"{{"errors":[{{"message":"{message}"}}]}}"#);
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json;charset=ISO-8859-1"),
        )],
        body,
    )
        .into_response()
}

/// The `{query, operationName, variables}` of a request body.
struct GraphQlRequest {
    query: String,
    operation_name: Option<String>,
    variables: Map<String, Value>,
}

/// `SerializableGraphQlRequest` read by Spring MVC's converter and the strict mapper's error
/// texts: anything but one JSON object is malformed, the members are bound in document order
/// (the last of a repeated one wins), `query` must be present and not null.
#[expect(clippy::result_large_err, reason = "the error is the response itself")]
fn bind(bytes: &[u8]) -> Result<GraphQlRequest, Response> {
    let malformed = || {
        crate::error::ApiError::Unreadable("error".into(), crate::body::MALFORMED.into())
            .into_response()
    };
    let text = std::str::from_utf8(bytes).map_err(|_| malformed())?;
    if text.trim() == "null" {
        // Jackson binds `null` to a null request, which the handler dereferences.
        return Err(crate::error::filter_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::error::INTERNAL_ERROR,
        ));
    }
    let object = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(_)) => {
            crate::body::read_object(&json_headers(), bytes).map_err(|_| malformed())?
        }
        _ => return Err(malformed()),
    };
    let mut query = None;
    let mut operation_name = None;
    let mut variables = Map::new();
    for (key, value) in object.fields {
        match key.as_str() {
            "query" => {
                query =
                    crate::body::string(&value, "query").map_err(IntoResponse::into_response)?;
            }
            "operationName" => {
                operation_name = crate::body::string(&value, "operationName")
                    .map_err(IntoResponse::into_response)?;
            }
            "variables" | "extensions" => match value {
                Value::Object(map) if key == "variables" => variables = map,
                Value::Null if key == "variables" => variables = Map::new(),
                Value::Object(_) | Value::Null => {}
                _ => return Err(crate::body::mismatch(&key, "Invalid value").into_response()),
            },
            _ => {}
        }
    }
    let Some(query) = query else {
        return Err(crate::error::ApiError::BootError(StatusCode::BAD_REQUEST).into_response());
    };
    Ok(GraphQlRequest {
        query,
        operation_name,
        variables,
    })
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers
}

/// The `415` of a request the GraphQL route does not take (no body, `Accept: application/json`).
fn unsupported() -> Response {
    let mut response = crate::error::empty(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    response
        .headers_mut()
        .insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    response
}

/// The route's content-type predicate: `application/json` (any parameters); an empty header is
/// no content type, one that is not a media type Spring's 415 error page. `application/graphql`
/// has its own deprecation answer.
#[expect(clippy::result_large_err, reason = "the error is the response itself")]
fn check_content_type(headers: &HeaderMap) -> Result<(), Response> {
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return Err(unsupported());
    };
    let invalid =
        || crate::error::ApiError::BootError(StatusCode::UNSUPPORTED_MEDIA_TYPE).into_response();
    let Ok(text) = value.to_str() else {
        return Err(invalid());
    };
    if text.trim().is_empty() {
        return Err(unsupported());
    }
    let essence = text
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let Some((kind, subtype)) = essence.split_once('/') else {
        return Err(invalid());
    };
    if kind.is_empty() || subtype.is_empty() {
        return Err(invalid());
    }
    match essence.as_str() {
        "application/json" => Ok(()),
        "application/graphql" => Err(crate::error::message(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content type application/graphql is not supported",
        )),
        _ => Err(unsupported()),
    }
}

/// The response media type: the most preferred `Accept` entry the handler produces
/// (`application/graphql-response+json` or `application/json`, wildcards meaning JSON); no
/// header is JSON; nothing acceptable is 415; an unparseable header 406.
#[expect(clippy::result_large_err, reason = "the error is the response itself")]
fn negotiate(headers: &HeaderMap) -> Result<bool, Response> {
    let Some(accept) = headers.get(header::ACCEPT) else {
        return Ok(false);
    };
    let Ok(accept) = accept.to_str() else {
        return Err(crate::error::empty(StatusCode::NOT_ACCEPTABLE));
    };
    if accept.trim().is_empty() {
        return Ok(false);
    }
    let mut best: Option<(f32, bool)> = None;
    for item in accept.split(',') {
        let mut parts = item.split(';');
        let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        if !media.contains('/') {
            return Err(crate::error::empty(StatusCode::NOT_ACCEPTABLE));
        }
        let quality = parts
            .filter_map(|parameter| parameter.trim().strip_prefix("q="))
            .find_map(|q| q.trim().parse::<f32>().ok())
            .unwrap_or(1.0);
        let produced = match media.as_str() {
            GRAPHQL_RESPONSE => Some(true),
            "application/json" | "application/*" | "*/*" => Some(false),
            _ => None,
        };
        if let Some(graphql) = produced
            && best.is_none_or(|(q, _)| quality > q)
        {
            best = Some((quality, graphql));
        }
    }
    best.map(|(_, graphql)| graphql).ok_or_else(unsupported)
}

/// `POST /api/v1/graphql`.
async fn execute(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(response) = check_content_type(&headers) {
        return response;
    }
    let graphql_response = match negotiate(&headers) {
        Ok(graphql) => graphql,
        Err(response) => return response,
    };
    let request = match bind(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let operation = summary_operation(&request);
    let operation_type = operation
        .split(' ')
        .next()
        .filter(|kind| ["query", "mutation", "subscription"].contains(kind))
        .unwrap_or("operation")
        .to_owned();
    let started = std::time::Instant::now();
    let outcome = run(&state, principal, request).await;
    crate::metrics::time(
        "graphql_request",
        &[
            ("error", "none"),
            ("graphql_operation_type", &operation_type),
            (
                "graphql_outcome",
                if outcome.errors.is_empty() {
                    "SUCCESS"
                } else {
                    "REQUEST_ERROR"
                },
            ),
        ],
        started.elapsed(),
    );
    let valid = outcome.data.is_some();
    let codes = summary_codes(&outcome.errors);
    let summary = Summary {
        operation,
        outcome: summary_outcome(&outcome),
        codes,
    };
    let status = if graphql_response && !valid {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let mut body = Map::new();
    if !outcome.errors.is_empty() {
        body.insert("errors".into(), Value::Array(outcome.errors));
    }
    if let Some(data) = outcome.data {
        body.insert("data".into(), data);
    }
    let content_type = if graphql_response {
        GRAPHQL_RESPONSE
    } else {
        "application/json"
    };
    let mut response = (
        status,
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        crate::json::to_string(&Value::Object(body)),
    )
        .into_response();
    response.extensions_mut().insert(summary);
    response
}

async fn other_method(method: Method) -> Response {
    unmatched(&method)
}

/// Spring MVC's answer for the GraphQL path when no route took the request: the functional
/// route declares only `POST` (and refuses `GET` with 405), so every other method is 404.
pub(crate) fn unmatched(method: &Method) -> Response {
    if method == Method::GET {
        let mut response = crate::error::empty(StatusCode::METHOD_NOT_ALLOWED);
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
        return response;
    }
    crate::error::message(StatusCode::NOT_FOUND, crate::error::RESOURCE_NOT_FOUND)
}

/// A finished execution: the errors in specification form and the data (absent when execution
/// did not start).
struct Outcome {
    errors: Vec<Value>,
    data: Option<Value>,
}

async fn run(state: &AppState, principal: Principal, request: GraphQlRequest) -> Outcome {
    let document = match async_graphql::parser::parse_query(&request.query) {
        Ok(document) => document,
        Err(error) => {
            return Outcome {
                errors: vec![errors::syntax(&request.query, &error)],
                data: None,
            };
        }
    };
    let mut request = request;
    if let Some(operation) = limits::select(&document, request.operation_name.as_deref()) {
        errors::coerce_ids(operation, &mut request.variables);
    }
    let variables = Variables::from_json(Value::Object(request.variables.clone()));
    let selected = limits::select(&document, request.operation_name.as_deref());
    let checked = limits::Checked {
        limits: selected.map(|operation| limits::analyse(&document, operation, &request.variables)),
        refused: selected.and_then(|operation| {
            errors::literal_checks(&document, operation)
                .or_else(|| errors::first_coercion_error(operation, &request.variables))
                .or_else(|| introspection::good_faith(&document, operation))
        }),
    };
    let sink = schema::ErrorSink::default();
    let mut gql = async_graphql::Request::new(request.query.clone())
        .variables(variables)
        .data(schema::Context {
            state: state.clone(),
            principal,
        })
        .data(checked)
        .data(sink.clone());
    if let Some(name) = &request.operation_name {
        gql = gql.operation_name(name.clone());
    }
    gql.set_parsed_query(document.clone());
    let response = commerce_schema().execute(gql).await;
    let resolver_errors = sink.take();
    let started = response.data != async_graphql::Value::Null || !resolver_errors.is_empty();
    if !started {
        let selected = limits::select(&document, request.operation_name.as_deref());
        return Outcome {
            errors: errors::rewrite(&document, selected, &request.variables, &response.errors),
            data: None,
        };
    }
    let mut errors: Vec<Value> = resolver_errors
        .iter()
        .map(|(path, error)| resolver_error(path, error))
        .collect();
    errors.extend(response.errors.iter().map(|error| {
        errors::error(
            &error.message,
            Some(error.locations.clone()),
            "DataFetchingException",
        )
    }));
    let mut data = serde_json::to_value(&response.data).unwrap_or(Value::Null);
    if let Some(operation) = limits::select(&document, request.operation_name.as_deref()) {
        introspection::patch(&document, operation, &request.variables, &mut data);
    }
    Outcome {
        errors,
        data: Some(data),
    }
}

/// A resolver failure as `CommerceGraphQlConfig`'s adapter builds it: the message, no location,
/// the path, the classification and the code.
fn resolver_error(path: &[String], error: &async_graphql::Error) -> Value {
    let mut map = Map::new();
    map.insert("message".into(), Value::from(error.message.clone()));
    map.insert("locations".into(), Value::Array(Vec::new()));
    map.insert(
        "path".into(),
        Value::Array(
            path.iter()
                .map(|segment| Value::from(segment.clone()))
                .collect(),
        ),
    );
    let extensions = error
        .extensions
        .as_ref()
        .and_then(|extensions| serde_json::to_value(extensions).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    let mut ext = Map::new();
    if let Some(code) = extensions.get("code") {
        ext.insert("code".into(), code.clone());
    }
    if let Some(classification) = extensions.get("classification") {
        ext.insert("classification".into(), classification.clone());
    }
    map.insert("extensions".into(), Value::Object(ext));
    Value::Object(map)
}

/// `GraphQlTrafficInterceptor.operation`.
fn summary_operation(request: &GraphQlRequest) -> String {
    let Ok(document) = async_graphql::parser::parse_query(&request.query) else {
        return "invalid".into();
    };
    let Some(operation) = limits::select(&document, request.operation_name.as_deref()) else {
        return "unresolved".into();
    };
    let kind = match operation.ty {
        OperationType::Query => "query",
        OperationType::Mutation => "mutation",
        OperationType::Subscription => "subscription",
    };
    let mut fields: Vec<&str> = operation
        .selection_set
        .node
        .items
        .iter()
        .filter_map(|selection| match &selection.node {
            Selection::Field(field) => Some(field.node.name.node.as_str()),
            _ => None,
        })
        .filter(|name| SUMMARY_FIELDS.contains(name))
        .collect();
    fields.sort_unstable();
    fields.dedup();
    fields.truncate(8);
    if fields.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind} {}", fields.join(","))
    }
}

fn summary_codes(errors: &[Value]) -> Vec<String> {
    let mut codes: Vec<String> = errors
        .iter()
        .map(|error| {
            let extensions = &error["extensions"];
            let code = extensions
                .get("code")
                .or_else(|| extensions.get("classification"))
                .and_then(Value::as_str)
                .unwrap_or("null")
                .to_uppercase();
            if SUMMARY_CODES.contains(&code.as_str()) {
                code
            } else {
                "GRAPHQL_ERROR".to_owned()
            }
        })
        .collect();
    codes.sort();
    codes.dedup();
    codes.truncate(8);
    codes
}

/// `GraphQlTrafficInterceptor.outcome`.
fn summary_outcome(outcome: &Outcome) -> String {
    if outcome.errors.is_empty() {
        return "SUCCESS".into();
    }
    let Some(Value::Object(data)) = &outcome.data else {
        return "ERROR".into();
    };
    if data.is_empty() {
        return "ERROR".into();
    }
    let failed_roots: Vec<&Value> = outcome
        .errors
        .iter()
        .filter_map(|error| error.get("path").and_then(|path| path.get(0)))
        .collect();
    let all_failed = data.iter().all(|(key, value)| {
        value.is_null() && failed_roots.iter().any(|root| root.as_str() == Some(key))
    });
    if all_failed { "ERROR" } else { "PARTIAL_ERROR" }.into()
}

/// `GET /api/v1/graphiql`: Spring's `GraphiQL` page, after a redirect that adds the endpoint's
/// path to the query string.
async fn graphiql(
    State(state): State<AppState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let has_path = uri.query().is_some_and(|query| {
        query
            .split('&')
            .any(|pair| pair.split('=').next() == Some("path"))
    });
    if !has_path {
        let query = uri
            .query()
            .map_or_else(String::new, |query| format!("{query}&"));
        let location = format!(
            "{}{GRAPHIQL_PATH}?{query}path={PATH}",
            crate::security::request_base_url(&state.config, &headers)
        );
        let mut response = crate::error::empty(StatusCode::TEMPORARY_REDIRECT);
        if let Ok(value) = HeaderValue::from_str(&location) {
            response.headers_mut().insert(header::LOCATION, value);
        }
        return response;
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static("text/html"))],
        include_str!("graphiql.html"),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        let config = crate::config::Config::from_vars(
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into(),
        )
        .unwrap();
        let pool = sqlx::PgPool::connect_lazy("postgres://user:pass@127.0.0.1:1/none").unwrap();
        AppState::new(config, pool)
    }

    async fn outcome(query: &str, operation: Option<&str>) -> (Value, Option<Value>) {
        let request = GraphQlRequest {
            query: query.to_owned(),
            operation_name: operation.map(str::to_owned),
            variables: Map::new(),
        };
        let outcome = run(&state(), Principal::Anonymous, request).await;
        (Value::Array(outcome.errors), outcome.data)
    }

    fn errors_of(outcome: &(Value, Option<Value>)) -> Vec<(String, String)> {
        outcome
            .0
            .as_array()
            .unwrap()
            .iter()
            .map(|error| {
                (
                    error["message"].as_str().unwrap_or_default().to_owned(),
                    error["extensions"]["classification"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn syntax_and_validation_errors_stop_before_execution() {
        let syntax = outcome("{ products(", None).await;
        assert_eq!(syntax.1, None);
        assert_eq!(
            syntax.0,
            serde_json::json!([{
                "message": "Invalid syntax with offending token '<EOF>' at line 1 column 12",
                "locations": [{"line": 1, "column": 12}],
                "extensions": {"classification": "InvalidSyntax"}
            }])
        );
        let unknown = outcome("{ nope }", None).await;
        assert_eq!(unknown.1, None);
        assert_eq!(
            errors_of(&unknown),
            vec![(
                "Validation error (FieldUndefined@[nope]) : Field 'nope' in type 'Query' is undefined"
                    .to_owned(),
                "ValidationError".to_owned()
            )]
        );
        assert_eq!(
            unknown.0[0]["locations"],
            serde_json::json!([{"line": 1, "column": 3}])
        );
    }

    #[tokio::test]
    async fn operations_are_selected_by_name() {
        let ambiguous = outcome("query A { __typename } query B { __typename }", None).await;
        assert_eq!(
            errors_of(&ambiguous),
            vec![(
                "Must provide operation name if query contains multiple operations.".to_owned(),
                "ValidationError".to_owned()
            )]
        );
        let missing = outcome("query A { __typename }", Some("B")).await;
        assert_eq!(
            errors_of(&missing),
            vec![(
                "Unknown operation named 'B'.".to_owned(),
                "ValidationError".to_owned()
            )]
        );
        let chosen = outcome(
            "query A { __typename } mutation B { __typename }",
            Some("B"),
        )
        .await;
        assert_eq!(chosen.0, serde_json::json!([]));
        assert_eq!(
            chosen.1,
            Some(serde_json::json!({"__typename": "Mutation"}))
        );
    }

    #[tokio::test]
    async fn anonymous_callers_are_denied_per_field() {
        let denied = outcome("{ product(id: 1) { id } __typename }", None).await;
        assert_eq!(
            denied.1,
            Some(serde_json::json!({"product": null, "__typename": "Query"}))
        );
        assert_eq!(
            denied.0,
            serde_json::json!([{
                "message": "Access denied",
                "locations": [],
                "path": ["product"],
                "extensions": {"code": "FORBIDDEN", "classification": "FORBIDDEN"}
            }])
        );
    }

    #[tokio::test]
    async fn over_complex_queries_are_aborted() {
        let page = "products(limit: 101) { items { id name price description } }";
        let (errors, data) = outcome(&format!("{{ a: {page} b: {page} }}"), None).await;
        assert_eq!(data, None);
        assert_eq!(
            errors[0]["message"],
            "maximum query complexity exceeded 1012 > 1000"
        );
        assert_eq!(
            errors[0]["extensions"]["classification"],
            "ExecutionAborted"
        );
    }

    fn request(query: &str, operation_name: Option<&str>) -> GraphQlRequest {
        GraphQlRequest {
            query: query.to_owned(),
            operation_name: operation_name.map(str::to_owned),
            variables: Map::new(),
        }
    }

    #[test]
    fn summaries_name_known_root_fields() {
        assert_eq!(summary_operation(&request("{", None)), "invalid");
        assert_eq!(
            summary_operation(&request(
                "query A { cart { id } } query B { orders { total } }",
                None
            )),
            "unresolved"
        );
        assert_eq!(
            summary_operation(&request(
                "{ products { total } product(id: 1) { id } products { total } secret }",
                None
            )),
            "query product,products"
        );
        assert_eq!(
            summary_operation(&request("mutation M { clearCart }", Some("M"))),
            "mutation clearCart"
        );
        assert_eq!(summary_operation(&request("{ other }", None)), "query");
    }

    #[test]
    fn summary_codes_are_upper_case_known_and_unique() {
        let errors = vec![
            serde_json::json!({"extensions": {"code": "forbidden"}}),
            serde_json::json!({"extensions": {"classification": "ValidationError"}}),
            serde_json::json!({"extensions": {"code": "SOMETHING"}}),
            serde_json::json!({"extensions": {"code": "FORBIDDEN"}}),
            serde_json::json!({}),
        ];
        assert_eq!(
            summary_codes(&errors),
            ["FORBIDDEN", "GRAPHQL_ERROR", "VALIDATIONERROR"]
        );
        assert_eq!(summary_codes(&[]), Vec::<String>::new());
    }

    #[test]
    fn outcomes_distinguish_full_and_partial_failures() {
        let outcome =
            |errors: Vec<Value>, data: Option<Value>| summary_outcome(&Outcome { errors, data });
        let failed = serde_json::json!({"path": ["product"]});
        assert_eq!(outcome(vec![], None), "SUCCESS");
        assert_eq!(outcome(vec![failed.clone()], None), "ERROR");
        assert_eq!(
            outcome(vec![failed.clone()], Some(serde_json::json!({}))),
            "ERROR"
        );
        assert_eq!(
            outcome(
                vec![failed.clone()],
                Some(serde_json::json!({"product": null}))
            ),
            "ERROR"
        );
        assert_eq!(
            outcome(
                vec![failed],
                Some(serde_json::json!({"product": null, "__typename": "Query"}))
            ),
            "PARTIAL_ERROR"
        );
    }

    /// The status a response ends with once the pipeline renders a pending error.
    fn final_status(response: &Response) -> StatusCode {
        response
            .extensions()
            .get::<crate::error::Pending>()
            .map_or(response.status(), |pending| pending.0.render(PATH).status())
    }

    fn pending(response: &Response) -> Option<crate::error::ApiError> {
        response
            .extensions()
            .get::<crate::error::Pending>()
            .map(|pending| pending.0.clone())
    }

    async fn body_text(response: Response) -> String {
        use http_body_util::BodyExt;
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn request_bodies_bind_query_name_and_variables() {
        let bound =
            bind(br#"{"query":"{ a }","operationName":"A","variables":{"x":1},"extensions":{}}"#)
                .ok()
                .unwrap();
        assert_eq!(bound.query, "{ a }");
        assert_eq!(bound.operation_name.as_deref(), Some("A"));
        assert_eq!(bound.variables["x"], 1);
        let null_variables = bind(br#"{"query":"q","variables":null}"#).ok().unwrap();
        assert_eq!(null_variables.variables, Map::new());
        let status = |bytes: &[u8]| final_status(&bind(bytes).err().unwrap());
        assert_eq!(status(b"[]"), StatusCode::BAD_REQUEST);
        assert_eq!(status(b"\xff"), StatusCode::BAD_REQUEST);
        assert_eq!(status(b"{}"), StatusCode::BAD_REQUEST);
        assert_eq!(status(br#"{"query":null}"#), StatusCode::BAD_REQUEST);
        assert_eq!(status(b" null "), StatusCode::INTERNAL_SERVER_ERROR);
        let wrong = bind(br#"{"query":"q","variables":[1]}"#).err().unwrap();
        assert_eq!(
            pending(&wrong),
            Some(crate::body::mismatch("variables", "Invalid value"))
        );
        let wrong = bind(br#"{"query":5}"#).err().unwrap();
        assert_eq!(
            pending(&wrong),
            Some(crate::body::mismatch("query", "Must be a string"))
        );
    }

    fn headers(pairs: &[(header::HeaderName, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(name.clone(), HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn only_json_content_is_taken() {
        let check = |value: &'static str| {
            check_content_type(&headers(&[(header::CONTENT_TYPE, value)]))
                .err()
                .map(|response| final_status(&response))
        };
        assert_eq!(check("application/json"), None);
        assert_eq!(check("Application/JSON; charset=utf-8"), None);
        assert_eq!(
            check("text/plain"),
            Some(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert_eq!(
            check("application/graphql"),
            Some(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert_eq!(check("json"), Some(StatusCode::UNSUPPORTED_MEDIA_TYPE));
        assert_eq!(check(" "), Some(StatusCode::UNSUPPORTED_MEDIA_TYPE));
        let missing = check_content_type(&HeaderMap::new()).err().unwrap();
        assert_eq!(missing.headers()[header::ACCEPT], "application/json");
    }

    #[test]
    fn negotiation_prefers_the_highest_quality_graphql_or_json() {
        let accept = |value: &'static str| {
            negotiate(&headers(&[(header::ACCEPT, value)])).map_err(|response| response.status())
        };
        assert_eq!(negotiate(&HeaderMap::new()).ok(), Some(false));
        assert_eq!(accept(" "), Ok(false));
        assert_eq!(accept("application/graphql-response+json"), Ok(true));
        assert_eq!(accept("*/*"), Ok(false));
        assert_eq!(
            accept("application/json;q=0.5, application/graphql-response+json"),
            Ok(true)
        );
        assert_eq!(
            accept("application/graphql-response+json;q=0.1, application/*"),
            Ok(false)
        );
        // Equal quality keeps the first.
        assert_eq!(
            accept("application/json, application/graphql-response+json"),
            Ok(false)
        );
        assert_eq!(accept("text/html"), Err(StatusCode::UNSUPPORTED_MEDIA_TYPE));
        assert_eq!(accept("html"), Err(StatusCode::NOT_ACCEPTABLE));
    }

    #[tokio::test]
    async fn other_methods_are_405_for_get_and_404_otherwise() {
        let get = unmatched(&Method::GET);
        assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(get.headers()[header::ALLOW], "POST");
        assert_eq!(unmatched(&Method::PUT).status(), StatusCode::NOT_FOUND);
        assert_eq!(unmatched(&Method::DELETE).status(), StatusCode::NOT_FOUND);
    }

    async fn limited_status(body: Vec<u8>) -> (StatusCode, String) {
        let request = Request::post(PATH)
            .body(axum::body::Body::from(body))
            .unwrap();
        let response = limited(request, |_| async { StatusCode::OK.into_response() }).await;
        let status = response.status();
        (status, body_text(response).await)
    }

    #[tokio::test]
    async fn batches_and_oversized_bodies_are_refused() {
        assert_eq!(limited_status(b"{}".to_vec()).await.0, StatusCode::OK);
        assert_eq!(
            limited_status(b" \n\t[{}]".to_vec()).await,
            (
                StatusCode::BAD_REQUEST,
                r#"{"errors":[{"message":"GraphQL HTTP batching is not supported"}]}"#.to_owned()
            )
        );
        // A no-break space is not Java whitespace, so the body does not start with `[`.
        assert_eq!(
            limited_status("\u{a0}[".as_bytes().to_vec()).await.0,
            StatusCode::OK
        );
        assert_eq!(
            limited_status(vec![b' '; MAX_BYTES]).await.0,
            StatusCode::OK
        );
        assert_eq!(
            limited_status(vec![b' '; MAX_BYTES + 1]).await,
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                r#"{"errors":[{"message":"GraphQL request exceeds 64 KiB"}]}"#.to_owned()
            )
        );
    }

    #[test]
    fn resolver_errors_keep_code_and_classification_only() {
        use async_graphql::ErrorExtensions;
        let error = schema::failure("NOT_FOUND", "NOT_FOUND", "Product not found")
            .extend_with(|_, extensions| extensions.set("other", 1));
        assert_eq!(
            resolver_error(&["product".into(), "id".into()], &error),
            serde_json::json!({
                "message": "Product not found",
                "locations": [],
                "path": ["product", "id"],
                "extensions": {"code": "NOT_FOUND", "classification": "NOT_FOUND"}
            })
        );
        let plain = async_graphql::Error::new("x");
        assert_eq!(
            resolver_error(&[], &plain)["extensions"],
            serde_json::json!({})
        );
        assert_eq!(transport_error().codes, ["TRANSPORT_ERROR"]);
    }

    async fn outcome_with(query: &str, variables: &str) -> (Value, Option<Value>) {
        let request = GraphQlRequest {
            query: query.to_owned(),
            operation_name: None,
            variables: serde_json::from_str(variables).unwrap(),
        };
        let outcome = run(&state(), Principal::Anonymous, request).await;
        (Value::Array(outcome.errors), outcome.data)
    }

    #[tokio::test]
    async fn validation_errors_use_graphql_java_texts() {
        for (query, variables, messages, column) in [
            (
                "{ product { id } }",
                "{}",
                vec![
                    "Validation error (MissingFieldArgument@[product]) : Missing field argument 'id'",
                ],
                3,
            ),
            (
                "{ product(id: 1) }",
                "{}",
                vec![
                    "Validation error (SubselectionRequired@[product]) : Subselection required for type 'Product' of field 'product'",
                ],
                3,
            ),
            (
                "{ product(id: 1, foo: 2) { id } }",
                "{}",
                vec!["Validation error (UnknownArgument@[product]) : Unknown field argument 'foo'"],
                18,
            ),
            (
                r#"{ products(limit: "x") { total } }"#,
                "{}",
                vec![
                    "Validation error (WrongType@[products]) : argument 'limit' with value 'StringValue{value='x'}' is not a valid 'Int' - Expected an AST type of 'IntValue' but it was a 'StringValue'",
                ],
                12,
            ),
            (
                "{ products(limit: 3000000000) { total } }",
                "{}",
                vec![
                    "Validation error (WrongType@[products]) : argument 'limit' with value 'IntValue{value=3000000000}' is not a valid 'Int' - Expected value to be in the integer range, but it was a '3000000000'",
                ],
                12,
            ),
            (
                "query($n: Int!) { products(limit: $n) { total } }",
                "{}",
                vec![
                    "Variable 'n' has an invalid value: Variable 'n' has coerced Null value for NonNull type 'Int!'",
                ],
                7,
            ),
            (
                "query($n: Int!) { products(limit: $n) { total } }",
                r#"{"n":"x"}"#,
                vec![
                    "Variable 'n' has an invalid value: Expected a value that can be converted to type 'Int' but it was a 'String'",
                ],
                7,
            ),
            (
                "{ products { total } } fragment F on Nope { id }",
                "{}",
                vec![
                    "Validation error (UnknownType) : Unknown type 'Nope'",
                    "Fragment \"F\" is never used",
                ],
                38,
            ),
            (
                "query A { __typename } query A { __typename }",
                "{}",
                vec![
                    "Validation error (DuplicateOperationName) : There can be only one operation named 'A'",
                ],
                24,
            ),
            (
                "{ orders(status: NOPE) { total } }",
                "{}",
                vec![
                    "Validation error (WrongType@[orders]) : argument 'status' with value 'EnumValue{name='NOPE'}' is not a valid 'OrderStatus' - Literal value not in allowable values for enum 'OrderStatus' - 'EnumValue{name='NOPE'}'",
                ],
                10,
            ),
            (
                "subscription { x }",
                "{}",
                vec![
                    "Validation error (UnknownOperation): The 'Subscription' operation is not supported by the schema",
                ],
                1,
            ),
        ] {
            let (errors, data) = outcome_with(query, variables).await;
            assert_eq!(data, None, "{query}");
            let texts: Vec<&str> = errors
                .as_array()
                .unwrap()
                .iter()
                .map(|error| error["message"].as_str().unwrap())
                .collect();
            assert_eq!(texts, messages, "{query}");
            assert_eq!(errors[0]["locations"][0]["column"], column, "{query}");
            assert_eq!(errors[0]["extensions"]["classification"], "ValidationError");
        }
    }

    #[tokio::test]
    async fn introspection_and_optional_variables_reach_execution() {
        let (errors, data) = outcome_with(r#"{ __type(name: "Product") { name } }"#, "{}").await;
        assert_eq!(errors, serde_json::json!([]));
        assert_eq!(
            data,
            Some(serde_json::json!({"__type": {"name": "Product"}}))
        );
        let (errors, data) =
            outcome_with("query($n: Int) { products(limit: $n) { total } }", "{}").await;
        assert_eq!(errors[0]["message"], "Access denied");
        assert_eq!(data, Some(serde_json::json!({"products": null})));
    }
}
