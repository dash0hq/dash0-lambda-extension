use std::io::Write;
use std::time::Duration;

use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use http_body_util::Full;
use hyper::{header, Request, Uri};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;
use tokio::sync::Mutex;

use crate::config::{get_dash0_dataset, request_retries, request_timeout_ms};
use crate::extension::log_tee::PendingLogs;
use crate::otlp::log_mutations::map_logs_to_otlp;
use crate::otlp::payload_masking::PayloadRules;
use crate::otlp::resources::get_resources_attributes;
use crate::route::{ReqBody, HTTPS_CLIENT};
use crate::state::invocation_data::{
    take_logs, take_metrics, StoredLog, StoredMetric, StoredTrace, TelemetryLog,
};
use crate::state::invocation_entry::telemetry_log_size;
use crate::util::parsers::parse_otlp_endpoint;

/// Target size for the uncompressed body of one export request. Dash0 ingress
/// rejects bodies above ~20 MiB (decompressed) with `400 request body too
/// large`. Decoding also needs temporary memory. Each stream builds and sends
/// one chunk at a time; an individual oversized item is not split.
const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;

/// Always acquire FLUSH before EARLY. The background worker releases FLUSH
/// once it owns its batch, but holds EARLY through the last HTTP retry.
/// The size is meaningful only while EARLY is held by that worker.
static FLUSH: Mutex<usize> = Mutex::const_new(0);
static EARLY: Mutex<()> = Mutex::const_new(());
/// Only one chunk at a time needs scratch space for decoding and compression.
static ENCODE: Mutex<()> = Mutex::const_new(());

pub async fn flush(exclude_invocation_id: Option<&str>) {
    let early_bytes = FLUSH.lock().await;
    // Preserve serialization for legacy and invocation-start flushes. Under
    // pressure wait rather than encoding two batches beyond the buffer budget.
    if !crate::config::is_next() || exclude_invocation_id.is_some() {
        drop(EARLY.lock().await);
    }
    let pending = if exclude_invocation_id.is_none() {
        PendingLogs::capture()
    } else {
        None
    };
    let traces = crate::state::invocation_entry::take_all_traces();
    let logs = crate::state::invocation_entry::take_all_telemetry_logs(exclude_invocation_id);
    let batch = Batch::take(traces, logs);
    if EARLY.try_lock().is_err() && *early_bytes + batch.bytes() > crate::config::max_buffer_bytes()
    {
        drop(EARLY.lock().await);
    }
    batch.send_final(pending).await;
}

/// Build crash/timeout spans and export under the same lock as ordinary and
/// background flushes, so invocation completion cannot outrun these exports.
pub async fn flush_runtime_errors(error_invocation_ids: &[(String, String)]) {
    let _guard = FLUSH.lock().await;
    drop(EARLY.lock().await);
    let mut traces = crate::state::invocation_entry::take_all_traces();
    for (invocation_id, error_type) in error_invocation_ids {
        match crate::otlp::span_mutations::build_synthetic_trace(
            invocation_id,
            Some(error_type),
            None,
            &traces,
            None,
        ) {
            Some(trace) => {
                traces.push(trace);
                if let Some(supp) =
                    crate::otlp::span_creation::create_supplementary_spans(invocation_id, false)
                {
                    traces.push(supp);
                }
            }
            None => tracing::error!(
                "[{}] Failed to build runtimeDone trace for invocation {}",
                crate::log_prefix(),
                invocation_id
            ),
        }
    }
    let pending = PendingLogs::capture();
    let logs = crate::state::invocation_entry::take_all_telemetry_logs(None);
    Batch::take(traces, logs).send_final(pending).await;
}

/// Early flush while the invocation is still running: everything buffered,
/// except the request with the handler span, which is still changed when the
/// return value is captured.
pub async fn flush_while_running() {
    let mut early_bytes = FLUSH.lock().await;
    let _early = EARLY.lock().await;
    // A final flush may have won the lock after the worker woke up.
    if !crate::otlp::flusher::invocation_running() {
        return;
    }
    let traces = crate::state::invocation_entry::take_flushable_traces();
    let mut ids: Vec<&String> = traces
        .iter()
        .filter_map(|t| t.invocation_ids.first())
        .collect();
    ids.sort();
    ids.dedup();
    for id in ids {
        crate::otlp::span_mutations::remember_flushed_span_ids(id, &traces);
    }
    let logs = crate::state::invocation_entry::take_telemetry_logs_while_running(
        crate::config::flush_threshold_bytes(),
    );
    let batch = Batch::take(traces, logs);
    *early_bytes = batch.bytes();
    drop(early_bytes);
    batch.send().await;
}

struct Batch {
    traces: Vec<StoredTrace>,
    logs: Vec<TelemetryLog>,
    sdk_logs: Vec<StoredLog>,
    metrics: Vec<StoredMetric>,
}

impl Batch {
    fn take(traces: Vec<StoredTrace>, logs: Vec<TelemetryLog>) -> Self {
        Self {
            traces,
            logs,
            sdk_logs: take_logs(),
            metrics: take_metrics(),
        }
    }

    fn bytes(&self) -> usize {
        self.traces.iter().map(|t| t.body.len()).sum::<usize>()
            + self.logs.iter().map(telemetry_log_size).sum::<usize>()
            + self.sdk_logs.iter().map(|l| l.body.len()).sum::<usize>()
            + self.metrics.iter().map(|m| m.body.len()).sum::<usize>()
    }

    async fn send_final(self, pending: Option<PendingLogs>) {
        self.send().await;
        // Lambda can freeze us as soon as this returns, even for an empty batch.
        // Release both batches' memory before encoding any trailing lines.
        drop(EARLY.lock().await);
        if let Some(pending) = pending {
            // Parsing continued during HTTP requests. Drain once, before the
            // invocation's trace context is deleted and Lambda can freeze us.
            pending.finish().await;
            let logs = crate::state::invocation_entry::take_all_telemetry_logs(None);
            send_telemetry_logs_chunked(logs).await;
        }
    }

    async fn send(self) {
        tokio::join!(
            send_traces(self.traces),
            send_otlp_logs(self.sdk_logs),
            send_telemetry_logs_chunked(self.logs),
            send_metrics(self.metrics),
        );
    }
}

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;

use opentelemetry_proto::tonic::logs::v1::{ResourceLogs, ScopeLogs};

/// Splits `items` into consecutive chunks of at most MAX_REQUEST_BYTES. An
/// item larger than the limit gets a chunk of its own.
fn chunk_by_size<T>(items: Vec<T>, size: impl Fn(&T) -> usize) -> Vec<Vec<T>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0;
    for item in items {
        let item_bytes = size(&item);
        if !current.is_empty() && current_bytes + item_bytes > MAX_REQUEST_BYTES {
            chunks.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes += item_bytes;
        current.push(item);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

async fn send_telemetry_logs_chunked(logs: Vec<TelemetryLog>) {
    for chunk in chunk_by_size(logs, telemetry_log_size) {
        send_request("/v1/logs", chunk.len(), "logs", || {
            build_telemetry_request(chunk)
        })
        .await;
    }
}

fn build_telemetry_request(logs: Vec<TelemetryLog>) -> Option<Vec<u8>> {
    let mut logs = logs;
    if let Some(rules) = crate::otlp::payload_masking::rules() {
        mask_http_payload_logs(&mut logs, rules);
    }
    let log_records = map_logs_to_otlp(&logs);
    drop(logs);

    if log_records.is_empty() {
        return None;
    }

    let resource_logs = ResourceLogs {
        resource: Some(opentelemetry_proto::tonic::resource::v1::Resource {
            attributes: get_resources_attributes(),
            dropped_attributes_count: 0,
            ..Default::default()
        }),
        scope_logs: vec![ScopeLogs {
            scope: Some(
                opentelemetry_proto::tonic::common::v1::InstrumentationScope {
                    name: "dash0.lambda-extension".to_string(),
                    version: "1.0".to_string(),
                    ..Default::default()
                },
            ),
            log_records,
            ..Default::default()
        }],
        ..Default::default()
    };

    let export_request = ExportLogsServiceRequest {
        resource_logs: vec![resource_logs],
    };

    Some(export_request.encode_to_vec())
}

async fn send_otlp_logs(logs: Vec<StoredLog>) {
    for chunk in chunk_by_size(logs, |l| l.body.len()) {
        send_request("/v1/logs", chunk.len(), "otlp logs", || {
            build_logs_request(chunk, crate::otlp::payload_masking::rules())
        })
        .await;
    }
}

async fn send_metrics(metrics: Vec<StoredMetric>) {
    for chunk in chunk_by_size(metrics, |m| m.body.len()) {
        send_request("/v1/metrics", chunk.len(), "otlp metrics", || {
            build_metrics_request(chunk)
        })
        .await;
    }
}

fn build_metrics_request(metrics: Vec<StoredMetric>) -> Option<Vec<u8>> {
    let mut combined_resource_metrics = combine_items(
        &metrics,
        |m| &m.body,
        |b| ExportMetricsServiceRequest::decode(b).map(|d| d.resource_metrics),
        "metric",
    );

    if combined_resource_metrics.is_empty() {
        return None;
    }

    let attributes = get_resources_attributes();
    for rm in combined_resource_metrics.iter_mut() {
        merge_resource_attributes(&mut rm.resource, &attributes);
    }

    let combined_export = ExportMetricsServiceRequest {
        resource_metrics: combined_resource_metrics,
    };

    Some(combined_export.encode_to_vec())
}

fn build_logs_request(logs: Vec<StoredLog>, rules: Option<&PayloadRules>) -> Option<Vec<u8>> {
    let mut combined_resource_logs = combine_items(
        &logs,
        |l| &l.body,
        |b| ExportLogsServiceRequest::decode(b).map(|d| d.resource_logs),
        "log",
    );

    if combined_resource_logs.is_empty() {
        return None;
    }

    let attributes = get_resources_attributes();
    for rl in combined_resource_logs.iter_mut() {
        merge_resource_attributes(&mut rl.resource, &attributes);
    }
    if let Some(rules) = rules {
        crate::otlp::payload_masking::mask_resource_logs(&mut combined_resource_logs, rules);
    }

    let combined_export = ExportLogsServiceRequest {
        resource_logs: combined_resource_logs,
    };

    Some(combined_export.encode_to_vec())
}

async fn send_traces(traces: Vec<StoredTrace>) {
    for chunk in chunk_by_size(traces, |t| t.body.len()) {
        send_request("/v1/traces", chunk.len(), "buffered traces", || {
            _build_traces_request(chunk, crate::otlp::payload_masking::rules())
        })
        .await;
    }
}

fn _build_traces_request(
    traces: Vec<StoredTrace>,
    rules: Option<&PayloadRules>,
) -> Option<Vec<u8>> {
    let mut combined_resource_spans = combine_items(
        &traces,
        |t| &t.body,
        |b| ExportTraceServiceRequest::decode(b).map(|d| d.resource_spans),
        "trace",
    );

    if combined_resource_spans.is_empty() {
        return None;
    }

    let mut attributes = get_resources_attributes();
    merge_missing_attributes(&mut attributes, &crate::state::global::get_env_var_attrs());
    for rs in combined_resource_spans.iter_mut() {
        merge_resource_attributes(&mut rs.resource, &attributes);
    }
    crate::otlp::masking::mask_span_attributes(&mut combined_resource_spans);
    if let Some(rules) = rules {
        crate::otlp::payload_masking::mask_resource_spans(&mut combined_resource_spans, rules);
    }

    let combined_export = ExportTraceServiceRequest {
        resource_spans: combined_resource_spans,
    };

    Some(combined_export.encode_to_vec())
}

fn _build_otlp_request(
    path: &str,
    method: hyper::Method,
    body: Bytes,
    gzip_encoded: bool,
    token: Option<&str>,
) -> Result<Request<ReqBody>, String> {
    let (scheme, authority) =
        parse_otlp_endpoint().ok_or_else(|| "Failed to parse OTLP endpoint".to_string())?;

    let target_uri = Uri::builder()
        .scheme(scheme.as_str())
        .authority(authority.as_str())
        .path_and_query(path)
        .build()
        .map_err(|err| format!("Failed building URI: {}", err))?;

    let mut builder = Request::builder().method(method).uri(target_uri);

    if let Some(headers) = builder.headers_mut() {
        if let Ok(host_val) = header::HeaderValue::from_str(&authority) {
            headers.insert(header::HOST, host_val);
        }

        if let Ok(len_val) = header::HeaderValue::from_str(&body.len().to_string()) {
            headers.insert(header::CONTENT_LENGTH, len_val);
        }

        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/x-protobuf"),
        );

        if gzip_encoded {
            headers.insert(
                header::CONTENT_ENCODING,
                header::HeaderValue::from_static("gzip"),
            );
        }

        if let Some(token) = token {
            if !token.is_empty() {
                if let Ok(auth_val) =
                    header::HeaderValue::from_str(format!("Bearer {}", token).as_str())
                {
                    headers.insert(header::AUTHORIZATION, auth_val);
                }
            }
        }

        if let Some(dataset) = get_dash0_dataset() {
            if let Ok(dataset_val) = header::HeaderValue::from_str(&dataset) {
                headers.insert(
                    header::HeaderName::from_static("dash0-dataset"),
                    dataset_val,
                );
            }
        }
    } else {
        return Err("Failed to access headers for request; skipping".to_string());
    }

    builder
        .body(Full::new(body))
        .map_err(|err| format!("Failed to build request: {}", err))
}

async fn send_request(
    path: &str,
    item_count: usize,
    item_type: &str,
    build: impl FnOnce() -> Option<Vec<u8>>,
) {
    // Test seam for tests/masking_e2e.rs: debug builds only, never in a released layer.
    #[cfg(debug_assertions)]
    if let Ok(dir) = std::env::var("DASH0_TEST_EXPORT_DIR") {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if let Some(body) = build() {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("{seq:06}-{}.pb", path.trim_start_matches("/v1/"));
            let _ = std::fs::write(std::path::Path::new(&dir).join(name), &body);
        }
        return;
    }

    // Normally resolved at startup; this resolves it only if that failed
    // (a failed Secrets Manager call is retried here) and otherwise returns
    // the cached value.
    let Some(token) = crate::config::get_dash0_token().await else {
        return;
    };
    let encoding = ENCODE.lock().await;
    let Some(body) = build() else {
        return;
    };

    // Compress once, before the retry loop: re-gzipping the identical payload on
    // every attempt would waste CPU during the post-invocation flush window.
    let gzip_encoded = crate::config::is_compression_enabled();
    let body = if gzip_encoded {
        let compressed = gzip(&body);
        // Do not retain the uncompressed chunk while requests/retries await I/O.
        drop(body);
        match compressed {
            Ok(compressed) => compressed,
            Err(err) => {
                tracing::error!(
                    "[{}] Failed to gzip {} body: {}",
                    crate::log_prefix(),
                    item_type,
                    err
                );
                return;
            }
        }
    } else {
        body
    };
    // Attempts share immutable bytes rather than cloning the payload per retry.
    let body = Bytes::from(body);
    drop(encoding);

    let max_attempts = request_retries() + 1;

    for attempt in 1..=max_attempts {
        let req = match _build_otlp_request(
            path,
            hyper::Method::POST,
            body.clone(),
            gzip_encoded,
            Some(&token),
        ) {
            Ok(req) => req,
            Err(err) => {
                tracing::error!(
                    "[{}] Failed to build {} request: {}",
                    crate::log_prefix(),
                    item_type,
                    err
                );
                return;
            }
        };

        let client = &*HTTPS_CLIENT;
        let start = std::time::Instant::now();
        match tokio::time::timeout(
            Duration::from_millis(request_timeout_ms()),
            client.request(req),
        )
        .await
        {
            Ok(Ok(resp)) => {
                if resp.status().is_success() {
                    tracing::info!(
                        count = item_count,
                        duration = start.elapsed().as_millis(),
                        "[{}] Sent {} (count={}) in {} ms, status={}",
                        crate::log_prefix(),
                        item_type,
                        item_count,
                        start.elapsed().as_millis(),
                        resp.status()
                    );
                    return;
                } else {
                    tracing::error!(
                        "[{}] Error sending {} Non-2xx sending {} in {} ms: status={} (attempt {}/{})",
                        crate::log_prefix(),
                        item_type,
                        item_type,
                        start.elapsed().as_millis(),
                        resp.status(),
                        attempt,
                        max_attempts
                    );
                }
            }
            Ok(Err(err)) => {
                tracing::error!(
                    "[{}] Error sending {} in {} ms: {} (attempt {}/{})",
                    crate::log_prefix(),
                    item_type,
                    start.elapsed().as_millis(),
                    err,
                    attempt,
                    max_attempts
                );
            }
            Err(_) => {
                tracing::error!(
                    "[{}] Error sending {} in {} ms: timeout (attempt {}/{})",
                    crate::log_prefix(),
                    item_type,
                    start.elapsed().as_millis(),
                    attempt,
                    max_attempts
                );
            }
        }
    }
}

fn gzip(body: &[u8]) -> std::io::Result<Vec<u8>> {
    // Level 3 keeps most of the size win for protobuf payloads at noticeably
    // less CPU than the default (6); CPU is the scarcer resource during the
    // post-invocation flush window.
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(3));
    encoder.write_all(body)?;
    encoder.finish()
}

/// Adds the Lambda resource attributes to a resource received from user code.
/// Keys the SDK already set are kept, so the SDK's own values win. Without this,
/// SDK telemetry and the extension's own telemetry for the same function can
/// land on different resources.
fn merge_resource_attributes(resource: &mut Option<Resource>, attributes: &[KeyValue]) {
    let resource = resource.get_or_insert_with(Default::default);
    merge_missing_attributes(&mut resource.attributes, attributes);
}

fn merge_missing_attributes(target: &mut Vec<KeyValue>, attributes: &[KeyValue]) {
    // Both sources have unique keys. Only compare against the original target,
    // otherwise each environment variable scans all the ones just appended.
    let original_len = target.len();
    for kv in attributes {
        if !target[..original_len]
            .iter()
            .any(|existing| existing.key == kv.key)
        {
            target.push(kv.clone());
        }
    }
}

/// HTTP bodies are moved off their spans into `dash0_payload` logs on receive; mask them here,
/// at export, so the receive handler that the distro's flush waits on does no masking work.
fn mask_http_payload_logs(
    logs: &mut [crate::state::invocation_data::TelemetryLog],
    rules: &PayloadRules,
) {
    use crate::otlp::payload_masking::{mask_payload_log_body, Kind};
    for log in logs.iter_mut() {
        let kind = match log.custom_attributes.iter().find_map(|(k, v)| {
            (k == crate::otlp::attributes::DASH0_FAAS_PAYLOAD_TYPE).then_some(v.as_str())
        }) {
            Some("http_request_body") => Kind::RequestBody,
            Some("http_response_body") => Kind::ResponseBody,
            _ => continue,
        };
        if let serde_json::Value::String(body) = &mut log.record {
            if let std::borrow::Cow::Owned(masked) = mask_payload_log_body(body, rules.rule(kind)) {
                *body = masked;
            }
        }
    }
}

fn combine_items<S, R>(
    items: &[S],
    get_body: impl Fn(&S) -> &[u8],
    decode_and_extract: impl Fn(&[u8]) -> Result<Vec<R>, prost::DecodeError>,
    item_type: &str,
) -> Vec<R> {
    let mut combined = Vec::new();
    for item in items {
        match decode_and_extract(get_body(item)) {
            Ok(resources) => combined.extend(resources),
            Err(err) => {
                tracing::error!(
                    "[{}] Failed to decode {} payload: {}",
                    crate::log_prefix(),
                    item_type,
                    err
                );
            }
        }
    }
    combined
}

#[cfg(test)]
mod concurrency_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::Method;
    use opentelemetry_proto::tonic::trace::v1::ResourceSpans;

    #[test]
    fn span_attribute_masking_at_export() {
        use opentelemetry_proto::tonic::common::v1::any_value::Value;
        use opentelemetry_proto::tonic::common::v1::{AnyValue, ArrayValue, KeyValue};
        use opentelemetry_proto::tonic::resource::v1::Resource;
        use opentelemetry_proto::tonic::trace::v1::span::{Event, Link};
        use opentelemetry_proto::tonic::trace::v1::{ScopeSpans, Span};

        const CHILD: &str = "DASH0_TEST_SPAN_MASK_EXPECTED";
        if std::env::var(CHILD).is_err() {
            // Each process gets fresh OnceCells, without changing other tests' environment.
            for (setting, general, expected) in [
                (None, None, ""),
                (Some("false"), None, ""),
                (Some("true"), None, "0,1,2"),
                (Some("true"), Some(r#"["^user[.]email$"]"#), "3"),
                (Some("true"), Some("[]"), ""),
                (Some(r#"["^user[.]email$"]"#), None, "3"),
                (Some(r#"["^user[.]email$"]"#), Some(r#"[".*"]"#), "3"),
                (Some(r#"[".*"]"#), None, "0,1,2,3,4"),
                (Some("[]"), Some(r#"[".*"]"#), ""),
                (Some("inherit"), None, ""),
                (Some("all"), None, ""),
                (Some("[null]"), None, ""),
                (Some(r#"[".*password.*", "["]"#), None, ""),
            ] {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "otlp::exporter::tests::span_attribute_masking_at_export",
                        "--nocapture",
                    ])
                    .env_remove("DASH0_MASK_SPAN_ATTRIBUTES")
                    .env_remove("DASH0_MASK_RULES")
                    .env_remove("DASH0_MASK_ENV_VARS")
                    .env(CHILD, expected);
                if let Some(setting) = setting {
                    command.env("DASH0_MASK_SPAN_ATTRIBUTES", setting);
                }
                if let Some(general) = general {
                    command.env("DASH0_MASK_RULES", general);
                }
                let output = command.output().unwrap();
                assert!(
                    output.status.success(),
                    "setting={setting:?}, general={general:?}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                print!("{}", String::from_utf8_lossy(&output.stdout));
            }
            return;
        }

        crate::otlp::masking::init_masking_rules();
        let attributes: Vec<KeyValue> = [
            ("User.Password", Value::StringValue("secret".into())),
            ("api_token", Value::IntValue(123)),
            (
                "secret.flags",
                Value::ArrayValue(ArrayValue {
                    values: vec![AnyValue {
                        value: Some(Value::BoolValue(true)),
                    }],
                }),
            ),
            ("user.email", Value::StringValue("alice@example.com".into())),
            (
                "custom.data",
                Value::StringValue(r#"{"password":"visible"}"#.into()),
            ),
        ]
        .into_iter()
        .map(|(key, value)| KeyValue {
            key: key.into(),
            value: Some(AnyValue { value: Some(value) }),
        })
        .collect();
        let span = Span {
            name: "password-operation".into(),
            attributes: attributes.clone(),
            events: vec![Event {
                attributes: attributes.clone(),
                ..Default::default()
            }],
            links: vec![Link {
                attributes: attributes.clone(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let resource = Resource {
            attributes: attributes.clone(),
            ..Default::default()
        };
        let scope = ScopeSpans {
            spans: vec![span.clone(), span.clone()],
            ..Default::default()
        };
        let request = ExportTraceServiceRequest {
            resource_spans: vec![
                ResourceSpans {
                    resource: Some(resource),
                    scope_spans: vec![scope.clone(), scope],
                    ..Default::default()
                };
                2
            ],
        };
        let mut trace = create_valid_trace(vec!["invocation".into()], 0);
        trace.body = request.encode_to_vec();
        let output = _build_traces_request(vec![trace.clone(), trace], None).unwrap();
        let decoded = ExportTraceServiceRequest::decode(output.as_slice()).unwrap();
        assert_eq!(decoded.resource_spans.len(), 4);
        println!(
            "setting={:?}, exported attributes={:?}",
            std::env::var("DASH0_MASK_SPAN_ATTRIBUTES").ok(),
            decoded.resource_spans[0].scope_spans[0].spans[0].attributes
        );
        let expected = std::env::var(CHILD).unwrap();
        for resource in decoded.resource_spans {
            assert!(resource
                .resource
                .unwrap()
                .attributes
                .starts_with(&attributes));
            for scope in resource.scope_spans {
                for actual in scope.spans {
                    assert_eq!(actual.name, span.name);
                    assert_eq!(actual.events, span.events);
                    assert_eq!(actual.links, span.links);
                    assert_eq!(actual.attributes.len(), attributes.len());
                    for (index, (actual, original)) in
                        actual.attributes.iter().zip(&attributes).enumerate()
                    {
                        assert_eq!(actual.key, original.key);
                        if expected
                            .split(',')
                            .any(|masked| masked == index.to_string())
                        {
                            assert_eq!(
                                actual.value,
                                Some(AnyValue {
                                    value: Some(Value::StringValue("****".into()))
                                })
                            );
                        } else {
                            assert_eq!(actual, original);
                        }
                    }
                }
            }
        }
    }

    fn create_valid_trace(invocation_ids: Vec<String>, resource_spans_count: usize) -> StoredTrace {
        let resource_spans: Vec<ResourceSpans> = (0..resource_spans_count)
            .map(|_| ResourceSpans::default())
            .collect();

        let export_request = ExportTraceServiceRequest { resource_spans };

        StoredTrace {
            method: Method::POST,
            path_and_query: "/v1/traces".to_string(),
            headers: header::HeaderMap::new(),
            body: export_request.encode_to_vec(),
            invocation_ids,
            contains_handler_span: false,
        }
    }

    fn create_invalid_trace(invocation_ids: Vec<String>) -> StoredTrace {
        StoredTrace {
            method: Method::POST,
            path_and_query: "/v1/traces".to_string(),
            headers: header::HeaderMap::new(),
            body: vec![0xFF, 0xFF, 0xFF], // Invalid protobuf
            invocation_ids,
            contains_handler_span: false,
        }
    }

    fn combine_test_traces(traces: &[StoredTrace]) -> Vec<ResourceSpans> {
        combine_items(
            traces,
            |t| &t.body,
            |b| ExportTraceServiceRequest::decode(b).map(|d| d.resource_spans),
            "trace",
        )
    }

    #[test]
    fn test_combine_traces_single_valid_trace() {
        let traces = vec![create_valid_trace(vec!["inv-1".to_string()], 2)];

        let resource_spans = combine_test_traces(&traces);

        assert_eq!(resource_spans.len(), 2);
    }

    #[test]
    fn test_combine_traces_multiple_valid_traces() {
        let traces = vec![
            create_valid_trace(vec!["inv-1".to_string()], 2),
            create_valid_trace(vec!["inv-2".to_string()], 3),
            create_valid_trace(vec!["inv-3".to_string()], 1),
        ];

        let resource_spans = combine_test_traces(&traces);

        assert_eq!(resource_spans.len(), 6); // 2 + 3 + 1
    }

    #[test]
    fn test_combine_traces_with_invalid_base_trace() {
        let traces = vec![
            create_invalid_trace(vec!["inv-1".to_string()]),
            create_valid_trace(vec!["inv-2".to_string()], 2),
        ];

        let resource_spans = combine_test_traces(&traces);

        assert_eq!(resource_spans.len(), 2); // Only from trace2
    }

    #[test]
    fn test_combine_traces_with_invalid_subsequent_trace() {
        let traces = vec![
            create_valid_trace(vec!["inv-1".to_string()], 2),
            create_invalid_trace(vec!["inv-2".to_string()]),
            create_valid_trace(vec!["inv-3".to_string()], 1),
        ];

        let resource_spans = combine_test_traces(&traces);

        assert_eq!(resource_spans.len(), 3); // 2 from base + 1 from trace3
    }

    #[test]
    fn test_combine_traces_all_invalid() {
        let traces = vec![
            create_invalid_trace(vec!["inv-1".to_string()]),
            create_invalid_trace(vec!["inv-2".to_string()]),
        ];

        let resource_spans = combine_test_traces(&traces);

        assert!(resource_spans.is_empty());
    }

    #[test]
    fn test_combine_traces_with_multiple_invocation_ids() {
        let traces = vec![
            create_valid_trace(vec!["inv-1".to_string(), "inv-2".to_string()], 1),
            create_valid_trace(vec!["inv-3".to_string(), "inv-4".to_string()], 1),
        ];

        let resource_spans = combine_test_traces(&traces);

        assert_eq!(resource_spans.len(), 2);
    }

    #[test]
    fn test_combine_traces_empty_resource_spans() {
        let traces = vec![
            create_valid_trace(vec!["inv-1".to_string()], 0),
            create_valid_trace(vec!["inv-2".to_string()], 0),
        ];

        let resource_spans = combine_test_traces(&traces);

        assert!(resource_spans.is_empty());
    }

    #[tokio::test]
    async fn test_build_otlp_request_gzip_wiring() {
        use flate2::read::GzDecoder;
        use http_body_util::BodyExt;
        use std::io::Read;

        std::env::set_var("DASH0_ENDPOINT", "https://example.com:443/v1/traces");

        let original = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans::default()],
        }
        .encode_to_vec();
        let compressed = gzip(&original).expect("gzip should succeed");

        let req = _build_otlp_request(
            "/v1/traces",
            Method::POST,
            compressed.clone().into(),
            true,
            None,
        )
        .expect("request should build");

        // (a) Content-Encoding: gzip is set
        assert_eq!(
            req.headers()
                .get(header::CONTENT_ENCODING)
                .unwrap()
                .to_str()
                .unwrap(),
            "gzip"
        );
        // (b) Content-Length matches the compressed body length
        assert_eq!(
            req.headers()
                .get(header::CONTENT_LENGTH)
                .unwrap()
                .to_str()
                .unwrap(),
            compressed.len().to_string()
        );

        // (c) The body is sent verbatim and gunzips back to the original protobuf.
        // Also guards against reordering the gzip call relative to header setup.
        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body_bytes.as_ref(), compressed.as_slice());
        let mut decoder = GzDecoder::new(&body_bytes[..]);
        let mut decompressed = Vec::new();
        decoder.read_to_end(&mut decompressed).unwrap();
        assert_eq!(decompressed, original);
    }

    #[tokio::test]
    async fn test_build_otlp_request_without_gzip() {
        use http_body_util::BodyExt;

        std::env::set_var("DASH0_ENDPOINT", "https://example.com:443/v1/traces");

        let body = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans::default()],
        }
        .encode_to_vec();

        let req = _build_otlp_request("/v1/traces", Method::POST, body.clone().into(), false, None)
            .expect("request should build");

        // No Content-Encoding header when compression is disabled
        assert!(req.headers().get(header::CONTENT_ENCODING).is_none());
        // Content-Length matches the raw body, which is sent verbatim
        assert_eq!(
            req.headers()
                .get(header::CONTENT_LENGTH)
                .unwrap()
                .to_str()
                .unwrap(),
            body.len().to_string()
        );
        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body_bytes.as_ref(), body.as_slice());
    }

    #[test]
    fn test_build_otlp_request_sets_bearer_token() {
        std::env::set_var("DASH0_ENDPOINT", "https://example.com:443/v1/traces");

        let req = _build_otlp_request("/v1/traces", Method::POST, Bytes::new(), false, Some("tok"))
            .expect("request should build");
        assert_eq!(
            req.headers()
                .get(header::AUTHORIZATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "Bearer tok"
        );

        for token in [None, Some("")] {
            let req = _build_otlp_request("/v1/traces", Method::POST, Bytes::new(), false, token)
                .expect("request should build");
            assert!(req.headers().get(header::AUTHORIZATION).is_none());
        }
    }

    /// Regression for a long, high-volume invocation (Java agent posting
    /// 512-span batches): the flush must split into requests below the ingress
    /// limit (~20 MiB uncompressed) instead of one merged request, keep every
    /// span, and an early flush must leave the handler span buffered.
    #[test]
    #[serial_test::serial]
    fn flush_splits_large_invocation_and_keeps_handler_span_pinned() {
        use crate::state::invocation_entry;
        use opentelemetry_proto::tonic::common::v1::any_value::Value;
        use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
        use opentelemetry_proto::tonic::trace::v1::{ScopeSpans, Span};

        let invocation_id = "inv-large";
        let _ = invocation_entry::take_all_traces();

        let batch = |first: usize| {
            let spans = (first..first + 512)
                .map(|i| Span {
                    span_id: (i as u64).to_be_bytes().to_vec(),
                    attributes: vec![KeyValue {
                        key: "url.full".to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("x".repeat(400))),
                        }),
                    }],
                    ..Default::default()
                })
                .collect();
            ExportTraceServiceRequest {
                resource_spans: vec![ResourceSpans {
                    scope_spans: vec![ScopeSpans {
                        spans,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }
            .encode_to_vec()
        };
        let store = |body: Vec<u8>, contains_handler_span: bool| {
            invocation_entry::store_trace_by_id(
                invocation_id,
                StoredTrace {
                    method: Method::POST,
                    path_and_query: "/v1/traces".to_string(),
                    headers: header::HeaderMap::new(),
                    body,
                    invocation_ids: vec![invocation_id.to_string()],
                    contains_handler_span,
                },
            )
        };

        // ~24 MiB of child spans: over the ingress limit as a single request.
        let batches = 100;
        for b in 0..batches {
            store(batch(b * 512), false);
        }
        store(batch(1_000_000), true);

        let flushable = invocation_entry::take_flushable_traces();
        assert_eq!(flushable.len(), batches);
        let remaining = invocation_entry::take_all_traces();
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].contains_handler_span);

        let total: usize = flushable.iter().map(|t| t.body.len()).sum();
        assert!(total > 20 * 1024 * 1024);

        let mut spans = 0;
        let chunks = chunk_by_size(flushable, |t| t.body.len());
        assert!(chunks.len() > 1);
        for chunk in chunks {
            let body = _build_traces_request(chunk, None).expect("body");
            assert!(
                body.len() <= MAX_REQUEST_BYTES,
                "request of {} bytes",
                body.len()
            );
            spans += ExportTraceServiceRequest::decode(body.as_slice())
                .unwrap()
                .resource_spans
                .iter()
                .flat_map(|rs| &rs.scope_spans)
                .map(|ss| ss.spans.len())
                .sum::<usize>();
        }
        assert_eq!(spans, batches * 512);
    }

    #[test]
    fn test_build_traces_request_happy_flow() {
        use std::env;

        // Set up environment variable for endpoint
        env::set_var("DASH0_ENDPOINT", "https://example.com:443/v1/traces");

        // Create valid traces
        let trace1 = create_valid_trace(vec!["inv-1".to_string()], 2);
        let trace2 = create_valid_trace(vec!["inv-2".to_string()], 3);
        let traces = vec![trace1, trace2];

        // Call _build_traces_request
        let result = _build_traces_request(traces, None);

        // Verify we got a result
        assert!(result.is_some());
    }

    fn string_kv(key: &str, value: &str) -> KeyValue {
        use opentelemetry_proto::tonic::common::v1::{any_value::Value, AnyValue};
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.to_string())),
            }),
        }
    }

    fn attribute_values(resource: &Option<Resource>, key: &str) -> Vec<String> {
        use opentelemetry_proto::tonic::common::v1::{any_value::Value, AnyValue};
        resource
            .as_ref()
            .map(|r| r.attributes.as_slice())
            .unwrap_or_default()
            .iter()
            .filter(|kv| kv.key == key)
            .filter_map(|kv| match &kv.value {
                Some(AnyValue {
                    value: Some(Value::StringValue(s)),
                }) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    // A resource as an SDK sends it: OTEL_RESOURCE_ATTRIBUTES applied, but none of
    // the attributes only the extension knows, like the function ARN.
    fn sdk_resource() -> Option<Resource> {
        Some(Resource {
            attributes: vec![
                string_kv("service.name", "sdk-service"),
                string_kv("cloud.platform", "set-by-sdk"),
            ],
            ..Default::default()
        })
    }

    // Puts the process-wide state that get_resources_attributes and
    // get_env_var_attrs read into a known shape. Callers must be #[serial].
    fn set_up_lambda_state() {
        crate::state::global::reset_for_tests();
        crate::otlp::resources::reset_env_vars_file_cache_for_test();
        let _ = std::fs::remove_file("/tmp/dash0_env_vars");
        std::env::remove_var("OTEL_SERVICE_NAME");
        std::env::remove_var("OTEL_RESOURCE_ATTRIBUTES");
        std::env::set_var("AWS_REGION", "eu-west-1");
        std::env::set_var("AWS_LAMBDA_FUNCTION_NAME", "my-fn");
        crate::state::global::store_account_id("123456789012");

        std::fs::write(
            "/tmp/dash0_env_vars",
            serde_json::json!({ "MY_SETTING": "on" }).to_string(),
        )
        .unwrap();
        crate::state::global::init_env_var_attrs();
        std::fs::remove_file("/tmp/dash0_env_vars").unwrap();
    }

    fn tear_down_lambda_state() {
        crate::state::global::reset_for_tests();
        crate::otlp::resources::reset_env_vars_file_cache_for_test();
        std::env::remove_var("AWS_REGION");
        std::env::remove_var("AWS_LAMBDA_FUNCTION_NAME");
    }

    const FUNCTION_ARN: &str = "arn:aws:lambda:eu-west-1:123456789012:function:my-fn";
    const ENV_KEY: &str = "process.environment_variable.MY_SETTING";

    fn assert_enriched(resource: &Option<Resource>) {
        assert_eq!(
            attribute_values(resource, "cloud.resource_id"),
            vec![FUNCTION_ARN]
        );
        assert_eq!(
            attribute_values(resource, "cloud.account.id"),
            vec!["123456789012"]
        );
        // The SDK's own values win, and no key appears twice.
        assert_eq!(
            attribute_values(resource, "service.name"),
            vec!["sdk-service"]
        );
        assert_eq!(
            attribute_values(resource, "cloud.platform"),
            vec!["set-by-sdk"]
        );
    }

    #[test]
    fn test_merge_resource_attributes_keeps_existing_keys() {
        let mut resource = sdk_resource();
        let attributes = vec![
            string_kv("service.name", "from-extension"),
            string_kv("cloud.resource_id", "arn"),
        ];

        merge_resource_attributes(&mut resource, &attributes);

        assert_eq!(
            attribute_values(&resource, "service.name"),
            vec!["sdk-service"]
        );
        assert_eq!(
            attribute_values(&resource, "cloud.resource_id"),
            vec!["arn"]
        );
        assert_eq!(resource.unwrap().attributes.len(), 3);
    }

    #[test]
    fn test_merge_resource_attributes_creates_missing_resource() {
        let mut resource = None;

        merge_resource_attributes(&mut resource, &[string_kv("cloud.platform", "aws_lambda")]);

        assert_eq!(
            attribute_values(&resource, "cloud.platform"),
            vec!["aws_lambda"]
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_build_metrics_request_adds_lambda_resource_attributes() {
        use opentelemetry_proto::tonic::metrics::v1::ResourceMetrics;
        set_up_lambda_state();

        let body = ExportMetricsServiceRequest {
            resource_metrics: vec![
                ResourceMetrics {
                    resource: sdk_resource(),
                    ..Default::default()
                },
                // Some exporters omit the resource entirely.
                ResourceMetrics::default(),
            ],
        }
        .encode_to_vec();
        let metric = StoredMetric {
            method: Method::POST,
            path_and_query: "/v1/metrics".to_string(),
            headers: header::HeaderMap::new(),
            body,
        };

        let encoded = build_metrics_request(vec![metric]).expect("request should build");
        tear_down_lambda_state();

        let decoded = ExportMetricsServiceRequest::decode(encoded.as_slice()).unwrap();
        assert_enriched(&decoded.resource_metrics[0].resource);
        for metrics in &decoded.resource_metrics {
            assert!(attribute_values(&metrics.resource, ENV_KEY).is_empty());
        }
        let bare = &decoded.resource_metrics[1].resource;
        assert_eq!(attribute_values(bare, "cloud.platform"), vec!["aws_lambda"]);
        assert_eq!(
            attribute_values(bare, "cloud.resource_id"),
            vec![FUNCTION_ARN]
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_build_logs_request_adds_lambda_resource_attributes() {
        set_up_lambda_state();

        let body = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: sdk_resource(),
                ..Default::default()
            }],
        }
        .encode_to_vec();
        let log = StoredLog {
            method: Method::POST,
            path_and_query: "/v1/logs".to_string(),
            headers: header::HeaderMap::new(),
            body,
        };

        let encoded = build_logs_request(vec![log], None).expect("request should build");
        tear_down_lambda_state();

        let decoded = ExportLogsServiceRequest::decode(encoded.as_slice()).unwrap();
        assert_enriched(&decoded.resource_logs[0].resource);
        assert!(attribute_values(&decoded.resource_logs[0].resource, ENV_KEY).is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn test_telemetry_logs_keep_lambda_identity_without_environment_variables() {
        set_up_lambda_state();
        let log = TelemetryLog {
            time: "2023-10-26T12:00:00.000Z".to_string(),
            r#type: "function".to_string(),
            record: serde_json::json!("Hello World"),
            invocation_id: None,
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        };
        let encoded = build_telemetry_request(vec![log]).expect("request should build");
        tear_down_lambda_state();

        let decoded = ExportLogsServiceRequest::decode(encoded.as_slice()).unwrap();
        let resource = &decoded.resource_logs[0].resource;
        assert_eq!(
            attribute_values(resource, "cloud.resource_id"),
            vec![FUNCTION_ARN]
        );
        assert!(attribute_values(resource, ENV_KEY).is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn test_build_traces_request_adds_lambda_resource_attributes() {
        set_up_lambda_state();

        let body = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: sdk_resource(),
                ..Default::default()
            }],
        }
        .encode_to_vec();
        let trace = StoredTrace {
            method: Method::POST,
            path_and_query: "/v1/traces".to_string(),
            headers: header::HeaderMap::new(),
            body,
            invocation_ids: vec!["inv-1".to_string()],
            contains_handler_span: false,
        };

        let encoded = _build_traces_request(vec![trace], None).expect("request should build");
        tear_down_lambda_state();

        let decoded = ExportTraceServiceRequest::decode(encoded.as_slice()).unwrap();
        assert_enriched(&decoded.resource_spans[0].resource);
        assert_eq!(
            attribute_values(&decoded.resource_spans[0].resource, ENV_KEY),
            vec!["on"]
        );
    }
}

/// Receive → store → export build for one invocation, per `DASH0_MASK_*` configuration,
/// asserting on the bytes the exporter would send. The binary-level harness is
/// `tests/masking_e2e.rs`.
#[cfg(test)]
mod pipeline {
    use super::*;
    use crate::otlp::payload_masking::MASKED;
    use crate::otlp::span_mutations::process_trace_request;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue};
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
    use serial_test::serial;

    const S: &str = "XQZSECRET";

    fn kv(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.into())),
            }),
        }
    }

    struct Exported {
        attrs: Vec<(String, String)>,
        request_body_log: String,
        response_body_log: String,
    }

    impl Exported {
        fn attr(&self, key: &str) -> &str {
            &self.attrs.iter().find(|(k, _)| k == key).unwrap().1
        }
    }

    fn export(vars: &[(&str, &str)], enabled: bool) -> Exported {
        let rules = PayloadRules::from_lookup(|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        });
        let id = "pipeline-masking-1";
        crate::state::invocation_entry::remove(id);
        crate::state::invocation_data::store_current_invocation_id(id);

        let mut request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "@opentelemetry/instrumentation-http".into(),
                        ..Default::default()
                    }),
                    spans: vec![Span {
                        trace_id: vec![1; 16],
                        span_id: vec![2; 8],
                        kind: 3,
                        start_time_unix_nano: 10_000_000,
                        end_time_unix_nano: 20_000_000,
                        attributes: vec![
                            kv(
                                "url.full",
                                &format!("https://h/p?token={S}&email=jane&page=1"),
                            ),
                            kv(
                                "http.request.query",
                                &format!(r#"{{"password":"{S}","email":"jane"}}"#),
                            ),
                            kv(
                                "http.request.headers",
                                &format!(r#"{{"authorization":"{S}","x-email":"jane"}}"#),
                            ),
                            kv(
                                "http.response.headers",
                                &format!(r#"{{"x-api-key":"{S}","x-email":"jane"}}"#),
                            ),
                            kv("http.request.header.authorization", S),
                            kv(
                                "http.request.body",
                                &format!(r#"{{"password":"{S}","email":"jane","orderId":"42"}}"#),
                            ),
                            // Cut by the distro's attribute limit.
                            kv(
                                "http.response.body",
                                &format!(r#"{{"email":"jane","sessionToken":"{S}"#),
                            ),
                            kv("gen_ai.usage.input_tokens", "12"),
                        ],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let mut ids = Vec::new();
        let mut body = Vec::new();
        process_trace_request(&mut request, &mut ids, &mut body);

        let trace = StoredTrace {
            method: hyper::Method::POST,
            path_and_query: "/v1/traces".into(),
            headers: Default::default(),
            body,
            invocation_ids: vec![id.into()],
            contains_handler_span: true,
        };
        let rules = enabled.then_some(&rules);
        let exported = ExportTraceServiceRequest::decode(
            _build_traces_request(vec![trace], rules)
                .unwrap()
                .as_slice(),
        )
        .unwrap();

        let mut logs = crate::state::invocation_entry::remove(id).unwrap().logs;
        if let Some(rules) = rules {
            mask_http_payload_logs(&mut logs, rules);
        }
        let log_of = |t: &str| {
            logs.iter()
                .find(|l| l.custom_attributes.iter().any(|(_, v)| v == t))
                .and_then(|l| l.record.as_str().map(str::to_string))
                .unwrap()
        };
        Exported {
            attrs: exported.resource_spans[0].scope_spans[0].spans[0]
                .attributes
                .iter()
                .filter_map(|kv| match &kv.value {
                    Some(AnyValue {
                        value: Some(Value::StringValue(v)),
                    }) => Some((kv.key.clone(), v.clone())),
                    _ => None,
                })
                .collect(),
            request_body_log: log_of("http_request_body"),
            response_body_log: log_of("http_response_body"),
        }
    }

    #[test]
    #[serial]
    fn disabled_exports_payloads_as_received() {
        let e = export(&[], false);
        assert!(e.attr("url.full").contains(S));
        assert!(e.attr("http.request.header.authorization").contains(S));
        assert!(e.request_body_log.contains(S));
    }

    #[test]
    #[serial]
    fn defaults_mask_every_payload_and_nothing_else() {
        let e = export(&[], true);
        for (k, v) in &e.attrs {
            assert!(!v.contains(S), "{k} leaked: {v}");
        }
        assert!(!e.request_body_log.contains(S), "{}", e.request_body_log);
        assert!(!e.response_body_log.contains(S), "{}", e.response_body_log);
        assert_eq!(
            e.attr("url.full"),
            "https://h/p?token=****&email=jane&page=1"
        );
        assert_eq!(e.attr("gen_ai.usage.input_tokens"), "12");
        // Personal data the defaults don't name is kept.
        assert!(e.request_body_log.contains(r#""email":"jane""#));
        assert!(e.attr("http.request.headers").contains("jane"));
    }

    #[test]
    #[serial]
    fn custom_mask_rules_replace_the_defaults_everywhere() {
        let e = export(&[("DASH0_MASK_RULES", r#"[".*email.*"]"#)], true);
        for (k, v) in &e.attrs {
            assert!(!v.contains("jane"), "{k} kept personal data: {v}");
        }
        assert!(
            e.attr("url.full").contains(S),
            "defaults must no longer apply"
        );
        assert!(!e.request_body_log.contains("jane") && e.request_body_log.contains(S));
    }

    #[test]
    #[serial]
    fn each_variable_controls_only_its_payload() {
        let cases: &[(&str, &str)] = &[
            ("DASH0_MASK_QUERY_PARAMS", "url.full"),
            ("DASH0_MASK_QUERY_PARAMS", "http.request.query"),
            ("DASH0_MASK_REQUEST_HEADERS", "http.request.headers"),
            (
                "DASH0_MASK_REQUEST_HEADERS",
                "http.request.header.authorization",
            ),
            ("DASH0_MASK_RESPONSE_HEADERS", "http.response.headers"),
        ];
        for (var, key) in cases {
            // `[]` turns masking off for this payload type only.
            let e = export(&[(var, "[]")], true);
            assert!(e.attr(key).contains(S), "{var}=[] should leave {key}");
            for (k, v) in &e.attrs {
                if !cases.iter().any(|(cv, ck)| cv == var && ck == k) {
                    assert!(!v.contains(S), "{var}=[] unmasked {k}: {v}");
                }
            }
        }
        let e = export(&[("DASH0_MASK_REQUEST_BODY", "[]")], true);
        assert!(e.request_body_log.contains(S));
        assert!(!e.response_body_log.contains(S));
        let e = export(&[("DASH0_MASK_RESPONSE_BODY", "[]")], true);
        assert!(!e.request_body_log.contains(S));
        assert!(e.response_body_log.contains(S));
    }

    #[test]
    #[serial]
    fn all_hides_whole_payloads() {
        let e = export(
            &[
                ("DASH0_MASK_REQUEST_BODY", "all"),
                ("DASH0_MASK_REQUEST_HEADERS", "all"),
                ("DASH0_MASK_QUERY_PARAMS", "all"),
            ],
            true,
        );
        assert_eq!(e.attr("http.request.headers"), MASKED);
        assert_eq!(e.attr("http.request.query"), MASKED);
        assert_eq!(e.attr("url.full"), "https://h/p?****");
        assert!(
            e.request_body_log.starts_with(r#"{"message":"****""#),
            "{}",
            e.request_body_log
        );
        // DASH0_MASK_RULES=all reaches every payload type that has no own variable.
        let e = export(&[("DASH0_MASK_RULES", "all")], true);
        assert_eq!(e.attr("http.response.headers"), MASKED);
    }

    #[test]
    #[serial]
    fn invalid_values_fall_back_to_mask_rules() {
        let e = export(
            &[
                ("DASH0_MASK_REQUEST_HEADERS", "{not json"),
                ("DASH0_MASK_RULES", r#"[".*email.*"]"#),
            ],
            true,
        );
        assert!(!e.attr("http.request.headers").contains("jane"));
        assert!(e.attr("http.request.headers").contains(S));
    }

    /// An OTLP log record sent to `/v1/logs`, exported with `vars` (or unmasked):
    /// (`http.request.body` attribute, body).
    fn export_otlp_log(vars: &[(&str, &str)], enabled: bool) -> (String, String) {
        use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};

        let rules = PayloadRules::from_lookup(|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        });
        let json = format!(r#"{{"password":"{S}","email":"jane"}}"#);
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        body: Some(AnyValue {
                            value: Some(Value::StringValue(json.clone())),
                        }),
                        attributes: vec![kv("http.request.body", &json)],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let log = StoredLog {
            method: hyper::Method::POST,
            path_and_query: "/v1/logs".into(),
            headers: Default::default(),
            body: request.encode_to_vec(),
        };
        let exported = ExportLogsServiceRequest::decode(
            build_logs_request(vec![log], enabled.then_some(&rules))
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        let record = &exported.resource_logs[0].scope_logs[0].log_records[0];
        let text = |v: &Option<AnyValue>| match v.as_ref().and_then(|v| v.value.as_ref()) {
            Some(Value::StringValue(s)) => s.clone(),
            other => panic!("not a string: {other:?}"),
        };
        (text(&record.attributes[0].value), text(&record.body))
    }

    #[test]
    fn otlp_logs_are_masked_on_export() {
        let (attr, body) = export_otlp_log(&[], false);
        assert!(attr.contains(S) && body.contains(S));

        let (attr, body) = export_otlp_log(&[], true);
        assert!(!attr.contains(S) && attr.contains("jane"), "{attr}");
        assert!(!body.contains(S) && body.contains("jane"), "{body}");

        // `all` masks payload attributes but is not applied to log bodies (docs/masking.md).
        let (attr, body) = export_otlp_log(&[("DASH0_MASK_RULES", "all")], true);
        assert_eq!(attr, MASKED);
        assert!(body.contains(S), "{body}");
    }
}
