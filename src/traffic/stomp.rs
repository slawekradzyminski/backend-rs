//! The live traffic feed (`WebSocketConfig`, `TrafficWebSocketAuthorizationInterceptor`): STOMP
//! over `SockJS` at `/api/v1/ws-traffic`, as the frontend's `sockjs-client` and `@stomp/stompjs`
//! use it.
//!
//! * `SockJS`: `GET /api/v1/ws-traffic/info` and the WebSocket transport
//!   `/api/v1/ws-traffic/{server}/{session}/websocket` (frames `o`, `h`, `a[...]`, `c[...]`),
//!   plus the raw WebSocket at `/api/v1/ws-traffic/websocket`.
//! * STOMP: `CONNECT` needs `Authorization: Bearer <jwt>` and a valid `X-Client-Session-Id`
//!   (unless legacy public access); `SUBSCRIBE` is allowed only to `/topic/traffic/<own session>`
//!   (or `/topic/traffic` with legacy public access), and binds the session to the user. A refusal
//!   is an `ERROR` frame and the connection closes. Events arrive as `MESSAGE` frames.
//!
//! Spring's other `SockJS` transports (xhr-streaming, polling, iframes) are not offered: every
//! browser the frontend supports opens the WebSocket transport.

use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rand::RngExt;
use tokio::sync::broadcast;

use crate::AppState;
use crate::routing::{Access, Routes};

const BASE: &str = "/api/v1/ws-traffic";
const HEARTBEAT: Duration = Duration::from_secs(25);

/// Fans published events out to every connection; each keeps the topics it subscribed to.
#[derive(Debug)]
pub(crate) struct Hub {
    sender: broadcast::Sender<(String, String)>,
}

impl Default for Hub {
    fn default() -> Self {
        let (sender, _) = broadcast::channel(1024);
        Hub { sender }
    }
}

impl Hub {
    /// `convertAndSend(topic, event)`.
    pub(crate) fn send(&self, topic: &str, body: &str) {
        let _ = self.sender.send((topic.to_owned(), body.to_owned()));
    }
}

pub(crate) fn routes(routes: &mut Routes) {
    routes
        .route(Method::GET, &format!("{BASE}/info"), Access::Public, info)
        .route(
            Method::GET,
            &format!("{BASE}/websocket"),
            Access::Public,
            raw_websocket,
        )
        .route(
            Method::GET,
            &format!("{BASE}/{{server}}/{{session}}/websocket"),
            Access::Public,
            sockjs_websocket,
        );
}

/// `SockJS` `info`: WebSocket available; Spring's default asks for the session cookie.
async fn info() -> Response {
    let entropy: u32 = rand::rng().random();
    let body = format!(
        r#"{{"entropy":{entropy},"origins":["*:*"],"cookie_needed":true,"websocket":true}}"#
    );
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json;charset=UTF-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate, max-age=0"),
    );
    response
}

/// An upgrade, or Spring's answer to a plain GET of a WebSocket endpoint.
async fn upgrade(state: AppState, request: axum::extract::Request, sockjs: bool) -> Response {
    let (mut parts, _) = request.into_parts();
    match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(upgrade) => upgrade
            .max_message_size(128 * 1024)
            .on_upgrade(move |socket| connection(state, socket, sockjs)),
        Err(_) => (
            StatusCode::BAD_REQUEST,
            "Can \"Upgrade\" only to \"WebSocket\".",
        )
            .into_response(),
    }
}

async fn raw_websocket(State(state): State<AppState>, request: axum::extract::Request) -> Response {
    upgrade(state, request, false).await
}

async fn sockjs_websocket(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    upgrade(state, request, true).await
}

/// One parsed STOMP frame.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    command: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Frame {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// STOMP 1.2 header value unescaping.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('c') => out.push(':'),
                Some('\\') | None => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace(':', "\\c")
}

/// The frames in `text` (several may arrive together; heart-beat newlines are skipped).
fn parse_frames(text: &str) -> Vec<Frame> {
    let mut frames = Vec::new();
    for chunk in text.split('\0') {
        let chunk = chunk.trim_start_matches(['\n', '\r']);
        if chunk.is_empty() {
            continue;
        }
        let (head, body) = chunk
            .split_once("\n\n")
            .or_else(|| chunk.split_once("\r\n\r\n"))
            .unwrap_or((chunk, ""));
        let mut lines = head.lines();
        let command = lines.next().unwrap_or("").trim_end_matches('\r').to_owned();
        let headers = lines
            .filter_map(|line| {
                let line = line.trim_end_matches('\r');
                line.split_once(':')
                    .map(|(k, v)| (unescape(k), unescape(v)))
            })
            .collect();
        frames.push(Frame {
            command,
            headers,
            body: body.to_owned(),
        });
    }
    frames
}

fn render(command: &str, headers: &[(&str, String)], body: &str) -> String {
    let mut out = String::from(command);
    out.push('\n');
    for (name, value) in headers {
        out.push_str(name);
        out.push(':');
        out.push_str(&escape(value));
        out.push('\n');
    }
    out.push('\n');
    out.push_str(body);
    out.push('\0');
    out
}

/// A connection's state after CONNECT.
#[derive(Default)]
#[expect(
    clippy::struct_field_names,
    reason = "the traffic session is not the STOMP session"
)]
struct Session {
    user: Option<String>,
    traffic_session: Option<String>,
    subscriptions: Vec<(String, String)>,
    next_message: u64,
}

/// What a client frame leads to.
enum Outcome {
    Reply(Vec<String>),
    Fail(String),
    Close(Vec<String>),
}

async fn handle(state: &AppState, session: &mut Session, frame: &Frame) -> Outcome {
    match frame.command.as_str() {
        "CONNECT" | "STOMP" => {
            let legacy = state.config.traffic.legacy_public_access;
            let bearer = frame
                .header("Authorization")
                .and_then(|value| value.strip_prefix("Bearer "));
            match bearer {
                None if legacy => {}
                None => {
                    return Outcome::Fail(
                        "A bearer token is required for traffic monitoring".into(),
                    );
                }
                Some(token) => {
                    let mut headers = HeaderMap::new();
                    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
                        headers.insert(header::AUTHORIZATION, value);
                    }
                    let Ok(principal) =
                        crate::security::authenticate(&state.jwt, &state.pool, &headers).await
                    else {
                        return Outcome::Fail("Invalid or expired token".into());
                    };
                    let Some(user) = principal.user() else {
                        return Outcome::Fail("Invalid or expired token".into());
                    };
                    let Some(traffic) = super::valid_session(frame.header("X-Client-Session-Id"))
                    else {
                        return Outcome::Fail(
                            "A valid X-Client-Session-Id header is required".into(),
                        );
                    };
                    session.user = Some(user.username.clone());
                    session.traffic_session = Some(traffic);
                }
            }
            let mut headers = vec![
                ("version", "1.2".to_owned()),
                ("heart-beat", "0,0".to_owned()),
            ];
            if let Some(user) = &session.user {
                headers.push(("user-name", user.clone()));
            }
            Outcome::Reply(vec![render("CONNECTED", &headers, "")])
        }
        "SUBSCRIBE" => {
            let destination = frame.header("destination").unwrap_or("").to_owned();
            let id = frame.header("id").unwrap_or("").to_owned();
            let legacy_global =
                state.config.traffic.legacy_public_access && destination == "/topic/traffic";
            if !legacy_global {
                let (Some(user), Some(traffic)) = (&session.user, &session.traffic_session) else {
                    return Outcome::Fail("Authenticated traffic session is required".into());
                };
                if destination != super::topic(traffic) {
                    return Outcome::Fail(
                        "Traffic subscriptions are restricted to the current browser session"
                            .into(),
                    );
                }
                match state.traffic.bind(traffic, user).await {
                    Ok(owner) if owner == *user => {}
                    Ok(_) => {
                        return Outcome::Fail("Traffic session belongs to another user".into());
                    }
                    Err(error) => return Outcome::Fail(error.to_string()),
                }
            }
            session.subscriptions.push((id, destination));
            Outcome::Reply(receipt(frame))
        }
        "UNSUBSCRIBE" => {
            let id = frame.header("id").unwrap_or("");
            session.subscriptions.retain(|(sub, _)| sub != id);
            Outcome::Reply(receipt(frame))
        }
        "DISCONNECT" => Outcome::Close(receipt(frame)),
        _ => Outcome::Reply(receipt(frame)),
    }
}

fn receipt(frame: &Frame) -> Vec<String> {
    frame.header("receipt").map_or_else(Vec::new, |id| {
        vec![render("RECEIPT", &[("receipt-id", id.to_owned())], "")]
    })
}

/// Wraps STOMP frames for the transport: `SockJS` sends `a[...]` arrays of JSON strings.
fn transport(sockjs: bool, frames: &[String]) -> Option<String> {
    if frames.is_empty() {
        return None;
    }
    if sockjs {
        Some(format!(
            "a{}",
            serde_json::to_string(frames).unwrap_or_else(|_| "[]".into())
        ))
    } else {
        Some(frames.concat())
    }
}

/// The client frames of one transport message (`SockJS`: a JSON array of strings).
fn incoming(sockjs: bool, text: &str) -> Vec<Frame> {
    if !sockjs {
        return parse_frames(text);
    }
    let texts: Vec<String> = serde_json::from_str::<Vec<String>>(text)
        .or_else(|_| serde_json::from_str::<String>(text).map(|t| vec![t]))
        .unwrap_or_default();
    texts.iter().flat_map(|t| parse_frames(t)).collect()
}

async fn connection(state: AppState, mut socket: WebSocket, sockjs: bool) {
    if sockjs && socket.send(Message::Text("o".into())).await.is_err() {
        return;
    }
    let mut events = state.traffic.feed.sender.subscribe();
    let mut session = Session::default();
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.tick().await;
    loop {
        tokio::select! {
            incoming_message = socket.recv() => {
                let Some(Ok(message)) = incoming_message else { break };
                let text = match message {
                    Message::Text(text) => text.to_string(),
                    Message::Binary(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                for frame in incoming(sockjs, &text) {
                    match handle(&state, &mut session, &frame).await {
                        Outcome::Reply(frames) => {
                            if let Some(out) = transport(sockjs, &frames)
                                && socket.send(Message::Text(out.into())).await.is_err()
                            {
                                return;
                            }
                        }
                        Outcome::Close(frames) => {
                            if let Some(out) = transport(sockjs, &frames) {
                                let _ = socket.send(Message::Text(out.into())).await;
                            }
                            if sockjs {
                                let _ = socket.send(Message::Text("c[3000,\"Go away!\"]".into())).await;
                            }
                            return;
                        }
                        Outcome::Fail(reason) => {
                            let error = render(
                                "ERROR",
                                &[("message", reason.clone()), ("content-length", "0".to_owned())],
                                "",
                            );
                            if let Some(out) = transport(sockjs, &[error]) {
                                let _ = socket.send(Message::Text(out.into())).await;
                            }
                            if sockjs {
                                let _ = socket.send(Message::Text("c[1002,\"Protocol error\"]".into())).await;
                            }
                            let _ = socket.send(Message::Close(None)).await;
                            return;
                        }
                    }
                }
            }
            event = events.recv() => {
                let (topic, body) = match event {
                    Ok(event) => event,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                let mut frames = Vec::new();
                for (id, destination) in &session.subscriptions {
                    if *destination == topic {
                        session.next_message += 1;
                        frames.push(render(
                            "MESSAGE",
                            &[
                                ("destination", topic.clone()),
                                ("content-type", "application/json".to_owned()),
                                ("subscription", id.clone()),
                                ("message-id", format!("{}", session.next_message)),
                                ("content-length", body.len().to_string()),
                            ],
                            &body,
                        ));
                    }
                }
                if let Some(out) = transport(sockjs, &frames)
                    && socket.send(Message::Text(out.into())).await.is_err()
                {
                    return;
                }
            }
            _ = heartbeat.tick(), if sockjs => {
                if socket.send(Message::Text("h".into())).await.is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let text = "CONNECT\naccept-version:1.2\nAuthorization:Bearer a\\cb\n\n\0\nSUBSCRIBE\nid:sub-0\ndestination:/topic/traffic/x\n\n\0";
        let frames = parse_frames(text);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].header("authorization"), Some("Bearer a:b"));
        assert_eq!(frames[1].command, "SUBSCRIBE");
        let wrapped = transport(
            true,
            &[render("CONNECTED", &[("version", "1.2".into())], "")],
        )
        .unwrap();
        assert_eq!(wrapped, "a[\"CONNECTED\\nversion:1.2\\n\\n\\u0000\"]");
        let back = incoming(true, r#"["SEND\ndestination:/x\n\nhi\u0000"]"#);
        assert_eq!(back[0].body, "hi");
    }

    #[test]
    fn header_values_escape_and_unescape_symmetrically() {
        for value in ["plain", "a:b", "line\nbreak\r", "back\\slash", "", "\\c"] {
            assert_eq!(unescape(&escape(value)), value, "{value:?}");
        }
        assert_eq!(escape("a:b\\"), "a\\cb\\\\");
        // Unknown escapes and a trailing backslash are kept.
        assert_eq!(unescape("a\\tb"), "a\\tb");
        assert_eq!(unescape("a\\"), "a\\");
    }

    #[test]
    fn frames_tolerate_heartbeats_crlf_and_missing_bodies() {
        assert_eq!(parse_frames(""), Vec::new());
        assert_eq!(parse_frames("\n\n\0\r\n"), Vec::new());
        let frames = parse_frames("\r\nSEND\r\ndestination:/x\r\n\r\nbody\0");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].command, "SEND");
        assert_eq!(frames[0].header("DESTINATION"), Some("/x"));
        assert_eq!(frames[0].body, "body");
        let bare = parse_frames("DISCONNECT\nreceipt:77");
        assert_eq!(bare[0].header("receipt"), Some("77"));
        assert_eq!(bare[0].body, "");
        // A header line without a colon is ignored; the first value of a repeated header wins.
        let frame = &parse_frames("SEND\nnoise\nid:1\nid:2\n\n\0")[0];
        assert_eq!(frame.headers.len(), 2);
        assert_eq!(frame.header("id"), Some("1"));
        assert_eq!(frame.header("missing"), None);
    }

    #[test]
    fn rendered_frames_parse_back() {
        let text = render(
            "MESSAGE",
            &[("destination", "/topic/t".into()), ("x", "a:b\nc".into())],
            "{\"k\":1}",
        );
        assert!(text.ends_with("\n\n{\"k\":1}\0"));
        let frame = &parse_frames(&text)[0];
        assert_eq!(frame.command, "MESSAGE");
        assert_eq!(frame.header("x"), Some("a:b\nc"));
        assert_eq!(frame.body, "{\"k\":1}");
    }

    #[test]
    fn receipts_answer_only_frames_that_ask() {
        let asked = &parse_frames("SUBSCRIBE\nreceipt:r-1\n\n\0")[0];
        assert_eq!(
            receipt(asked),
            vec!["RECEIPT\nreceipt-id:r-1\n\n\0".to_owned()]
        );
        let silent = &parse_frames("SUBSCRIBE\nid:1\n\n\0")[0];
        assert_eq!(receipt(silent), Vec::<String>::new());
    }

    #[test]
    fn transports_wrap_frames_for_sockjs_or_join_them() {
        assert_eq!(transport(false, &[]), None);
        assert_eq!(transport(true, &[]), None);
        assert_eq!(
            transport(false, &["A\0".into(), "B\0".into()]).as_deref(),
            Some("A\0B\0")
        );
        assert_eq!(
            transport(true, &["A\0".into(), "B\0".into()]).as_deref(),
            Some("a[\"A\\u0000\",\"B\\u0000\"]")
        );
        // SockJS clients may send one JSON string instead of an array.
        let frames = incoming(true, r#""SEND\ndestination:/x\n\nhi\u0000""#);
        assert_eq!(frames[0].body, "hi");
        assert_eq!(incoming(true, "not json"), Vec::new());
        assert_eq!(incoming(false, "SEND\n\nx\0")[0].body, "x");
    }
}
