//! `POST /internal/v1/traffic/records`: the exchanges llm-service answered, recorded as if this
//! backend had captured them (capture policy, masking, session ownership, live feed). The record
//! is what `TrafficLoggingFilter` saw: bodies in base64, header values as ISO-8859-1 text (one
//! character per byte), in order and with repeats.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use base64::Engine;
use serde::Deserialize;

use super::Exchange;
use crate::AppState;
use crate::error::{ApiError, ApiResult};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    method: String,
    path: String,
    query: Option<String>,
    request_headers: Vec<(String, String)>,
    request_body: String,
    status: u16,
    response_headers: Vec<(String, String)>,
    response_body: Option<String>,
    duration_ms: i64,
    owner: Option<String>,
}

fn invalid(what: &str) -> ApiError {
    ApiError::Argument(format!("Invalid traffic record: {what}"))
}

fn headers(pairs: &[(String, String)]) -> ApiResult<HeaderMap> {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid("header name"))?;
        let bytes = value
            .chars()
            .map(|c| u8::try_from(u32::from(c)).map_err(|_| invalid("header value")))
            .collect::<ApiResult<Vec<u8>>>()?;
        let value = HeaderValue::from_bytes(&bytes).map_err(|_| invalid("header value"))?;
        map.append(name, value);
    }
    Ok(map)
}

impl Record {
    fn exchange(self) -> ApiResult<Exchange> {
        let base64 = base64::engine::general_purpose::STANDARD;
        Ok(Exchange {
            method: Method::from_bytes(self.method.as_bytes()).map_err(|_| invalid("method"))?,
            raw_path: self.path,
            query: self.query,
            request_headers: headers(&self.request_headers)?,
            request_body: base64
                .decode(&self.request_body)
                .map_err(|_| invalid("request body"))?,
            status: self.status,
            response_headers: headers(&self.response_headers)?,
            response_body: self
                .response_body
                .map(|body| base64.decode(body))
                .transpose()
                .map_err(|_| invalid("response body"))?,
            duration_ms: self.duration_ms,
            owner: self.owner,
        })
    }
}

/// Records the exchange when the capture policy takes its path; 202 either way.
pub(crate) async fn record(State(state): State<AppState>, bytes: Bytes) -> ApiResult<Response> {
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| invalid("JSON"))?;
    let exchange = record.exchange()?;
    if state.traffic.may_capture(&exchange.raw_path) {
        state.traffic.capture(exchange);
    }
    Ok(crate::error::empty(StatusCode::ACCEPTED))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_decode_to_the_exchange_the_filter_saw() {
        let record: Record = serde_json::from_value(serde_json::json!({
            "method": "POST",
            "path": "/api/v1/ollama/chat",
            "query": "a=1",
            "requestHeaders": [["x-a", "1"], ["x-a", "2"], ["x-b", "café"]],
            "requestBody": "eyJhIjoxfQ==",
            "status": 200,
            "responseHeaders": [["content-type", "text/event-stream"]],
            "responseBody": null,
            "durationMs": 7,
            "owner": "alice"
        }))
        .unwrap();
        let exchange = record.exchange().unwrap();
        assert_eq!(exchange.method, Method::POST);
        assert_eq!(exchange.request_body, b"{\"a\":1}");
        let values: Vec<&[u8]> = exchange
            .request_headers
            .get_all("x-a")
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        assert_eq!(values, [b"1".as_slice(), b"2".as_slice()]);
        assert_eq!(exchange.request_headers["x-b"].as_bytes(), b"caf\xe9");
        assert_eq!(exchange.response_body, None);
        assert_eq!(exchange.owner.as_deref(), Some("alice"));
    }

    #[test]
    fn broken_records_are_refused() {
        let record =
            |value: serde_json::Value| -> Record { serde_json::from_value(value).unwrap() };
        let base = serde_json::json!({
            "method": "POST", "path": "/x", "query": null, "requestHeaders": [],
            "requestBody": "", "status": 200, "responseHeaders": [], "responseBody": null,
            "durationMs": 1, "owner": null
        });
        let mut bad_body = base.clone();
        bad_body["requestBody"] = "%%".into();
        assert!(record(bad_body).exchange().is_err());
        let mut bad_header = base.clone();
        bad_header["requestHeaders"] = serde_json::json!([["x", "\u{263a}"]]);
        assert!(record(bad_header).exchange().is_err());
        assert!(record(base).exchange().is_ok());
    }
}
