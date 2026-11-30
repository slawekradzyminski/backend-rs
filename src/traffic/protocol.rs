//! `ProtocolTrafficRecorder`: GraphQL and gRPC calls recorded as one summary row each, with
//! server-selected metadata only (never documents, arguments or error messages).

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use super::{Record, Traffic, TrafficEvent, sanitizer::Body};

/// A call being traced for a valid client session.
#[derive(Debug, Clone)]
pub(crate) struct Trace {
    pub id: String,
    session: String,
    timestamp: DateTime<Utc>,
    started: std::time::Instant,
}

/// What one call amounts to (`ProtocolDetails` without the correlation id).
#[derive(Debug, Clone)]
pub(crate) struct Summary {
    pub operation: String,
    pub outcome: String,
    pub codes: Vec<String>,
}

fn fixed(text: &str) -> Body {
    let length = i32::try_from(text.encode_utf16().count()).unwrap_or(i32::MAX);
    Body {
        text: text.to_owned(),
        truncated: false,
        original_length: length,
        stored_length: length,
    }
}

impl Traffic {
    /// `start`: a trace for a valid session header, otherwise none.
    #[must_use]
    pub(crate) fn start_protocol(session: Option<&str>) -> Option<Trace> {
        super::valid_session(session).map(|session| Trace {
            id: uuid::Uuid::new_v4().to_string(),
            session,
            timestamp: Utc::now(),
            started: std::time::Instant::now(),
        })
    }

    /// `complete`: the summary row and the live event.
    pub(crate) fn complete_protocol(
        &self,
        trace: Trace,
        owner: Option<String>,
        protocol: &str,
        path: &str,
        status: u16,
        summary: Summary,
    ) {
        let duration_ms = i64::try_from(trace.started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let mut details = Map::new();
        details.insert("protocol".into(), Value::from(protocol));
        details.insert("operation".into(), Value::from(summary.operation));
        details.insert("outcome".into(), Value::from(summary.outcome));
        details.insert(
            "codes".into(),
            Value::Array(summary.codes.into_iter().map(Value::String).collect()),
        );
        details.insert("correlationId".into(), Value::from(trace.id.clone()));
        let details = Value::Object(details);
        // `ProtocolTrafficRecorder` writes the summary with the application's indenting mapper.
        let text = crate::json::to_jackson_pretty(&details);
        self.push_event(TrafficEvent {
            protocol_details: Some(details),
            client_session_id: Some(trace.session.clone()),
            method: protocol.to_owned(),
            path: path.to_owned(),
            status,
            duration_ms,
            timestamp: trace.timestamp,
            owner_username: owner.clone(),
        });
        self.enqueue(Record {
            correlation_id: trace.id,
            client_session_id: Some(trace.session),
            owner_username: owner,
            timestamp: trace.timestamp,
            duration_ms,
            method: protocol.to_owned(),
            path: path.to_owned(),
            query_string: None,
            status: i32::from(status),
            request_content_type: Some("application/json".into()),
            request_headers: "{}".into(),
            request_body: fixed("{}"),
            response_headers: "{}".into(),
            response_content_type: Some("application/json".into()),
            response_body: fixed(&text),
        });
    }
}
