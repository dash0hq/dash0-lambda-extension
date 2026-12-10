use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub struct StoredTrace {
    pub method: hyper::Method,
    pub path_and_query: String,
    pub headers: hyper::HeaderMap,
    pub body: Vec<u8>,
    pub invocation_ids: Vec<String>,
    /// The request carries the Lambda handler span. It is changed again when
    /// the return value is captured, so it is never flushed before
    /// the invocation ends.
    pub contains_handler_span: bool,
}

#[derive(Clone)]
pub struct StoredLog {
    pub method: hyper::Method,
    pub path_and_query: String,
    pub headers: hyper::HeaderMap,
    pub body: Vec<u8>,
}

pub fn store_log(log: StoredLog) {
    LOG_STORE.lock().push(log);
}

pub fn take_logs() -> Vec<StoredLog> {
    std::mem::take(&mut *LOG_STORE.lock())
}

#[allow(dead_code)]
pub fn snapshot_logs() -> Vec<StoredLog> {
    LOG_STORE.lock().clone()
}

static LOG_STORE: Lazy<Mutex<Vec<StoredLog>>> = Lazy::new(|| Mutex::new(Vec::new()));

#[derive(Clone)]
pub struct StoredMetric {
    pub method: hyper::Method,
    pub path_and_query: String,
    pub headers: hyper::HeaderMap,
    pub body: Vec<u8>,
}

pub fn store_metric(metric: StoredMetric) {
    METRIC_STORE.lock().push(metric);
}

pub fn take_metrics() -> Vec<StoredMetric> {
    std::mem::take(&mut *METRIC_STORE.lock())
}

#[allow(dead_code)]
pub fn snapshot_metrics() -> Vec<StoredMetric> {
    METRIC_STORE.lock().clone()
}

static METRIC_STORE: Lazy<Mutex<Vec<StoredMetric>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// Bytes of buffered OTLP logs and metrics.
pub fn buffered_bytes() -> usize {
    let logs: usize = LOG_STORE.lock().iter().map(|l| l.body.len()).sum();
    let metrics: usize = METRIC_STORE.lock().iter().map(|m| m.body.len()).sum();
    logs + metrics
}

static CURRENT_INVOCATION_ID: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));

/// Bumped whenever the current invocation changes, so a hot path can notice
/// a change without taking the lock.
pub static CURRENT_INVOCATION_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub fn store_current_invocation_id(invocation_id: &str) {
    *CURRENT_INVOCATION_ID.lock() = Some(invocation_id.to_string());
    CURRENT_INVOCATION_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

pub fn get_current_invocation_id() -> Option<String> {
    CURRENT_INVOCATION_ID.lock().clone()
}

static LAST_SEEN_INVOCATION_START: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));

pub fn store_last_seen_invocation_start(invocation_id: &str) {
    *LAST_SEEN_INVOCATION_START.lock() = Some(invocation_id.to_string());
}

pub fn get_last_seen_invocation_start() -> Option<String> {
    LAST_SEEN_INVOCATION_START.lock().clone()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryLog {
    pub time: String,
    pub r#type: String,
    pub record: serde_json::Value,
    #[serde(skip_deserializing)]
    pub invocation_id: Option<String>,
    #[serde(skip_deserializing)]
    pub trace_id: Option<String>,
    #[serde(skip_deserializing)]
    pub span_id: Option<String>,
    #[serde(skip_deserializing)]
    pub custom_attributes: Vec<(String, String)>,
}

pub fn store_runtime_done_notifier(sender: tokio::sync::oneshot::Sender<()>) {
    *RUNTIME_DONE_NOTIFIER.lock() = Some(sender);
}

pub fn take_runtime_done_notifier() -> Option<tokio::sync::oneshot::Sender<()>> {
    RUNTIME_DONE_NOTIFIER.lock().take()
}

static RUNTIME_DONE_NOTIFIER: Lazy<Mutex<Option<tokio::sync::oneshot::Sender<()>>>> =
    Lazy::new(|| Mutex::new(None));
