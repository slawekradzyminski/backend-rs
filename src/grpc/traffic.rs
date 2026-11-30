//! `GrpcTrafficInterceptor`: a call to the inventory service with a valid
//! `x-client-session-id` is recorded as one `GRPC` summary row and event, and its trailers carry
//! `x-correlation-id`. The status is read where gRPC sends it: the headers of a trailers-only
//! answer or the trailers after the message; a call dropped before either is `CANCELLED`.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::http::{HeaderMap, HeaderValue, Request, Response};
use http_body::{Body, Frame};
use tower::{Layer, Service};

use super::Caller;
use crate::traffic::Traffic;
use crate::traffic::protocol::{Summary, Trace};

const CODES: [&str; 17] = [
    "OK",
    "CANCELLED",
    "UNKNOWN",
    "INVALID_ARGUMENT",
    "DEADLINE_EXCEEDED",
    "NOT_FOUND",
    "ALREADY_EXISTS",
    "PERMISSION_DENIED",
    "RESOURCE_EXHAUSTED",
    "FAILED_PRECONDITION",
    "ABORTED",
    "OUT_OF_RANGE",
    "UNIMPLEMENTED",
    "INTERNAL",
    "UNAVAILABLE",
    "DATA_LOSS",
    "UNAUTHENTICATED",
];

#[derive(Clone)]
pub(crate) struct TrafficLayer {
    traffic: Arc<Traffic>,
}

impl TrafficLayer {
    pub(crate) fn new(state: &crate::AppState) -> Self {
        TrafficLayer {
            traffic: Arc::clone(&state.traffic),
        }
    }
}

impl<S> Layer<S> for TrafficLayer {
    type Service = TrafficService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TrafficService {
            inner,
            traffic: Arc::clone(&self.traffic),
        }
    }
}

#[derive(Clone)]
pub(crate) struct TrafficService<S> {
    inner: S,
    traffic: Arc<Traffic>,
}

/// The pending record of one traced call.
struct Recorder {
    traffic: Arc<Traffic>,
    trace: Option<Trace>,
    caller: Caller,
    path: String,
}

impl Recorder {
    fn correlation(&self) -> Option<HeaderValue> {
        self.trace
            .as_ref()
            .and_then(|trace| HeaderValue::from_str(&trace.id).ok())
    }

    fn finish(&mut self, code: u16) {
        let Some(trace) = self.trace.take() else {
            return;
        };
        let name = CODES.get(usize::from(code)).copied().unwrap_or("UNKNOWN");
        let operation = self.path.rsplit('/').next().unwrap_or_default().to_owned();
        self.traffic.complete_protocol(
            trace,
            self.caller.0.get().cloned(),
            "GRPC",
            &self.path,
            code,
            Summary {
                operation,
                outcome: if code == 0 { "SUCCESS" } else { "ERROR" }.into(),
                codes: vec![name.to_owned()],
            },
        );
    }

    /// Marks trailers (or trailers-only headers): the correlation id added, the call recorded.
    fn close(&mut self, trailers: &mut HeaderMap) {
        let Some(code) = trailers
            .get("grpc-status")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u16>().ok())
        else {
            return;
        };
        if let Some(value) = self.correlation() {
            trailers.insert("x-correlation-id", value);
        }
        self.finish(code);
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // The client left before the status was sent.
        self.finish(1);
    }
}

impl<S, B, R> Service<Request<B>> for TrafficService<S>
where
    S: Service<Request<B>, Response = Response<R>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Response = Response<TracedBody<R>>;
    type Error = S::Error;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        let path = request.uri().path().to_owned();
        let caller = Caller::default();
        request.extensions_mut().insert(caller.clone());
        let trace = if path.starts_with(&format!("/{}/", super::SERVICE)) {
            Traffic::start_protocol(
                request
                    .headers()
                    .get(crate::traffic::SESSION_HEADER)
                    .and_then(|value| value.to_str().ok()),
            )
        } else {
            None
        };
        let mut recorder = trace.map(|trace| Recorder {
            traffic: Arc::clone(&self.traffic),
            trace: Some(trace),
            caller,
            path,
        });
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let mut response = inner.call(request).await?;
            if let Some(recorder) = recorder.as_mut() {
                // A trailers-only answer (every error) carries the status in its headers.
                recorder.close(response.headers_mut());
            }
            Ok(response.map(|body| TracedBody {
                inner: body,
                recorder,
            }))
        })
    }
}

pin_project_lite::pin_project! {
    /// The response body, with the correlation id added to the trailers.
    pub(crate) struct TracedBody<B> {
        #[pin]
        inner: B,
        recorder: Option<Recorder>,
    }
}

impl<B: Body> Body for TracedBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.project();
        match this.inner.poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                let frame = match frame.into_trailers() {
                    Ok(mut trailers) => {
                        if let Some(recorder) = this.recorder.as_mut() {
                            recorder.close(&mut trailers);
                        }
                        Frame::trailers(trailers)
                    }
                    Err(frame) => frame,
                };
                Poll::Ready(Some(Ok(frame)))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}
