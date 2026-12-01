//! springdoc's `/v3/api-docs` (JSON and YAML), `/v3/api-docs/swagger-config` and Swagger UI.
//!
//! The documents are the Java v3.25.2 image's, captured under the `local` profile with rate
//! limiting on (`resources/openapi`), and adjusted per configuration as the Java customizers
//! adjust them: `RateLimitOpenApiCustomizer` drops the 429 responses when rate limiting is off,
//! `LocalEmailOutboxOpenApiCustomizer` drops the outbox path when the outbox is inactive, and
//! `ApiContractOpenApiCustomizer` documents legacy public traffic access and the outbox access
//! key. The server entry is the request's base URL, as springdoc generates it. The YAML is
//! adjusted as text, so it stays byte for byte what springdoc writes.

use std::sync::OnceLock;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use crate::AppState;
use crate::routing::{Access, Routes};

const JSON: &str = include_str!("../resources/openapi/api-docs.json");
const YAML: &str = include_str!("../resources/openapi/api-docs.yaml");
const SWAGGER_CONFIG: &str = include_str!("../resources/openapi/swagger-config.json");
const SERVER_PLACEHOLDER: &str = "__SERVER_URL__";
const OUTBOX_PATH: &str = "/api/v1/local/email/outbox";
const SESSION_HEADER: &str = "X-Client-Session-Id";
const OUTBOX_KEY_HEADER: &str = "X-Local-Outbox-Key";
/// When the image's static resources were built (Spring's `Last-Modified` for them).
const ASSETS_MODIFIED: &str = "Fri, 27 Nov 2026 12:17:53 GMT";

/// What the customizers depend on.
#[expect(clippy::struct_excessive_bools, reason = "four independent switches")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Variant {
    pub rate_limit: bool,
    pub outbox: bool,
    pub legacy_traffic: bool,
    pub outbox_key: bool,
}

impl Variant {
    fn of(state: &AppState) -> Self {
        Variant {
            rate_limit: state.config.rate_limit.enabled,
            outbox: state.emails.outbox_active(),
            legacy_traffic: state.config.traffic.legacy_public_access,
            outbox_key: state.config.password_reset.require_outbox_access_key,
        }
    }
}

pub(crate) fn routes(routes: &mut Routes) {
    routes
        .route(Method::GET, "/v3/api-docs", Access::Public, api_docs)
        .route(
            Method::GET,
            "/v3/api-docs.yaml",
            Access::Public,
            api_docs_yaml,
        )
        .route(
            Method::GET,
            "/v3/api-docs/swagger-config",
            Access::Public,
            swagger_config,
        )
        .route(
            Method::GET,
            "/swagger-ui/{file}",
            Access::Public,
            swagger_ui,
        )
        .route(
            Method::GET,
            "/swagger-ui.html",
            Access::Authenticated,
            swagger_ui_redirect,
        );
}

// ---------------------------------------------------------------------------------------------
// JSON

fn operations(path: &mut Value) -> impl Iterator<Item = &mut Value> {
    path.as_object_mut()
        .into_iter()
        .flat_map(|methods| methods.values_mut())
        .filter(|operation| operation.is_object())
}

fn parameters_named<'a>(
    operation: &'a mut Value,
    name: &'a str,
) -> impl Iterator<Item = &'a mut Value> {
    operation
        .get_mut("parameters")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter(move |parameter| parameter["name"] == name)
}

/// The JSON document of a variant (the server URL still a placeholder).
pub(crate) fn json_document(variant: Variant) -> Value {
    let mut document: Value = serde_json::from_str(JSON).expect("the captured OpenAPI document");
    let paths = document["paths"].as_object_mut().expect("paths");
    if !variant.rate_limit {
        for path in paths.values_mut() {
            for operation in operations(path) {
                if let Some(responses) = operation["responses"].as_object_mut() {
                    responses.shift_remove("429");
                }
            }
        }
    }
    if !variant.outbox {
        paths.shift_remove(OUTBOX_PATH);
    }
    if variant.legacy_traffic {
        for (name, path) in paths.iter_mut() {
            if !name.starts_with("/api/v1/traffic/") {
                continue;
            }
            for operation in operations(path) {
                operation["security"] = Value::Array(Vec::new());
                for parameter in parameters_named(operation, SESSION_HEADER) {
                    parameter["required"] = Value::Bool(false);
                }
            }
        }
    }
    if variant.outbox_key
        && let Some(outbox) = paths.get_mut(OUTBOX_PATH)
    {
        for operation in operations(outbox) {
            operation["security"] = serde_json::json!([{"bearerAuth": [], "localOutboxKey": []}]);
            for parameter in parameters_named(operation, OUTBOX_KEY_HEADER) {
                parameter["required"] = Value::Bool(true);
            }
        }
        if let Some(schemes) = document["components"]["securitySchemes"].as_object_mut() {
            schemes.insert(
                "localOutboxKey".into(),
                serde_json::json!({"type": "apiKey", "name": OUTBOX_KEY_HEADER, "in": "header"}),
            );
        }
    }
    document
}

// ---------------------------------------------------------------------------------------------
// YAML

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// The index after the block that starts at `start` (its deeper-indented lines).
fn block_end(lines: &[String], start: usize) -> usize {
    let own = indent(&lines[start]);
    (start + 1..lines.len())
        .find(|&i| !lines[i].is_empty() && indent(&lines[i]) <= own)
        .unwrap_or(lines.len())
}

fn path_blocks(lines: &[String], matches: impl Fn(&str) -> bool) -> Vec<(usize, usize)> {
    (0..lines.len())
        .filter(|&i| {
            indent(&lines[i]) == 2
                && lines[i].ends_with(':')
                && matches(lines[i].trim().trim_end_matches(':'))
        })
        .map(|i| (i, block_end(lines, i)))
        .collect()
}

/// `required: <from>` of the parameter named `name` inside `range`, set to `to`.
fn set_required(lines: &mut [String], range: (usize, usize), name: &str, to: bool) {
    let mut i = range.0;
    while i < range.1 {
        if lines[i].trim() == format!("- name: {name}") {
            let end = block_end(lines, i).min(range.1);
            let parameter_indent = indent(&lines[i]) + 2;
            for line in lines.iter_mut().take(end).skip(i + 1) {
                if indent(line) == parameter_indent && line.trim().starts_with("required: ") {
                    *line = format!("{}required: {to}", " ".repeat(parameter_indent));
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

/// The YAML document of a variant (the server URL still a placeholder).
pub(crate) fn yaml_document(variant: Variant) -> String {
    let mut lines: Vec<String> = YAML.lines().map(str::to_owned).collect();
    if !variant.rate_limit {
        let mut i = 0;
        while i < lines.len() {
            if lines[i].trim() == "\"429\":" {
                let end = block_end(&lines, i);
                lines.drain(i..end);
            } else {
                i += 1;
            }
        }
    }
    if !variant.outbox
        && let Some(&(start, end)) = path_blocks(&lines, |path| path == OUTBOX_PATH).first()
    {
        lines.drain(start..end);
    }
    if variant.legacy_traffic {
        for (start, end) in path_blocks(&lines, |path| path.starts_with("/api/v1/traffic/"))
            .into_iter()
            .rev()
        {
            set_required(&mut lines, (start, end), SESSION_HEADER, false);
            let mut i = start;
            let mut stop = end;
            while i + 1 < stop {
                if lines[i] == "      security:" && lines[i + 1] == "      - bearerAuth: []" {
                    lines[i] = "      security: []".into();
                    lines.remove(i + 1);
                    stop -= 1;
                }
                i += 1;
            }
        }
    }
    if variant.outbox_key
        && let Some(&(start, end)) = path_blocks(&lines, |path| path == OUTBOX_PATH).first()
    {
        set_required(&mut lines, (start, end), OUTBOX_KEY_HEADER, true);
        let mut i = start;
        let mut stop = end;
        while i < stop {
            if lines[i] == "      - bearerAuth: []" {
                lines.insert(i + 1, "        localOutboxKey: []".into());
                stop += 1;
            }
            i += 1;
        }
        if let Some(schemes) = lines.iter().position(|line| line == "  securitySchemes:") {
            let end = block_end(&lines, schemes);
            for (offset, line) in [
                "    localOutboxKey:",
                "      type: apiKey",
                "      name: X-Local-Outbox-Key",
                "      in: header",
            ]
            .into_iter()
            .enumerate()
            {
                lines.insert(end + offset, line.to_owned());
            }
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

// ---------------------------------------------------------------------------------------------
// Handlers

fn documents(state: &AppState) -> &'static (String, String) {
    static DOCUMENTS: OnceLock<(Variant, (String, String))> = OnceLock::new();
    let variant = Variant::of(state);
    let (built_for, documents) = DOCUMENTS.get_or_init(|| {
        (
            variant,
            (
                crate::json::to_string(&json_document(variant)),
                yaml_document(variant),
            ),
        )
    });
    if *built_for == variant {
        documents
    } else {
        // Another configuration in the same process (tests): build it fresh.
        Box::leak(Box::new((
            crate::json::to_string(&json_document(variant)),
            yaml_document(variant),
        )))
    }
}

fn server_url(state: &AppState, headers: &HeaderMap) -> String {
    crate::security::request_base_url(&state.config, headers)
}

fn respond(content_type: &'static str, body: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        body,
    )
        .into_response()
}

async fn api_docs(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (json, _) = documents(&state);
    let url = serde_json::to_string(&server_url(&state, &headers)).unwrap_or_default();
    respond(
        "application/json",
        json.replacen(&format!("\"{SERVER_PLACEHOLDER}\""), &url, 1),
    )
}

async fn api_docs_yaml(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (_, yaml) = documents(&state);
    respond(
        "application/vnd.oai.openapi",
        yaml.replacen(SERVER_PLACEHOLDER, &server_url(&state, &headers), 1),
    )
}

async fn swagger_config(State(state): State<AppState>) -> Response {
    respond(
        "application/json",
        swagger_config_json(&state.config.swagger_oauth2_redirect_url),
    )
}

/// The Swagger UI configuration with this deployment's `oauth2RedirectUrl`
/// (`SWAGGER_UI_OAUTH2_REDIRECT_URL`).
fn swagger_config_json(oauth2_redirect_url: &str) -> String {
    let mut value: Value =
        serde_json::from_str(SWAGGER_CONFIG).unwrap_or(Value::Object(Map::new()));
    if let Value::Object(map) = &mut value {
        map.insert(
            "oauth2RedirectUrl".into(),
            Value::String(oauth2_redirect_url.to_owned()),
        );
    }
    crate::json::to_string(&value)
}

/// The Swagger UI files the image serves under `/swagger-ui/`.
fn asset(file: &str) -> Option<(&'static [u8], &'static str, bool)> {
    macro_rules! file {
        ($name:literal, $type:literal, $static:literal) => {
            (
                include_bytes!(concat!("../resources/swagger-ui/", $name)).as_slice(),
                $type,
                $static,
            )
        };
    }
    Some(match file {
        // The two generated files have no modification time.
        "index.html" => file!("index.html", "text/html", false),
        "swagger-initializer.js" => file!("swagger-initializer.js", "text/javascript", false),
        "swagger-ui.css" => file!("swagger-ui.css", "text/css", true),
        "index.css" => file!("index.css", "text/css", true),
        "favicon-32x32.png" => file!("favicon-32x32.png", "image/png", true),
        "favicon-16x16.png" => file!("favicon-16x16.png", "image/png", true),
        "swagger-ui-bundle.js" => file!("swagger-ui-bundle.js", "text/javascript", true),
        "swagger-ui-standalone-preset.js" => {
            file!("swagger-ui-standalone-preset.js", "text/javascript", true)
        }
        "swagger-ui.js" => file!("swagger-ui.js", "text/javascript", true),
        "swagger-ui-es-bundle.js" => file!("swagger-ui-es-bundle.js", "text/javascript", true),
        "swagger-ui-es-bundle-core.js" => {
            file!("swagger-ui-es-bundle-core.js", "text/javascript", true)
        }
        "oauth2-redirect.html" => file!("oauth2-redirect.html", "text/html", true),
        "oauth2-redirect.js" => file!("oauth2-redirect.js", "text/javascript", true),
        _ => return None,
    })
}

/// Extensions Spring MVC's reflected-file-download protection leaves alone.
const SAFE_EXTENSIONS: [&str; 16] = [
    "txt",
    "text",
    "yml",
    "properties",
    "csv",
    "json",
    "xml",
    "atom",
    "rss",
    "png",
    "jpe",
    "jpeg",
    "jpg",
    "gif",
    "wbmp",
    "bmp",
];

async fn swagger_ui(Path(file): Path<String>) -> Response {
    let Some((bytes, content_type, dated)) = asset(&file) else {
        let mut response =
            crate::error::message(StatusCode::NOT_FOUND, crate::error::RESOURCE_NOT_FOUND);
        if let Some((_, extension)) = file.rsplit_once('.')
            && !SAFE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        {
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("inline;filename=f.txt"),
            );
        }
        return response;
    };
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::ACCEPT_RANGES, HeaderValue::from_static("bytes")),
        ],
        bytes,
    )
        .into_response();
    if dated {
        response.headers_mut().insert(
            header::LAST_MODIFIED,
            HeaderValue::from_static(ASSETS_MODIFIED),
        );
    } else {
        // springdoc's transformed index and initializer are never cached.
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// springdoc's redirect to the UI (behind authentication: the path is not in the public list).
async fn swagger_ui_redirect() -> Response {
    let mut response = crate::error::empty(StatusCode::FOUND);
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_static("/swagger-ui/index.html"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Variant = Variant {
        rate_limit: true,
        outbox: true,
        legacy_traffic: false,
        outbox_key: false,
    };

    #[test]
    fn the_yaml_and_json_variants_agree() {
        for variant in [
            ALL,
            Variant {
                rate_limit: false,
                ..ALL
            },
            Variant {
                outbox: false,
                ..ALL
            },
            Variant {
                legacy_traffic: true,
                ..ALL
            },
            Variant {
                outbox_key: true,
                ..ALL
            },
        ] {
            let json = json_document(variant);
            let yaml = yaml_document(variant);
            assert_eq!(yaml.contains("\"429\":"), variant.rate_limit, "{variant:?}");
            assert_eq!(
                json["paths"].get(OUTBOX_PATH).is_some(),
                yaml.contains(&format!("  {OUTBOX_PATH}:")),
                "{variant:?}"
            );
            assert_eq!(
                yaml.contains("localOutboxKey:"),
                variant.outbox_key,
                "{variant:?}"
            );
            assert_eq!(
                json["components"]["securitySchemes"]
                    .get("localOutboxKey")
                    .is_some(),
                variant.outbox_key
            );
            assert_eq!(
                yaml.matches("      security: []").count() >= 3,
                variant.legacy_traffic,
                "{variant:?}"
            );
        }
    }

    /// Against the documents captured from the Java image per profile (`CAPTURED` names the
    /// directory with `local`, `docker`, `local-server` and `aitesters` `.json`/`.yaml`).
    #[test]
    #[ignore = "needs the captured Java documents"]
    fn variants_match_the_captured_documents() {
        let dir = std::env::var("CAPTURED").expect("CAPTURED");
        let plain = Variant {
            rate_limit: false,
            ..ALL
        };
        for (name, variant) in [
            ("local", plain),
            ("local-rl", ALL),
            (
                "docker",
                Variant {
                    outbox: false,
                    ..plain
                },
            ),
            (
                "local-server",
                Variant {
                    legacy_traffic: true,
                    ..plain
                },
            ),
            (
                "aitesters",
                Variant {
                    outbox_key: true,
                    ..plain
                },
            ),
        ] {
            let read = |ext: &str| {
                std::fs::read_to_string(format!("{dir}/{name}.{ext}"))
                    .unwrap()
                    .replace("http://127.0.0.1:20101", SERVER_PLACEHOLDER)
            };
            assert_eq!(yaml_document(variant), read("yaml"), "{name}.yaml");
            let json: Value = serde_json::from_str(&read("json")).unwrap();
            assert_eq!(json_document(variant), json, "{name}.json");
        }
    }

    #[test]
    fn the_yaml_helpers_find_blocks_by_indentation() {
        let lines: Vec<String> = [
            "paths:",
            "  /a:",
            "    get:",
            "      parameters:",
            "        - name: X",
            "          required: false",
            "        - name: Y",
            "          required: false",
            "",
            "  /b:",
            "    post: {}",
            "components:",
        ]
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
        assert_eq!(indent("    x"), 4);
        assert_eq!(indent("x"), 0);
        assert_eq!(block_end(&lines, 1), 9);
        assert_eq!(block_end(&lines, 0), 11);
        assert_eq!(path_blocks(&lines, |name| name == "/a"), vec![(1, 9)]);
        assert_eq!(path_blocks(&lines, |name| name.starts_with('/')).len(), 2);
        let mut edited = lines.clone();
        set_required(&mut edited, (1, 9), "X", true);
        assert_eq!(edited[5], "          required: true");
        assert_eq!(edited[7], "          required: false");
    }

    #[test]
    fn the_json_document_keeps_the_server_placeholder() {
        let text = serde_json::to_string(&json_document(ALL)).unwrap();
        assert_eq!(text.matches(SERVER_PLACEHOLDER).count(), 1);
        assert_eq!(yaml_document(ALL).matches(SERVER_PLACEHOLDER).count(), 1);
    }

    #[test]
    fn the_outbox_key_variant_requires_the_header() {
        let document = json_document(Variant {
            outbox_key: true,
            ..ALL
        });
        for operation in document["paths"][OUTBOX_PATH].as_object().unwrap().values() {
            let security = &operation["security"];
            assert_eq!(
                security,
                &serde_json::json!([{"bearerAuth": [], "localOutboxKey": []}])
            );
            if let Some(parameters) = operation["parameters"].as_array() {
                for parameter in parameters {
                    if parameter["name"] == OUTBOX_KEY_HEADER {
                        assert_eq!(parameter["required"], true);
                    }
                }
            }
        }
        // Without the outbox there is nothing to protect.
        let without = json_document(Variant {
            outbox: false,
            outbox_key: true,
            ..ALL
        });
        assert!(without["paths"].get(OUTBOX_PATH).is_none());
    }

    #[test]
    fn swagger_assets_are_known_by_name() {
        let (bytes, content_type, dated) = asset("index.html").unwrap();
        assert_ne!(bytes.len(), 0);
        assert_eq!(content_type, "text/html");
        assert!(!dated);
        assert_eq!(asset("swagger-ui.css").unwrap().1, "text/css");
        assert!(asset("swagger-ui.css").unwrap().2);
        assert_eq!(asset("favicon-16x16.png").unwrap().1, "image/png");
        assert!(asset("missing.js").is_none());
        assert!(asset("../index.html").is_none());
        assert!(asset("INDEX.HTML").is_none());
    }

    async fn swagger(file: &str) -> Response {
        swagger_ui(Path(file.to_owned())).await
    }

    #[tokio::test]
    async fn swagger_files_carry_cache_headers_and_unknown_files_404() {
        let index = swagger("index.html").await;
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(index.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(index.headers()[header::ACCEPT_RANGES], "bytes");
        let css = swagger("swagger-ui.css").await;
        assert_eq!(css.headers()[header::LAST_MODIFIED], ASSETS_MODIFIED);
        assert!(css.headers().get(header::CACHE_CONTROL).is_none());
        let missing = swagger("missing.exe").await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            missing.headers()[header::CONTENT_DISPOSITION],
            "inline;filename=f.txt"
        );
        for safe in ["missing.JSON", "missing.png", "missing"] {
            let response = swagger(safe).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(
                response
                    .headers()
                    .get(header::CONTENT_DISPOSITION)
                    .is_none(),
                "{safe}"
            );
        }
    }

    #[tokio::test]
    async fn the_ui_redirect_points_at_the_index() {
        let response = swagger_ui_redirect().await;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/swagger-ui/index.html"
        );
    }

    #[test]
    fn the_swagger_config_carries_the_configured_oauth2_redirect_url() {
        let url = "https://awesome.byst.re/swagger-ui/oauth2-redirect.html";
        let config: Value = serde_json::from_str(&swagger_config_json(url)).unwrap();
        assert_eq!(config["oauth2RedirectUrl"], url);
        assert_eq!(config["configUrl"], "/v3/api-docs/swagger-config");
    }

    #[test]
    fn the_swagger_ui_lists_the_backend_and_the_three_services_by_name() {
        let config: Value = serde_json::from_str(SWAGGER_CONFIG).unwrap();
        let urls: Vec<(&str, &str)> = config["urls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["name"].as_str().unwrap(),
                    entry["url"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            urls,
            [
                ("Backend", "/v3/api-docs"),
                ("Payment service", "/payment/v3/api-docs"),
                ("Warehouse service", "/warehouse/v3/api-docs"),
                ("Notification service", "/notification/v3/api-docs"),
            ]
        );
        assert_eq!(config["urls.primaryName"], "Backend");
        let initializer = include_str!("../resources/swagger-ui/swagger-initializer.js");
        assert!(initializer.contains(r#""urls.primaryName" : "Backend""#));
    }
}
