//! `/actuator/prometheus` in the Prometheus text format: the HTTP server timer, the process and
//! system gauges, the connection pool, the log event counter and the backend's own meters
//! (event relay, traffic buffers, rate limiting, password resets). Meter names, labels and
//! help texts are the ones the existing Grafana dashboards query, so they stay as they are.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::AppState;

/// The route pattern of the handler that answered (`/api/v1/products/{id}`).
#[derive(Debug, Clone)]
pub(crate) struct RouteTemplate(pub std::sync::Arc<str>);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HttpKey {
    method: &'static str,
    outcome: &'static str,
    status: u16,
    uri: String,
}

#[derive(Debug, Default, Clone, Copy)]
struct HttpStat {
    count: u64,
    sum: f64,
    max: f64,
}

/// Counters registered on first use, like `registry.counter(name, tags...)`.
type Lazy = BTreeMap<(&'static str, Vec<(&'static str, String)>), u64>;

static LAZY: Mutex<Lazy> = Mutex::new(BTreeMap::new());

/// Timers registered on first use (`graphql.request`, `graphql.datafetcher`): name without the
/// `_seconds` suffix, labels in Micrometer's alphabetical order.
type Timers = BTreeMap<(&'static str, Vec<(&'static str, String)>), HttpStat>;

static TIMERS: Mutex<Timers> = Mutex::new(BTreeMap::new());

/// Records one timed observation.
pub(crate) fn time(name: &'static str, labels: &[(&'static str, &str)], elapsed: Duration) {
    let key = (
        name,
        labels
            .iter()
            .map(|(label, value)| (*label, (*value).to_owned()))
            .collect(),
    );
    if let Ok(mut timers) = TIMERS.lock() {
        let stat = timers.entry(key).or_default();
        let seconds = elapsed.as_secs_f64();
        stat.count += 1;
        stat.sum += seconds;
        stat.max = stat.max.max(seconds);
    }
}
static LOG_EVENTS: [AtomicU64; 5] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
const LOG_LEVELS: [&str; 5] = ["debug", "error", "info", "trace", "warn"];

/// Counts one enabled log event (`logback.events`).
pub fn log_event(level: tracing::Level) {
    let index = match level {
        tracing::Level::DEBUG => 0,
        tracing::Level::ERROR => 1,
        tracing::Level::INFO => 2,
        tracing::Level::TRACE => 3,
        tracing::Level::WARN => 4,
    };
    LOG_EVENTS[index].fetch_add(1, Ordering::Relaxed);
}

/// Increments a counter registered on first use (`name` in Prometheus form, `_total` included).
pub(crate) fn increment(name: &'static str, labels: &[(&'static str, &str)]) {
    let key = (
        name,
        labels
            .iter()
            .map(|(label, value)| (*label, (*value).to_owned()))
            .collect(),
    );
    if let Ok(mut counters) = LAZY.lock() {
        *counters.entry(key).or_insert(0) += 1;
    }
}

/// A `tracing` layer counting the events that pass the level filter.
pub struct LogEvents;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogEvents {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        log_event(*event.metadata().level());
    }
}

/// CPU samples between scrapes, for the "recent" usage gauges.
#[derive(Debug, Default, Clone, Copy)]
struct CpuSample {
    at: Option<Instant>,
    process_ns: u64,
    system_busy: u64,
    system_total: u64,
}

pub(crate) struct Metrics {
    started: SystemTime,
    started_at: Instant,
    http: Mutex<BTreeMap<HttpKey, HttpStat>>,
    cpu: Mutex<CpuSample>,
}

impl Default for Metrics {
    fn default() -> Self {
        Metrics {
            started: SystemTime::now(),
            started_at: Instant::now(),
            http: Mutex::new(BTreeMap::new()),
            cpu: Mutex::new(CpuSample::default()),
        }
    }
}

/// Sample values always carry a fraction and switch to scientific notation outside
/// [1e-3, 1e7) (`0.0`, `3.0`, `1.796065133356E9`).
#[must_use]
pub(crate) fn format_double(value: f64) -> String {
    if value == 0.0 {
        return "0.0".into();
    }
    let magnitude = value.abs();
    if (1e-3..1e7).contains(&magnitude) {
        let text = format!("{value}");
        if text.contains('.') {
            text
        } else {
            format!("{text}.0")
        }
    } else {
        let text = format!("{value:e}");
        let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
        let mantissa = if mantissa.contains('.') {
            mantissa.to_owned()
        } else {
            format!("{mantissa}.0")
        };
        format!("{mantissa}E{exponent}")
    }
}

#[expect(clippy::cast_precision_loss, reason = "counters stay far below 2^52")]
fn float(value: u64) -> f64 {
    value as f64
}

/// The `method` label (any other token is `OTHER`, so clients cannot create label values).
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::CONNECT => "CONNECT",
        _ => "OTHER",
    }
}

/// The `uri` label: the handler's pattern, with the static resource handlers' own patterns;
/// `/**` for an unmatched 404; `UNKNOWN` when no handler ran.
fn uri_label(template: Option<&str>, path: &str, status: u16, unmatched: bool) -> String {
    if path.starts_with("/swagger-ui/") {
        return if template.is_some() && status == 200 && path.ends_with("index.html") {
            "/swagger-ui/*index.html".into()
        } else {
            "/swagger-ui/**".into()
        };
    }
    match template {
        Some(template) if template.starts_with("/actuator/health/") => "/actuator/health/**".into(),
        Some(template) => template.to_owned(),
        None if unmatched && status == 404 => "/**".into(),
        None => "UNKNOWN".into(),
    }
}

fn outcome(status: u16) -> &'static str {
    match status {
        100..=199 => "INFORMATIONAL",
        200..=299 => "SUCCESS",
        300..=399 => "REDIRECTION",
        400..=499 => "CLIENT_ERROR",
        _ => "SERVER_ERROR",
    }
}

impl Metrics {
    /// One served request (`http.server.requests`).
    pub(crate) fn record(
        &self,
        method: &Method,
        path: &str,
        response: &Response,
        elapsed: Duration,
    ) {
        let status = response.status().as_u16();
        let template = response
            .extensions()
            .get::<RouteTemplate>()
            .map(|template| template.0.to_string());
        let unmatched = response
            .extensions()
            .get::<crate::traffic::Unmatched>()
            .is_some();
        let key = HttpKey {
            method: method_label(method),
            outcome: outcome(status),
            status,
            uri: uri_label(template.as_deref(), path, status, unmatched),
        };
        if let Ok(mut http) = self.http.lock() {
            let stat = http.entry(key).or_default();
            let seconds = elapsed.as_secs_f64();
            stat.count += 1;
            stat.sum += seconds;
            stat.max = stat.max.max(seconds);
        }
    }

    fn render(&self, state: &AppState) -> String {
        let mut out = String::new();
        let mut family = |name: &str, help: &str, kind: &str, samples: &[(String, f64)]| {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            for (labels, value) in samples {
                let _ = writeln!(out, "{name}{labels} {}", format_double(*value));
            }
        };
        let plain = |value: f64| vec![(String::new(), value)];

        // Application meters.
        let relay = &state.relay;
        family(
            "events_relay_duplicates_total",
            "Domain events the broker rejected as already received, marked published without a copy",
            "counter",
            &plain(float(relay.duplicates.load(Ordering::Relaxed))),
        );
        family(
            "events_relay_failures_total",
            "Relay runs that could not reach the broker or the database",
            "counter",
            &plain(float(relay.failures.load(Ordering::Relaxed))),
        );
        #[expect(clippy::cast_precision_loss, reason = "a count of rows")]
        let pending = relay.pending.load(Ordering::Relaxed) as f64;
        family(
            "events_relay_pending",
            "Domain events not yet published to the broker (broker transport)",
            "gauge",
            &plain(pending),
        );
        family(
            "events_relay_published_total",
            "Domain events published to the broker",
            "counter",
            &plain(float(relay.published.load(Ordering::Relaxed))),
        );
        family(
            "events_relay_skipped_total",
            "Unpublished domain events older than events.broker.max-age, marked without sending",
            "counter",
            &plain(float(relay.skipped.load(Ordering::Relaxed))),
        );
        let traffic = state.traffic.meters();
        family(
            "traffic_events_dropped_total",
            " ",
            "counter",
            &plain(float(traffic.events_dropped)),
        );
        family(
            "traffic_events_pending",
            " ",
            "gauge",
            &plain(float(traffic.events_pending)),
        );
        family(
            "traffic_persistence_dropped_total",
            " ",
            "counter",
            &plain(float(traffic.persistence_dropped)),
        );
        family(
            "traffic_persistence_failed_total",
            " ",
            "counter",
            &plain(float(traffic.persistence_failed)),
        );
        family(
            "traffic_persistence_pending",
            " ",
            "gauge",
            &plain(float(traffic.persistence_pending)),
        );
        if let Ok(counters) = LAZY.lock() {
            let mut names: Vec<&'static str> = counters.keys().map(|(name, _)| *name).collect();
            names.dedup();
            for name in names {
                let samples: Vec<(String, f64)> = counters
                    .iter()
                    .filter(|((counter, _), _)| *counter == name)
                    .map(|((_, labels), value)| (label_text(labels), float(*value)))
                    .collect();
                family(name, " ", "counter", &samples);
            }
        }

        // Logging, pool, process and system.
        let levels: Vec<(String, f64)> = LOG_LEVELS
            .iter()
            .zip(&LOG_EVENTS)
            .map(|(level, count)| {
                (
                    format!("{{level=\"{level}\"}}"),
                    float(count.load(Ordering::Relaxed)),
                )
            })
            .collect();
        family(
            "logback_events_total",
            "Number of log events that were enabled by the effective log level",
            "counter",
            &levels,
        );
        let size = f64::from(state.pool.size());
        #[expect(clippy::cast_precision_loss, reason = "a pool of ten")]
        let idle = state.pool.num_idle() as f64;
        let max = f64::from(state.pool.options().get_max_connections());
        let min = f64::from(state.pool.options().get_min_connections());
        let pool = |value: f64| vec![("{pool=\"HikariPool-1\"}".to_owned(), value)];
        family(
            "hikaricp_connections",
            "Total connections",
            "gauge",
            &pool(size),
        );
        family(
            "hikaricp_connections_active",
            "Active connections",
            "gauge",
            &pool(size - idle),
        );
        family(
            "hikaricp_connections_idle",
            "Idle connections",
            "gauge",
            &pool(idle),
        );
        family(
            "hikaricp_connections_max",
            "Max connections",
            "gauge",
            &pool(max),
        );
        family(
            "hikaricp_connections_min",
            "Min connections",
            "gauge",
            &pool(min),
        );
        let source = |value: f64| vec![("{name=\"dataSource\"}".to_owned(), value)];
        family(
            "jdbc_connections_active",
            "Current number of active connections that have been allocated from the data source.",
            "gauge",
            &source(size - idle),
        );
        family(
            "jdbc_connections_idle",
            "Number of established but idle connections.",
            "gauge",
            &source(idle),
        );
        family(
            "jdbc_connections_max",
            "Maximum number of active connections that can be allocated at the same time.",
            "gauge",
            &source(max),
        );
        family(
            "jdbc_connections_min",
            "Minimum number of idle connections in the pool.",
            "gauge",
            &source(min),
        );
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let (process_cpu, system_cpu, process_ns) = self.cpu_usage(cpus);
        #[expect(clippy::cast_precision_loss, reason = "nanoseconds of CPU time")]
        let process_ns = process_ns as f64;
        family(
            "process_cpu_time_ns_total",
            "The \"cpu time\" used by the Java Virtual Machine process",
            "counter",
            &plain(process_ns),
        );
        family(
            "process_cpu_usage",
            "The \"recent cpu usage\" for the Java Virtual Machine process",
            "gauge",
            &plain(process_cpu),
        );
        if let Some((open, limit)) = open_files() {
            family(
                "process_files_max_files",
                "The maximum file descriptor count",
                "gauge",
                &plain(limit),
            );
            family(
                "process_files_open_files",
                "The open file descriptor count",
                "gauge",
                &plain(open),
            );
        }
        family(
            "process_start_time_seconds",
            "Start time of the process since unix epoch.",
            "gauge",
            &plain(
                self.started
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64(),
            ),
        );
        family(
            "process_uptime_seconds",
            "The uptime of the Java virtual machine",
            "gauge",
            &plain(self.started_at.elapsed().as_secs_f64()),
        );
        #[expect(clippy::cast_precision_loss, reason = "a processor count")]
        let cpu_count = cpus as f64;
        family(
            "system_cpu_count",
            "The number of processors available to the Java virtual machine",
            "gauge",
            &plain(cpu_count),
        );
        family(
            "system_cpu_usage",
            "The \"recent cpu usage\" of the system the application is running in",
            "gauge",
            &plain(system_cpu),
        );
        if let Some(load) = load_average() {
            family(
                "system_load_average_1m",
                "The sum of the number of runnable entities queued to available processors and the number of runnable entities running on the available processors averaged over a period of time",
                "gauge",
                &plain(load),
            );
        }

        // Timers registered on use.
        let timers = TIMERS
            .lock()
            .map_or_else(|_| BTreeMap::new(), |t| t.clone());
        let mut timer_names: Vec<&'static str> = timers.keys().map(|(name, _)| *name).collect();
        timer_names.dedup();
        for name in timer_names {
            let series: Vec<(String, HttpStat)> = timers
                .iter()
                .filter(|((timer, _), _)| *timer == name)
                .map(|((_, labels), stat)| (label_text(labels), *stat))
                .collect();
            let _ = writeln!(out, "# HELP {name}_seconds  ");
            let _ = writeln!(out, "# TYPE {name}_seconds summary");
            for (labels, stat) in &series {
                let _ = writeln!(out, "{name}_seconds_count{labels} {}", stat.count);
                let _ = writeln!(
                    out,
                    "{name}_seconds_sum{labels} {}",
                    format_double(stat.sum)
                );
            }
            let _ = writeln!(out, "# HELP {name}_seconds_max  ");
            let _ = writeln!(out, "# TYPE {name}_seconds_max gauge");
            for (labels, stat) in &series {
                let _ = writeln!(
                    out,
                    "{name}_seconds_max{labels} {}",
                    format_double(stat.max)
                );
            }
        }

        // HTTP server requests.
        let http = self
            .http
            .lock()
            .map_or_else(|_| BTreeMap::new(), |h| h.clone());
        if !http.is_empty() {
            let labels = |key: &HttpKey| {
                format!(
                    "{{error=\"none\",exception=\"none\",method=\"{}\",outcome=\"{}\",status=\"{}\",uri=\"{}\"}}",
                    key.method, key.outcome, key.status, key.uri
                )
            };
            let _ = writeln!(out, "# HELP http_server_requests_seconds  ");
            let _ = writeln!(out, "# TYPE http_server_requests_seconds summary");
            for (key, stat) in &http {
                let _ = writeln!(
                    out,
                    "http_server_requests_seconds_count{} {}",
                    labels(key),
                    stat.count
                );
                let _ = writeln!(
                    out,
                    "http_server_requests_seconds_sum{} {}",
                    labels(key),
                    format_double(stat.sum)
                );
            }
            let _ = writeln!(out, "# HELP http_server_requests_seconds_max  ");
            let _ = writeln!(out, "# TYPE http_server_requests_seconds_max gauge");
            for (key, stat) in &http {
                let _ = writeln!(
                    out,
                    "http_server_requests_seconds_max{} {}",
                    labels(key),
                    format_double(stat.max)
                );
            }
        }
        out
    }

    /// The process and system CPU usage since the previous scrape (0 to 1), and the process's
    /// CPU time.
    fn cpu_usage(&self, cpus: usize) -> (f64, f64, u64) {
        let now = Instant::now();
        let process_ns = process_cpu_ns().unwrap_or(0);
        let (busy, total) = system_cpu_ticks().unwrap_or((0, 0));
        let Ok(mut last) = self.cpu.lock() else {
            return (0.0, 0.0, process_ns);
        };
        let (process, system) = match last.at {
            Some(at) => {
                let wall = now.duration_since(at).as_secs_f64() * 1e9;
                #[expect(clippy::cast_precision_loss, reason = "nanoseconds and ticks")]
                let process = if wall > 0.0 {
                    (process_ns.saturating_sub(last.process_ns) as f64 / wall / cpus as f64)
                        .clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let total_delta = total.saturating_sub(last.system_total);
                #[expect(clippy::cast_precision_loss, reason = "ticks")]
                let system = if total_delta > 0 {
                    busy.saturating_sub(last.system_busy) as f64 / total_delta as f64
                } else {
                    0.0
                };
                (process, system)
            }
            None => (0.0, 0.0),
        };
        *last = CpuSample {
            at: Some(now),
            process_ns,
            system_busy: busy,
            system_total: total,
        };
        (process, system, process_ns)
    }
}

fn label_text(labels: &[(&'static str, String)]) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let inner: Vec<String> = labels
        .iter()
        .map(|(name, value)| {
            format!(
                "{name}=\"{}\"",
                value.replace('\\', "\\\\").replace('"', "\\\"")
            )
        })
        .collect();
    format!("{{{}}}", inner.join(","))
}

/// `utime + stime` of this process in nanoseconds (Linux `/proc`).
fn process_cpu_ns() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let after = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    let user: u64 = fields.get(11)?.parse().ok()?;
    let system: u64 = fields.get(12)?.parse().ok()?;
    // USER_HZ is 100 on every Linux the image runs on.
    Some((user + system) * 10_000_000)
}

/// Busy and total ticks of all CPUs (Linux `/proc/stat`).
fn system_cpu_ticks() -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().next()?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|value| value.parse().ok())
        .collect();
    let total: u64 = values.iter().sum();
    let idle = values.get(3).copied().unwrap_or(0) + values.get(4).copied().unwrap_or(0);
    Some((total.saturating_sub(idle), total))
}

/// Open descriptors and the soft limit (Linux `/proc`).
fn open_files() -> Option<(f64, f64)> {
    let open = std::fs::read_dir("/proc/self/fd").ok()?.count();
    let limits = std::fs::read_to_string("/proc/self/limits").ok()?;
    let soft: f64 = limits
        .lines()
        .find(|line| line.starts_with("Max open files"))?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    #[expect(clippy::cast_precision_loss, reason = "a descriptor count")]
    Some((open as f64, soft))
}

fn load_average() -> Option<f64> {
    std::fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// `GET /actuator/prometheus`.
pub(crate) async fn prometheus(State(state): State<AppState>) -> Response {
    let body = state.metrics.render(&state);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain;version=0.0.4;charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_always_carry_a_fraction() {
        assert_eq!(format_double(0.0), "0.0");
        assert_eq!(format_double(3.0), "3.0");
        assert_eq!(format_double(0.25), "0.25");
        assert_eq!(format_double(1_796_065_133.356), "1.796065133356E9");
        assert_eq!(format_double(10_000_000.0), "1.0E7");
        assert_eq!(format_double(0.000_5), "5.0E-4");
    }

    #[test]
    fn uri_labels_use_route_patterns() {
        assert_eq!(
            uri_label(
                Some("/api/v1/products/{id}"),
                "/api/v1/products/1",
                404,
                false
            ),
            "/api/v1/products/{id}"
        );
        assert_eq!(uri_label(None, "/nope", 404, true), "/**");
        assert_eq!(uri_label(None, "/api/v1/products", 405, true), "UNKNOWN");
        assert_eq!(uri_label(None, "/api/v1/users/me", 401, false), "UNKNOWN");
        assert_eq!(
            uri_label(
                Some("/swagger-ui/{file}"),
                "/swagger-ui/index.html",
                200,
                false
            ),
            "/swagger-ui/*index.html"
        );
        assert_eq!(
            uri_label(Some("/swagger-ui/{file}"), "/swagger-ui/x.js", 404, false),
            "/swagger-ui/**"
        );
        assert_eq!(
            uri_label(
                Some("/actuator/health/{group}"),
                "/actuator/health/liveness",
                200,
                false
            ),
            "/actuator/health/**"
        );
    }

    #[test]
    fn doubles_switch_to_scientific_at_the_bounds() {
        assert_eq!(format_double(-0.0), "0.0");
        assert_eq!(format_double(-2.5), "-2.5");
        assert_eq!(format_double(0.001), "0.001");
        assert_eq!(format_double(0.000_999), "9.99E-4");
        assert_eq!(format_double(9_999_999.0), "9999999.0");
        assert_eq!(format_double(-12_345_678.0), "-1.2345678E7");
        assert_eq!(format_double(1e21), "1.0E21");
    }

    #[test]
    fn outcomes_group_status_classes() {
        assert_eq!(outcome(101), "INFORMATIONAL");
        assert_eq!(outcome(200), "SUCCESS");
        assert_eq!(outcome(299), "SUCCESS");
        assert_eq!(outcome(304), "REDIRECTION");
        assert_eq!(outcome(404), "CLIENT_ERROR");
        assert_eq!(outcome(499), "CLIENT_ERROR");
        assert_eq!(outcome(500), "SERVER_ERROR");
        assert_eq!(outcome(599), "SERVER_ERROR");
        assert_eq!(outcome(99), "SERVER_ERROR");
    }

    #[test]
    fn unknown_methods_share_one_label() {
        assert_eq!(method_label(&Method::GET), "GET");
        assert_eq!(method_label(&Method::CONNECT), "CONNECT");
        assert_eq!(
            method_label(&Method::from_bytes(b"PROPFIND").unwrap()),
            "OTHER"
        );
        assert_eq!(method_label(&Method::from_bytes(b"get").unwrap()), "OTHER");
    }

    #[test]
    fn label_values_are_escaped() {
        assert_eq!(label_text(&[]), "");
        assert_eq!(
            label_text(&[("a", "x".into()), ("b", r#"q"u\o"#.into())]),
            r#"{a="x",b="q\"u\\o"}"#
        );
    }

    #[test]
    fn swagger_paths_without_a_handler_are_grouped() {
        assert_eq!(
            uri_label(None, "/swagger-ui/index.html", 200, true),
            "/swagger-ui/**"
        );
        assert_eq!(
            uri_label(
                Some("/swagger-ui/{file}"),
                "/swagger-ui/index.html",
                304,
                false
            ),
            "/swagger-ui/**"
        );
        assert_eq!(uri_label(None, "/x", 500, true), "UNKNOWN");
    }

    #[test]
    fn requests_are_counted_per_method_status_and_template() {
        let metrics = Metrics::default();
        let mut found = Response::new(axum::body::Body::empty());
        found
            .extensions_mut()
            .insert(RouteTemplate("/api/v1/products/{id}".into()));
        metrics.record(
            &Method::GET,
            "/api/v1/products/1",
            &found,
            Duration::from_millis(30),
        );
        metrics.record(
            &Method::GET,
            "/api/v1/products/2",
            &found,
            Duration::from_millis(10),
        );
        let mut missing = Response::new(axum::body::Body::empty());
        *missing.status_mut() = StatusCode::NOT_FOUND;
        missing.extensions_mut().insert(crate::traffic::Unmatched);
        metrics.record(&Method::POST, "/nope", &missing, Duration::from_millis(5));
        let http = metrics.http.lock().unwrap();
        assert_eq!(http.len(), 2);
        let products = http
            .get(&HttpKey {
                method: "GET",
                outcome: "SUCCESS",
                status: 200,
                uri: "/api/v1/products/{id}".into(),
            })
            .unwrap();
        assert_eq!(products.count, 2);
        assert!((products.sum - 0.04).abs() < 1e-9);
        assert!((products.max - 0.03).abs() < 1e-9);
        assert!(http.contains_key(&HttpKey {
            method: "POST",
            outcome: "CLIENT_ERROR",
            status: 404,
            uri: "/**".into(),
        }));
    }
}
