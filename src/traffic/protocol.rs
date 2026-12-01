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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_valid_sessions_are_traced() {
        assert!(Traffic::start_protocol(None).is_none());
        assert!(Traffic::start_protocol(Some("short")).is_none());
        let trace = Traffic::start_protocol(Some(" session-0123456789 ")).unwrap();
        assert_eq!(trace.session, "session-0123456789");
        assert!(uuid::Uuid::parse_str(&trace.id).is_ok());
        assert_eq!(fixed("{}").original_length, 2);
        assert_eq!(fixed("\u{1F600}").stored_length, 2);
    }

    #[tokio::test]
    async fn a_completed_call_queues_one_row_and_one_event() {
        let config = crate::config::Config::from_vars(
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into(),
        )
        .unwrap();
        let pool = sqlx::PgPool::connect_lazy("postgres://user:pass@127.0.0.1:1/none").unwrap();
        let traffic = Traffic::new(&config.traffic, pool);
        let trace = Traffic::start_protocol(Some("session-0123456789")).unwrap();
        let id = trace.id.clone();
        traffic.complete_protocol(
            trace,
            Some("alice".into()),
            "GRAPHQL",
            "/api/v1/graphql",
            200,
            Summary {
                operation: "query products".into(),
                outcome: "SUCCESS".into(),
                codes: vec!["A".into()],
            },
        );
        let meters = traffic.meters();
        assert_eq!(meters.events_pending, 1);
        assert_eq!(meters.persistence_pending, 1);
        let pending = traffic.pending.lock().unwrap();
        let record = pending.front().unwrap();
        assert_eq!(record.correlation_id, id);
        assert_eq!(record.method, "GRAPHQL");
        assert_eq!(record.owner_username.as_deref(), Some("alice"));
        assert_eq!(record.request_body.text, "{}");
        assert_eq!(
            record.response_body.text,
            format!(
                "{{\n  \"protocol\" : \"GRAPHQL\",\n  \"operation\" : \"query products\",\n  \"outcome\" : \"SUCCESS\",\n  \"codes\" : [ \"A\" ],\n  \"correlationId\" : \"{id}\"\n}}"
            )
        );
    }
}
