use std::collections::{HashMap, VecDeque};

use once_cell::sync::Lazy;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::trace::v1::Status;
use parking_lot::Mutex;

use super::invocation_data::{StoredTrace, TelemetryLog};
use crate::otlp::span_link_extractor::SpanLinks;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvocationState {
    Pending,
    Done,
}

#[derive(Clone)]
pub struct InvocationEntry {
    pub state: InvocationState,
    pub event_payload: Option<String>,
    pub return_value: Option<String>,
    pub span_id: Option<String>,
    pub root_span_id: Option<String>,
    pub trace_id: Option<String>,
    pub parent_span_id: Option<String>,
    pub sampled: bool,
    /// Raw _X_AMZN_TRACE_ID header value, kept for visibility on the root span.
    pub x_amzn_trace_id: Option<String>,
    pub init_duration: f64,
    pub duration: f64,
    pub billed_duration: f64,
    pub start_time: f64,
    pub end_time: f64,
    pub memory_usage: u64,
    pub handler_attributes: Vec<KeyValue>,
    pub handler_status: Option<Status>,
    pub traces: Vec<StoredTrace>,
    pub logs: Vec<TelemetryLog>,
    /// Approximate bytes held by `logs`. Kept in step by `push_log` and the
    /// telemetry log take functions.
    pub logs_bytes: usize,
    /// (trace ID, parent span ID) of child spans that were flushed before the
    /// invocation ended. See `remember_flushed_span_ids`.
    pub flushed_span_ids: Option<(Vec<u8>, Vec<u8>)>,
    /// Trace ID of the first non-handler span received for this invocation.
    /// All spans of the invocation share the handler's trace, so this is the
    /// trace ID before the handler span arrives. Kept apart from `trace_id`,
    /// which `store_span_ids` compares against to pick the root span's parent.
    pub child_trace_id: Option<String>,
    /// (trace ID, `Parent`) from a sampled `_X_AMZN_TRACE_ID` at INVOKE. It
    /// is the Lambda function segment only with Active tracing; see
    /// `function_segment`. In X-Ray mode the segment reaches Dash0 through
    /// X-Ray, and logs link to it.
    pub xray_segment_ids: Option<(String, String)>,
    /// Whether the handler span has arrived and set `trace_id` and `span_id`.
    pub handler_seen: bool,
    /// Whether any `/v1/traces` request arrived while this invocation ran.
    /// Without one, no SDK is running, whatever `AWS_LAMBDA_EXEC_WRAPPER` says.
    pub spans_received: bool,
    /// HTTP semconv attributes of an API Gateway v1/v2 or ALB event and
    /// messaging attributes of a Kafka event, extracted before secret masking
    /// runs on the stored `event_payload`. Masking (default rule `.*key.*`,
    /// case-insensitive) corrupts structural fields like HTTP API v2's
    /// `routeKey` and Kafka `records` entries whose topic matches a rule, so
    /// this must come from the raw bytes, not from `event_payload`. Empty for
    /// other triggers.
    pub raw_event_attributes: Vec<KeyValue>,
    /// Span name derived from the same pre-masking extraction, set only when
    /// DASH0_ENABLE_API_GATEWAY_SPAN_NAME is enabled.
    pub http_span_name: Option<String>,
    /// Span links to the producers of the event's messages, from the same
    /// pre-masking extraction: masking and truncation drop Kafka headers.
    pub raw_event_links: SpanLinks,
    /// DASH0_NEXT: the invocation is over (see `mark_finished`).
    pub finished: bool,
    /// DASH0_NEXT: the spans of the finished invocation were built (see
    /// `take_finalizable`). Set once, so a repeated signal builds nothing.
    pub finalized: bool,
}

impl Default for InvocationEntry {
    fn default() -> Self {
        Self {
            state: InvocationState::Pending,
            event_payload: None,
            return_value: None,
            span_id: None,
            root_span_id: None,
            trace_id: None,
            parent_span_id: None,
            sampled: false,
            x_amzn_trace_id: None,
            init_duration: 0.0,
            duration: 0.0,
            billed_duration: 0.0,
            start_time: 0.0,
            end_time: 0.0,
            memory_usage: 0,
            handler_attributes: Vec::new(),
            handler_status: None,
            traces: Vec::new(),
            logs: Vec::new(),
            logs_bytes: 0,
            flushed_span_ids: None,
            child_trace_id: None,
            xray_segment_ids: None,
            handler_seen: false,
            spans_received: false,
            raw_event_attributes: Vec::new(),
            http_span_name: None,
            raw_event_links: SpanLinks::default(),
            finished: false,
            finalized: false,
        }
    }
}

impl InvocationEntry {
    pub fn push_log(&mut self, log: TelemetryLog) {
        self.logs_bytes += telemetry_log_size(&log);
        self.logs.push(log);
    }

    /// (trace ID, span ID) that this invocation's logs link to, and whether
    /// they are final, i.e. won't change before the invocation ends.
    ///
    /// - X-Ray mode: the Lambda function segment from `_X_AMZN_TRACE_ID`,
    ///   known at INVOKE. Without a function segment, the handler span.
    /// - Otherwise: the extension's root span, in the handler's trace. Until
    ///   the handler span arrives, a child span tells the trace.
    fn log_ids(&self) -> (Option<String>, Option<String>, bool) {
        if crate::config::user::is_xray_traces_enabled() {
            if let Some((trace_id, segment_id)) = self.function_segment() {
                return (Some(trace_id), Some(segment_id), true);
            }
            return (
                self.trace_id.clone(),
                self.span_id.clone(),
                self.handler_seen,
            );
        }
        let trace_id = if self.handler_seen {
            self.trace_id.clone()
        } else {
            self.child_trace_id
                .clone()
                .or_else(|| self.trace_id.clone())
        };
        // Without auto-instrumentation no spans arrive; the root span then
        // uses the trace from INVOKE.
        let trace_final = self.handler_seen
            || self.child_trace_id.is_some()
            || (crate::config::is_auto_instrumented_disabled() && self.trace_id.is_some());
        let span_id = self.root_span_id.clone().or_else(|| self.span_id.clone());
        (
            trace_id,
            span_id,
            trace_final && self.root_span_id.is_some(),
        )
    }

    /// (trace ID, segment ID) of the Lambda function segment, when Lambda
    /// records one. Only with Active tracing does the runtime's `Parent` point
    /// at the function segment, and then it differs from the INVOKE `Parent`,
    /// the Lambda service segment. With PassThrough both carry the caller's
    /// `Parent`, such as API Gateway's subsegment, even when sampled.
    fn function_segment(&self) -> Option<(String, String)> {
        let (trace_id, segment_id) = self.xray_segment_ids.as_ref()?;
        let (_, invoke_parent, _) =
            crate::otlp::span_link_extractor::parse_amzn_trace_id(self.x_amzn_trace_id.as_ref()?)?;
        (hex::encode(invoke_parent) != *segment_id).then(|| (trace_id.clone(), segment_id.clone()))
    }
}

/// Approximate memory a telemetry log takes, used for buffer accounting and
/// for splitting log exports into chunks (it exceeds the encoded size).
pub fn telemetry_log_size(log: &TelemetryLog) -> usize {
    let record = match &log.record {
        serde_json::Value::String(s) => s.len(),
        other => other.to_string().len(),
    };
    // What the record takes in memory beyond its body: the struct, its
    // strings, and allocator and vector slack. A flood of empty lines is
    // nearly all of this, so counting less lets the buffer hold far more
    // than DASH0_MAX_BUFFER_SIZE.
    let strings = log.time.len()
        + log.r#type.len()
        + [&log.invocation_id, &log.trace_id, &log.span_id]
            .iter()
            .map(|s| s.as_ref().map_or(0, String::len))
            .sum::<usize>()
        + log
            .custom_attributes
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>();
    record + std::mem::size_of::<TelemetryLog>() + strings + 64
}

static INVOCATION_STORE: Lazy<Mutex<HashMap<String, InvocationEntry>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

pub fn get_or_create(invocation_id: &str) -> InvocationEntry {
    let mut store = INVOCATION_STORE.lock();
    store.entry(invocation_id.to_string()).or_default().clone()
}

pub fn update<F>(invocation_id: &str, update_fn: F)
where
    F: FnOnce(&mut InvocationEntry),
{
    let mut store = INVOCATION_STORE.lock();
    let entry = store.entry(invocation_id.to_string()).or_default();
    update_fn(entry);
}

pub fn get(invocation_id: &str) -> Option<InvocationEntry> {
    INVOCATION_STORE.lock().get(invocation_id).cloned()
}

/// Lightweight getter: returns only the event_payload, avoiding a full entry clone.
pub fn get_event_payload(invocation_id: &str) -> Option<String> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .and_then(|e| e.event_payload.clone())
}

/// Lightweight getter: returns the pre-masking event attributes, HTTP span
/// name and span links, avoiding a full entry clone.
pub fn get_raw_event_data(invocation_id: &str) -> (Vec<KeyValue>, Option<String>, SpanLinks) {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .map(|e| {
            (
                e.raw_event_attributes.clone(),
                e.http_span_name.clone(),
                e.raw_event_links.clone(),
            )
        })
        .unwrap_or_default()
}

/// Lightweight getter: whether IDs of early-flushed child spans are recorded.
pub fn has_flushed_span_ids(invocation_id: &str) -> bool {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .is_some_and(|e| e.flushed_span_ids.is_some())
}

/// Lightweight getter: returns the IDs of early-flushed child spans.
pub fn get_flushed_span_ids(invocation_id: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .and_then(|e| e.flushed_span_ids.clone())
}

/// Lightweight getter: returns only the start_time.
pub fn get_start_time(invocation_id: &str) -> Option<f64> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .map(|e| e.start_time)
        .filter(|&t| t > 0.0)
}

/// Lightweight getter: returns only the end_time (from runtimeDone).
pub fn get_end_time(invocation_id: &str) -> Option<f64> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .map(|e| e.end_time)
        .filter(|&t| t > 0.0)
}

/// Lightweight getter: returns only the handler span_id.
pub fn get_span_id(invocation_id: &str) -> Option<String> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .and_then(|e| e.span_id.clone())
}

/// Lightweight getter: returns only the root_span_id.
pub fn get_root_span_id(invocation_id: &str) -> Option<String> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .and_then(|e| e.root_span_id.clone())
}

/// Atomically returns the root_span_id, generating and storing a new random one if not yet set.
/// This avoids the race where the OTLP receiver processes trace data before the extension
/// events loop has set root_span_id via handle_invoke_event.
pub fn get_or_create_root_span_id(invocation_id: &str) -> String {
    let mut store = INVOCATION_STORE.lock();
    let entry = store.entry(invocation_id.to_string()).or_default();
    entry
        .root_span_id
        .get_or_insert_with(|| hex::encode(crate::util::parsers::generate_random_span_id()))
        .clone()
}

/// Lightweight getter: returns only the sampled flag.
pub fn get_sampled(invocation_id: &str) -> bool {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .map_or(false, |e| e.sampled)
}

/// Lightweight getter: whether any `/v1/traces` request arrived for the invocation.
pub fn spans_received(invocation_id: &str) -> bool {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .is_some_and(|e| e.spans_received)
}

/// Lightweight getter: returns only the return_value, avoiding a full entry clone.
pub fn get_return_value(invocation_id: &str) -> Option<String> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .and_then(|e| e.return_value.clone())
}

/// Lightweight getter: returns (trace_id, span_id, parent_span_id) without cloning traces/logs.
pub fn get_trace_span_ids(
    invocation_id: &str,
) -> Option<(Option<String>, Option<String>, Option<String>)> {
    INVOCATION_STORE.lock().get(invocation_id).map(|e| {
        (
            e.trace_id.clone(),
            e.span_id.clone(),
            e.parent_span_id.clone(),
        )
    })
}

/// Lightweight getter: returns (trace_id, span_id) for log correlation.
/// See `InvocationEntry::log_ids`.
pub fn get_trace_span_ids_for_logs(
    invocation_id: &str,
) -> Option<(Option<String>, Option<String>)> {
    INVOCATION_STORE.lock().get(invocation_id).map(|e| {
        let (trace_id, span_id, _) = e.log_ids();
        (trace_id, span_id)
    })
}

/// Records the `Parent` of the `Lambda-Runtime-Trace-Id` header the runtime
/// receives with the event. With Active tracing it is the Lambda function
/// segment, the handler span's parent in X-Ray mode, and the INVOKE event's
/// `Parent` is one level up, the Lambda service segment. AWS records
/// segments only for sampled requests.
pub fn record_runtime_trace_id(invocation_id: &str, header: &str) {
    if let Some((trace_id, segment_id, true)) =
        crate::otlp::span_link_extractor::parse_amzn_trace_id(header)
    {
        update(invocation_id, |entry| {
            entry.xray_segment_ids = Some((hex::encode(trace_id), hex::encode(segment_id)));
        });
    }
}

/// Records the trace ID of a non-handler span; the first one wins.
pub fn record_child_trace_id(invocation_id: &str, trace_id: &[u8]) {
    if trace_id.len() != 16 || trace_id.iter().all(|b| *b == 0) {
        return;
    }
    let mut store = INVOCATION_STORE.lock();
    let entry = store.entry(invocation_id.to_string()).or_default();
    if entry.child_trace_id.is_none() && !entry.handler_seen {
        entry.child_trace_id = Some(hex::encode(trace_id));
    }
}

/// Lightweight getter: returns the telemetry data fields needed for span annotation.
pub struct TelemetryData {
    pub init_duration: f64,
    pub billed_duration: f64,
    pub memory_usage: u64,
    pub start_time: f64,
    pub end_time: f64,
}

/// Data needed to build supplementary spans (root span).
#[derive(Debug)]
pub struct SupplementarySpanData {
    pub root_span_id: Option<String>,
    pub trace_id: Option<String>,
    pub parent_span_id: Option<String>,
    pub sampled: bool,
    pub x_amzn_trace_id: Option<String>,
    pub start_time: f64,
    pub billed_duration: f64,
    pub init_duration: f64,
    pub memory_usage: u64,
    pub end_time: f64,
    pub handler_attributes: Vec<KeyValue>,
    pub handler_status: Option<Status>,
}

pub fn get_supplementary_span_data(invocation_id: &str) -> Option<SupplementarySpanData> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .map(|e| SupplementarySpanData {
            root_span_id: e.root_span_id.clone(),
            trace_id: e.trace_id.clone(),
            parent_span_id: e.parent_span_id.clone(),
            sampled: e.sampled,
            x_amzn_trace_id: e.x_amzn_trace_id.clone(),
            start_time: e.start_time,
            billed_duration: e.billed_duration,
            init_duration: e.init_duration,
            memory_usage: e.memory_usage,
            end_time: e.end_time,
            handler_attributes: e.handler_attributes.clone(),
            handler_status: e.handler_status.clone(),
        })
}

pub fn get_telemetry_data(invocation_id: &str) -> Option<TelemetryData> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .map(|e| TelemetryData {
            init_duration: e.init_duration,
            billed_duration: e.billed_duration,
            memory_usage: e.memory_usage,
            start_time: e.start_time,
            end_time: e.end_time,
        })
}

/// Data needed to build supplementary metrics (histograms).
pub struct MetricsData {
    pub duration: f64,
    pub init_duration: f64,
    pub billed_duration: f64,
    pub memory_usage: u64,
    pub start_time: f64,
    pub end_time: f64,
}

pub fn get_metrics_data(invocation_id: &str) -> Option<MetricsData> {
    INVOCATION_STORE
        .lock()
        .get(invocation_id)
        .map(|e| MetricsData {
            duration: e.duration,
            init_duration: e.init_duration,
            billed_duration: e.billed_duration,
            memory_usage: e.memory_usage,
            start_time: e.start_time,
            end_time: e.end_time,
        })
}

/// DASH0_NEXT: how many deleted finished invocations `RECENTLY_FINISHED` keeps.
const RECENTLY_FINISHED_LIMIT: usize = 16;

/// DASH0_NEXT: IDs of finished invocations whose entry was deleted, newest
/// last, so a runtimeDone that Lambda repeats after cleanup is recognized.
/// Only finished entries go here, and only DASH0_NEXT finishes entries.
/// Lock it only while holding `INVOCATION_STORE`.
static RECENTLY_FINISHED: Lazy<Mutex<VecDeque<String>>> =
    Lazy::new(|| Mutex::new(VecDeque::with_capacity(RECENTLY_FINISHED_LIMIT)));

fn remember_finished(invocation_id: &str) {
    let mut recent = RECENTLY_FINISHED.lock();
    if recent.iter().any(|id| id == invocation_id) {
        return;
    }
    if recent.len() == RECENTLY_FINISHED_LIMIT {
        recent.pop_front();
    }
    recent.push_back(invocation_id.to_string());
}

fn was_finished_and_deleted(invocation_id: &str) -> bool {
    RECENTLY_FINISHED
        .lock()
        .iter()
        .any(|id| id == invocation_id)
}

/// Wakes waiters in `wait_until_finished` whenever an invocation finishes.
static FINISHED: Lazy<tokio::sync::Notify> = Lazy::new(tokio::sync::Notify::new);

/// DASH0_NEXT: records that the invocation is over. `exported` means the
/// caller already exported it (an error invocation), so the event loop builds
/// nothing for it. Works before or after INVOKE was handled; a repeated call
/// changes nothing.
pub fn mark_finished(invocation_id: &str, exported: bool) {
    {
        let mut store = INVOCATION_STORE.lock();
        let deleted = was_finished_and_deleted(invocation_id);
        let entry = store.entry(invocation_id.to_string()).or_default();
        if deleted {
            // A repeat after cleanup recreated the entry: build nothing, and
            // let delete_done_invocations remove it once its logs are sent.
            entry.finished = true;
            entry.finalized = true;
            entry.state = InvocationState::Done;
        } else if !entry.finished {
            entry.finished = true;
            entry.finalized = exported;
        }
    }
    FINISHED.notify_waiters();
}

/// DASH0_NEXT: like `mark_finished(id, false)`, but only for an invocation
/// still in the store. The proxy's end may come after Telemetry already
/// finished, exported and deleted it; recreating it would export it twice.
pub fn mark_existing_finished(invocation_id: &str) {
    if let Some(entry) = INVOCATION_STORE.lock().get_mut(invocation_id) {
        if !entry.finished {
            entry.finished = true;
            entry.finalized = false;
        }
    }
    FINISHED.notify_waiters();
}

/// DASH0_NEXT: whether the invocation is already marked finished, including
/// one whose entry was deleted recently.
pub fn is_finished(invocation_id: &str) -> bool {
    let store = INVOCATION_STORE.lock();
    store.get(invocation_id).is_some_and(|e| e.finished) || was_finished_and_deleted(invocation_id)
}

/// DASH0_NEXT: claims the export of an error invocation. Returns true once
/// per invocation; false if it is finished or another caller claimed it.
/// The claim alone does not finish the invocation: the caller exports, then
/// calls `mark_finished`, so the event loop cannot freeze the environment
/// before the export is out.
pub fn claim_error_export(invocation_id: &str) -> bool {
    let mut store = INVOCATION_STORE.lock();
    if was_finished_and_deleted(invocation_id) {
        return false;
    }
    let entry = store.entry(invocation_id.to_string()).or_default();
    if entry.finished || entry.finalized {
        return false;
    }
    entry.finalized = true;
    true
}

/// DASH0_NEXT: waits until `invocation_id` is finished, or `limit` passes.
/// Returns whether it finished.
pub async fn wait_until_finished(invocation_id: &str, limit: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        // Register before checking, so a mark_finished in between is not missed.
        let notified = FINISHED.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if is_finished(invocation_id) {
            return true;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return false;
        }
    }
}

/// DASH0_NEXT: the finished invocations whose spans are not built yet.
/// Marks them finalized, so each is returned once.
pub fn take_finalizable() -> Vec<String> {
    let mut store = INVOCATION_STORE.lock();
    store
        .iter_mut()
        .filter(|(_, e)| e.finished && !e.finalized)
        .map(|(id, e)| {
            e.finalized = true;
            id.clone()
        })
        .collect()
}

pub fn remove(invocation_id: &str) -> Option<InvocationEntry> {
    INVOCATION_STORE.lock().remove(invocation_id)
}

/// Store telemetry logs, grouping each log into its invocation entry.
/// Logs without an invocation_id are stored under a shared "__unknown__" key.
pub fn store_telemetry_logs(logs: Vec<TelemetryLog>) {
    let mut store = INVOCATION_STORE.lock();
    for log in logs {
        let key = log
            .invocation_id
            .clone()
            .unwrap_or_else(|| "__unknown__".to_string());
        store.entry(key).or_default().push_log(log);
    }
}

/// Take all telemetry logs from every invocation entry, draining each entry's logs.
/// If `exclude_invocation_id` is provided, logs belonging to that invocation are left in place.
pub fn take_all_telemetry_logs(exclude_invocation_id: Option<&str>) -> Vec<TelemetryLog> {
    let mut store = INVOCATION_STORE.lock();
    let mut all_logs = Vec::new();
    for (key, entry) in store.iter_mut() {
        if exclude_invocation_id.is_some_and(|id| key == id) {
            continue;
        }
        all_logs.append(&mut entry.logs);
        entry.logs_bytes = 0;
    }
    all_logs
}

/// Takes the telemetry logs an early flush may send while invocations run:
/// logs whose trace and span IDs are final, and logs of finished
/// invocations. A running invocation's logs stay buffered until its IDs are
/// known, unless they reach `max_held_bytes`; then they are sent with the
/// IDs known so far, to keep the buffer bounded.
pub fn take_telemetry_logs_while_running(max_held_bytes: usize) -> Vec<TelemetryLog> {
    let mut store = INVOCATION_STORE.lock();
    let mut all_logs = Vec::new();
    for (key, entry) in store.iter_mut() {
        if entry.logs.is_empty() {
            continue;
        }
        let ready =
            key == "__unknown__" || entry.state == InvocationState::Done || entry.log_ids().2;
        if !ready {
            if entry.logs_bytes < max_held_bytes {
                continue;
            }
            tracing::warn!(
                "[{}] Sending {} bytes of logs of invocation {} before its trace context is known; they may link to the wrong trace or span",
                crate::log_prefix(),
                entry.logs_bytes,
                key
            );
        }
        all_logs.append(&mut entry.logs);
        entry.logs_bytes = 0;
    }
    all_logs
}

/// Snapshot all telemetry logs from every invocation entry (non-destructive).
#[allow(dead_code)]
pub fn snapshot_all_telemetry_logs() -> Vec<TelemetryLog> {
    let store = INVOCATION_STORE.lock();
    store
        .values()
        .flat_map(|entry| entry.logs.iter().cloned())
        .collect()
}

/// Take all traces for a specific invocation ID, draining that entry's traces.
pub fn take_traces_by_id(invocation_id: &str) -> Vec<StoredTrace> {
    let mut store = INVOCATION_STORE.lock();
    if let Some(entry) = store.get_mut(invocation_id) {
        std::mem::take(&mut entry.traces)
    } else {
        Vec::new()
    }
}

/// Mutate all stored traces for a specific invocation ID in place.
pub fn update_traces(invocation_id: &str, f: impl FnOnce(&mut Vec<StoredTrace>)) {
    let mut store = INVOCATION_STORE.lock();
    if let Some(entry) = store.get_mut(invocation_id) {
        f(&mut entry.traces);
    }
}

/// Store a trace under a known invocation ID directly.
pub fn store_trace_by_id(invocation_id: &str, trace: StoredTrace) {
    INVOCATION_STORE
        .lock()
        .entry(invocation_id.to_string())
        .or_default()
        .traces
        .push(trace);
}

/// Take all traces from every invocation entry, draining each entry's traces.
pub fn take_all_traces() -> Vec<StoredTrace> {
    let mut store = INVOCATION_STORE.lock();
    let mut all_traces = Vec::new();
    for entry in store.values_mut() {
        all_traces.append(&mut entry.traces);
    }
    all_traces
}

/// Take the traces that may be sent while the invocation is still running:
/// everything except requests that carry the Lambda handler span.
pub fn take_flushable_traces() -> Vec<StoredTrace> {
    let mut store = INVOCATION_STORE.lock();
    let mut taken = Vec::new();
    for entry in store.values_mut() {
        let (pinned, flushable) = std::mem::take(&mut entry.traces)
            .into_iter()
            .partition(|t| t.contains_handler_span);
        entry.traces = pinned;
        taken.extend::<Vec<StoredTrace>>(flushable);
    }
    taken
}

/// Bytes of buffered traces and telemetry logs across all invocations.
pub fn buffered_bytes() -> usize {
    INVOCATION_STORE
        .lock()
        .values()
        .map(|e| e.traces.iter().map(|t| t.body.len()).sum::<usize>() + e.logs_bytes)
        .sum()
}

/// Snapshot all traces from every invocation entry (non-destructive).
#[allow(dead_code)]
pub fn snapshot_all_traces() -> Vec<StoredTrace> {
    let store = INVOCATION_STORE.lock();
    store
        .values()
        .flat_map(|entry| entry.traces.iter().cloned())
        .collect()
}

const MAX_INVOCATION_ENTRIES: usize = 10;

/// Remove all invocation entries whose state is Done and whose traces and logs are empty.
/// Then, if the store still exceeds MAX_INVOCATION_ENTRIES, evict the oldest entries
/// by start_time to keep the store bounded.
pub fn delete_done_invocations() {
    let mut store = INVOCATION_STORE.lock();
    store.retain(|id, entry| {
        let should_delete = entry.state == InvocationState::Done
            && entry.traces.is_empty()
            && entry.logs.is_empty()
            && !(entry.finished && !entry.finalized);
        if should_delete {
            tracing::trace!(
                "[{}] Deleting done invocation entry: {}",
                crate::log_prefix(),
                id
            );
            if entry.finished {
                remember_finished(id);
            }
        }
        !should_delete
    });

    if store.len() > MAX_INVOCATION_ENTRIES {
        let excess = store.len() - MAX_INVOCATION_ENTRIES;
        let mut entries: Vec<(String, f64)> = store
            .iter()
            .map(|(id, entry)| (id.clone(), entry.start_time))
            .collect();
        entries.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        for (id, _) in entries.into_iter().take(excess) {
            tracing::warn!(
                "[{}] Evicting old invocation entry to stay within limit: {}",
                crate::log_prefix(),
                id
            );
            if store.remove(&id).is_some_and(|entry| entry.finished) {
                remember_finished(&id);
            }
        }
    }
}

pub fn force_init() {
    Lazy::force(&INVOCATION_STORE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    fn reset_store() {
        INVOCATION_STORE.lock().clear();
        RECENTLY_FINISHED.lock().clear();
    }

    /// Finishes an invocation, builds its spans and deletes its entry, as
    /// the event loop does after its REPORT.
    fn finish_and_delete(invocation_id: &str) {
        mark_finished(invocation_id, false);
        take_finalizable();
        update(invocation_id, |e| e.state = InvocationState::Done);
        delete_done_invocations();
    }

    fn make_log(invocation_id: Option<&str>) -> TelemetryLog {
        TelemetryLog {
            time: "2024-01-01T00:00:00Z".to_string(),
            r#type: "function".to_string(),
            record: serde_json::json!({"msg": "hello"}),
            invocation_id: invocation_id.map(String::from),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }
    }

    fn make_trace(invocation_ids: Vec<&str>) -> StoredTrace {
        StoredTrace {
            method: hyper::Method::POST,
            path_and_query: "/v1/traces".to_string(),
            headers: hyper::HeaderMap::new(),
            body: vec![],
            invocation_ids: invocation_ids.into_iter().map(String::from).collect(),
            contains_handler_span: false,
        }
    }

    #[test]
    #[serial]
    fn get_or_create_returns_default_for_new_id() {
        reset_store();
        let entry = get_or_create("inv-1");
        assert_eq!(entry.state, InvocationState::Pending);
        assert_eq!(entry.span_id, None);
        assert_eq!(entry.duration, 0.0);
    }

    #[test]
    #[serial]
    fn update_modifies_entry_in_place() {
        reset_store();
        update("inv-1", |e| {
            e.state = InvocationState::Done;
            e.duration = 42.0;
        });
        let entry = get("inv-1").unwrap();
        assert_eq!(entry.state, InvocationState::Done);
        assert_eq!(entry.duration, 42.0);
    }

    #[test]
    #[serial]
    fn get_returns_none_for_missing_id() {
        reset_store();
        assert!(get("nonexistent").is_none());
    }

    #[test]
    #[serial]
    fn remove_returns_entry_and_deletes_it() {
        reset_store();
        get_or_create("inv-1");
        let removed = remove("inv-1");
        assert!(removed.is_some());
        assert!(get("inv-1").is_none());
    }

    #[test]
    #[serial]
    fn store_telemetry_logs_groups_by_invocation_id() {
        reset_store();
        let logs = vec![
            make_log(Some("inv-1")),
            make_log(Some("inv-2")),
            make_log(None),
        ];
        store_telemetry_logs(logs);

        assert_eq!(get("inv-1").unwrap().logs.len(), 1);
        assert_eq!(get("inv-2").unwrap().logs.len(), 1);
        assert_eq!(get("__unknown__").unwrap().logs.len(), 1);
    }

    #[test]
    #[serial]
    fn take_all_telemetry_logs_drains_and_respects_exclude() {
        reset_store();
        store_telemetry_logs(vec![make_log(Some("inv-1")), make_log(Some("inv-2"))]);

        let taken = take_all_telemetry_logs(Some("inv-1"));
        assert_eq!(taken.len(), 1);
        // inv-1 logs should still be there
        assert_eq!(get("inv-1").unwrap().logs.len(), 1);
        // inv-2 logs should be drained
        assert!(get("inv-2").unwrap().logs.is_empty());
    }

    #[test]
    #[serial]
    fn store_and_take_traces_by_id() {
        reset_store();
        store_trace_by_id("inv-1", make_trace(vec!["inv-1"]));
        store_trace_by_id("inv-1", make_trace(vec!["inv-1"]));

        let traces = take_traces_by_id("inv-1");
        assert_eq!(traces.len(), 2);
        // After take, traces should be drained
        assert!(take_traces_by_id("inv-1").is_empty());
    }

    #[test]
    #[serial]
    fn take_all_traces_drains_all_entries() {
        reset_store();
        store_trace_by_id("inv-1", make_trace(vec!["inv-1"]));
        store_trace_by_id("inv-2", make_trace(vec!["inv-2"]));

        let all = take_all_traces();
        assert_eq!(all.len(), 2);
        assert!(take_all_traces().is_empty());
    }

    #[test]
    #[serial]
    fn delete_done_invocations_removes_only_done_empty_entries() {
        reset_store();
        // Done + empty → should be deleted
        update("inv-done", |e| e.state = InvocationState::Done);
        // Pending → should remain
        get_or_create("inv-pending");
        // Done but has traces → should remain
        update("inv-done-with-traces", |e| e.state = InvocationState::Done);
        store_trace_by_id(
            "inv-done-with-traces",
            make_trace(vec!["inv-done-with-traces"]),
        );

        delete_done_invocations();

        assert!(get("inv-done").is_none());
        assert!(get("inv-pending").is_some());
        assert!(get("inv-done-with-traces").is_some());
    }

    #[test]
    #[serial]
    fn runtime_done_repeated_after_cleanup_builds_and_exports_nothing() {
        // Arrange
        reset_store();
        finish_and_delete("inv-1");
        assert!(get("inv-1").is_none());

        // Act: the repeated runtimeDone stores its log, then finishes again.
        store_telemetry_logs(vec![make_log(Some("inv-1"))]);
        let claimed = claim_error_export("inv-1");
        mark_finished("inv-1", false);

        // Assert
        assert!(!claimed, "the error must not be exported again");
        assert!(is_finished("inv-1"));
        assert!(take_finalizable().is_empty(), "no spans are built again");
        take_all_telemetry_logs(None);
        delete_done_invocations();
        assert!(get("inv-1").is_none(), "the recreated entry is deleted");
    }

    #[test]
    #[serial]
    fn recently_finished_record_keeps_only_the_newest_invocations() {
        // Arrange
        reset_store();

        // Act
        for i in 0..=RECENTLY_FINISHED_LIMIT {
            finish_and_delete(&format!("inv-{i}"));
        }

        // Assert
        assert!(!is_finished("inv-0"), "the oldest one is forgotten");
        assert!(is_finished(&format!("inv-{RECENTLY_FINISHED_LIMIT}")));
        assert_eq!(RECENTLY_FINISHED.lock().len(), RECENTLY_FINISHED_LIMIT);
    }

    #[test]
    #[serial]
    fn delete_done_invocations_evicts_oldest_when_over_limit() {
        reset_store();
        // Create MAX + 2 entries, all Pending, with ascending start_times
        for i in 0..(MAX_INVOCATION_ENTRIES + 2) {
            update(&format!("inv-{}", i), |e| {
                e.start_time = (i + 1) as f64; // 1.0, 2.0, ...
            });
        }
        assert_eq!(INVOCATION_STORE.lock().len(), MAX_INVOCATION_ENTRIES + 2);

        delete_done_invocations();

        let store = INVOCATION_STORE.lock();
        assert_eq!(store.len(), MAX_INVOCATION_ENTRIES);
        // The two oldest (start_time 1.0 and 2.0) should be evicted
        assert!(
            !store.contains_key("inv-0"),
            "inv-0 (oldest) should be evicted"
        );
        assert!(
            !store.contains_key("inv-1"),
            "inv-1 (second oldest) should be evicted"
        );
        // The newest should remain
        assert!(
            store.contains_key(&format!("inv-{}", MAX_INVOCATION_ENTRIES + 1)),
            "newest entry should remain"
        );
    }

    #[test]
    #[serial]
    fn delete_done_invocations_evicts_zero_start_time_first() {
        reset_store();
        // Create MAX + 1 entries; one has start_time 0 (never got a platform.start)
        update("inv-no-start", |_| {}); // start_time defaults to 0.0
        for i in 1..=MAX_INVOCATION_ENTRIES {
            update(&format!("inv-{}", i), |e| {
                e.start_time = i as f64;
            });
        }

        delete_done_invocations();

        let store = INVOCATION_STORE.lock();
        assert_eq!(store.len(), MAX_INVOCATION_ENTRIES);
        assert!(
            !store.contains_key("inv-no-start"),
            "entry with start_time=0 should be evicted first"
        );
    }

    // ── get_trace_span_ids_for_logs ──────────────────────────────────

    #[test]
    #[serial]
    fn get_trace_span_ids_for_logs_returns_root_span_id_in_standard_mode() {
        reset_store();
        std::env::remove_var("DASH0_XRAY_TRACES_ENABLED");

        let inv = "inv-logs-standard";
        update(inv, |e| {
            e.trace_id = Some("aa".repeat(16));
            e.root_span_id = Some("bb".repeat(8));
            e.span_id = Some("cc".repeat(8));
        });

        let result = get_trace_span_ids_for_logs(inv).expect("entry should exist");
        assert_eq!(result.0, Some("aa".repeat(16)));
        // standard mode → root_span_id wins
        assert_eq!(result.1, Some("bb".repeat(8)));
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_for_logs_falls_back_to_span_id_when_root_absent() {
        reset_store();
        std::env::remove_var("DASH0_XRAY_TRACES_ENABLED");

        let inv = "inv-logs-no-root";
        update(inv, |e| {
            e.trace_id = Some("aa".repeat(16));
            e.root_span_id = None;
            e.span_id = Some("dd".repeat(8));
        });

        let result = get_trace_span_ids_for_logs(inv).expect("entry should exist");
        assert_eq!(result.0, Some("aa".repeat(16)));
        // no root_span_id → fall back to span_id
        assert_eq!(result.1, Some("dd".repeat(8)));
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_for_logs_uses_handler_span_id_in_xray_mode() {
        reset_store();
        std::env::set_var("DASH0_XRAY_TRACES_ENABLED", "true");

        let inv = "inv-logs-xray";
        update(inv, |e| {
            e.trace_id = Some("ee".repeat(16));
            // root_span_id is set (happens during handle_invoke_event) but no
            // supplementary root span is ever exported in X-Ray mode.
            e.root_span_id = Some("ff".repeat(8));
            e.span_id = Some("1234567890abcdef".to_string());
        });

        let result = get_trace_span_ids_for_logs(inv).expect("entry should exist");
        assert_eq!(result.0, Some("ee".repeat(16)));
        // X-Ray mode → must use span_id (the handler span), NOT root_span_id
        assert_eq!(result.1, Some("1234567890abcdef".to_string()));

        std::env::remove_var("DASH0_XRAY_TRACES_ENABLED");
    }
}
