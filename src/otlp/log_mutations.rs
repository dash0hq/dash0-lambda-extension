use crate::extension::log_tee::{LOG_TEE_DROPPED, LOG_TEE_STOPPED};
use crate::state::invocation_data::TelemetryLog;
use crate::state::invocation_entry;
use chrono::DateTime;
use opentelemetry_proto::tonic::common::v1::AnyValue;
use opentelemetry_proto::tonic::logs::v1::LogRecord;

/// Formats a platform.report log record into a CloudWatch-style REPORT message.
fn format_platform_report_message(record: &serde_json::Map<String, serde_json::Value>) -> String {
    let request_id = record
        .get("requestId")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let metrics = record.get("metrics").and_then(|v| v.as_object());

    let duration_ms = metrics
        .and_then(|m| m.get("durationMs"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    let billed_duration_ms = metrics
        .and_then(|m| m.get("billedDurationMs"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let memory_size_mb = metrics
        .and_then(|m| m.get("memorySizeMB"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let max_memory_used_mb = metrics
        .and_then(|m| m.get("maxMemoryUsedMB"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let init_duration_ms = metrics
        .and_then(|m| m.get("initDurationMs"))
        .and_then(|v| v.as_f64());

    let status = record.get("status").and_then(|v| v.as_str());
    let error_type = record.get("errorType").and_then(|v| v.as_str());

    // Format the REPORT message like CloudWatch
    let mut report_message = format!(
        "REPORT RequestId: {}\tDuration: {:.2} ms\tBilled Duration: {} ms\tMemory Size: {} MB\tMax Memory Used: {} MB",
        request_id, duration_ms, billed_duration_ms, memory_size_mb, max_memory_used_mb
    );

    if let Some(init_duration) = init_duration_ms {
        report_message.push_str(&format!("\tInit Duration: {:.2} ms", init_duration));
    }

    // Add status if it's not "success"
    if let Some(status_str) = status {
        if status_str != "success" {
            report_message.push_str(&format!("\tStatus: {}", status_str));
            if status_str != "timeout" {
                if let Some(error_type_str) = error_type {
                    report_message.push_str(&format!("\tError Type: {}", error_type_str));
                }
            }
        }
    }

    report_message
}

/// Formats a platform.start log record into a CloudWatch-style START message.
fn format_platform_start_message(record: &serde_json::Map<String, serde_json::Value>) -> String {
    let request_id = record
        .get("requestId")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let version = record
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    format!("START RequestId: {} Version: {}", request_id, version)
}

/// Formats a platform.runtimeDone log record into a CloudWatch-style END message.
fn format_platform_runtime_done_message(
    record: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let request_id = record
        .get("requestId")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    format!("END RequestId: {}", request_id)
}

/// Formats a platform.logsDropped record, which Lambda sends when it dropped
/// function logs because a Telemetry API subscriber could not keep up.
fn format_platform_logs_dropped_message(
    record: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let count = |key: &str| record.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    let reason = record.get("reason").and_then(|v| v.as_str()).unwrap_or("");
    format!(
        "Lambda dropped {} log records ({} bytes): {}",
        count("droppedRecords"),
        count("droppedBytes"),
        reason
    )
}

/// Formats the log tee's report that a channel stopped copying.
fn format_log_tee_stopped_message(record: &serde_json::Map<String, serde_json::Value>) -> String {
    let channel = match record.get("channel").and_then(|v| v.as_str()) {
        Some("log_fd") => "the log fd",
        Some(channel) => channel,
        None => "a channel",
    };
    format!(
        "Log tee stopped copying {}: function logs from this channel are missing from Dash0 until the execution environment is recycled",
        channel
    )
}

/// Formats the log tee's report that it dropped copies during an invocation,
/// like a platform.logsDropped record.
fn format_log_tee_dropped_message(record: &serde_json::Map<String, serde_json::Value>) -> String {
    let bytes = record
        .get("droppedBytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    format!(
        "{} bytes of function logs were not exported to Dash0 because the extension fell behind; CloudWatch has them",
        bytes
    )
}

/// Attempts to parse a Node.js Lambda log message into its severity and body.
/// Node.js Lambda logs follow the format:
///   <ISO-8601 timestamp>\t<UUID request-id>\t<SEVERITY>\t<message>
/// e.g.: 2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tINFO\tresponse.statusCode: 201
/// During init there is no request yet, and the runtime writes `-` (nodejs24.x and later)
/// or `undefined` (earlier runtimes) in its place.
/// Returns (severity, body) when the prefix matches, otherwise None.
fn parse_node_lambda_log_message(message: &str) -> Option<(&str, &str)> {
    use once_cell::sync::Lazy;
    use regex::Regex;

    static TIMESTAMP_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+Z$").unwrap());
    static REQUEST_ID_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
    });

    let mut parts = message.splitn(4, '\t');
    let timestamp = parts.next()?;
    let request_id = parts.next()?;
    let severity = parts.next()?.trim();
    let body = parts.next()?;

    if !TIMESTAMP_RE.is_match(timestamp) {
        return None;
    }
    if !matches!(request_id, "-" | "undefined") && !REQUEST_ID_RE.is_match(request_id) {
        return None;
    }
    if severity.is_empty() {
        return None;
    }
    Some((severity, body))
}

/// Attempts to parse a Python Lambda log message into its severity and body.
/// Python Lambda logs (default AWS_LAMBDA_LOG_FORMAT=TEXT) follow the format:
///   [LEVEL]\t<ISO-8601 timestamp>\t<request-id>\t<message>
/// e.g.: [INFO]\t2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tsomething happened
/// During init there is no request yet, and the runtime leaves the request id empty.
/// Returns (severity, body) when the prefix matches, otherwise None.
fn parse_python_lambda_log_message(message: &str) -> Option<(&str, &str)> {
    use once_cell::sync::Lazy;
    use regex::Regex;

    static LEVEL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\[(\w+)\]$").unwrap());
    static TIMESTAMP_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+Z$").unwrap());
    static REQUEST_ID_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
    });

    let mut parts = message.splitn(4, '\t');
    let level = parts.next()?;
    let timestamp = parts.next()?;
    let request_id = parts.next()?;
    let body = parts.next()?;

    let severity = LEVEL_RE.captures(level)?.get(1)?.as_str();
    if !TIMESTAMP_RE.is_match(timestamp) {
        return None;
    }
    if !request_id.is_empty() && !REQUEST_ID_RE.is_match(request_id) {
        return None;
    }
    Some((severity, body))
}

/// Maps a severity text to its OTLP severity number.
/// Unrecognized severity text maps to UNSPECIFIED (0) rather than guessing a level.
/// See https://opentelemetry.io/docs/specs/otel/logs/data-model/#severity-fields
fn severity_text_to_number(severity: &str) -> i32 {
    match severity.to_uppercase().as_str() {
        "TRACE" => 1,
        "DEBUG" => 5,
        "INFO" => 9,
        "WARN" | "WARNING" => 13,
        "ERROR" => 17,
        "FATAL" | "CRITICAL" => 21,
        _ => 0, // UNSPECIFIED
    }
}

/// Dash0 rejects log records whose string body exceeds 1 MiB, so a payload
/// log body must never grow past this, wrapper and JSON escaping included.
pub const MAX_LOG_BODY_BYTES: usize = 1024 * 1024;

fn payload_message(payload: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(payload)
        .unwrap_or_else(|_| serde_json::Value::String(payload.to_string()))
}

fn render_payload_body(payload_type: &str, message: &serde_json::Value) -> String {
    serde_json::json!({
        "name": "dash0_payload",
        "type": payload_type,
        "message": message,
    })
    .to_string()
}

/// Number of bytes `c` occupies inside a JSON string literal as serialized by
/// serde_json: `"` and `\` and the short control escapes take two bytes, other
/// control characters six (`\u00XX`), everything else its UTF-8 length.
fn json_escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Longest prefix of `s` whose JSON-escaped form fits in `budget` bytes.
fn cut_to_escaped_budget(s: &str, budget: usize) -> String {
    let mut used = 0;
    let mut end = 0;
    for (idx, c) in s.char_indices() {
        let cost = json_escaped_len(c);
        if used + cost > budget {
            break;
        }
        used += cost;
        end = idx + c.len_utf8();
    }
    s[..end].to_string()
}

/// Build the log body for a payload, shrinking the payload further if the
/// body (wrapper and escaping included) would exceed MAX_LOG_BODY_BYTES.
/// Valid JSON payloads get JSON-aware truncation first; string payloads, or
/// JSON payloads that had to fall back to a plain cut, are cut so that their
/// escaped form fits.
fn build_payload_body(payload: &str, payload_type: &str) -> String {
    let mut message = payload_message(payload);
    let mut body = render_payload_body(payload_type, &message);
    if body.len() <= MAX_LOG_BODY_BYTES {
        return body;
    }

    if !message.is_string() {
        let compact = message.to_string();
        let budget = MAX_LOG_BODY_BYTES.saturating_sub(body.len() - compact.len());
        message = payload_message(&crate::util::truncate::truncate_payload_to(
            &compact, budget,
        ));
        body = render_payload_body(payload_type, &message);
        if body.len() <= MAX_LOG_BODY_BYTES {
            return body;
        }
    }

    if let serde_json::Value::String(s) = &message {
        // Body = wrapper + escaped string; the wrapper is everything but the
        // escaped string content.
        let escaped_len = serde_json::to_string(s).map(|e| e.len() - 2).unwrap_or(0);
        let budget = MAX_LOG_BODY_BYTES.saturating_sub(body.len() - escaped_len);
        message = serde_json::Value::String(cut_to_escaped_budget(s, budget));
        body = render_payload_body(payload_type, &message);
    }
    tracing::debug!(
        "[{}] Shrunk {} payload log body to {} bytes to stay within the log body limit.",
        crate::log_prefix(),
        payload_type,
        body.len()
    );
    body
}

pub fn build_payload_log(
    payload: &str,
    payload_type: &str,
    invocation_id: &str,
    timestamp_nanos: Option<u64>,
    trace_id: Option<String>,
    span_id: Option<String>,
) -> Option<TelemetryLog> {
    if !crate::config::user::is_create_payload_log_records() {
        return None;
    }
    let time = match timestamp_nanos {
        Some(nanos) => chrono::DateTime::from_timestamp_nanos(nanos as i64).to_rfc3339(),
        None => chrono::Utc::now().to_rfc3339(),
    };
    Some(TelemetryLog {
        time,
        r#type: "function".to_string(),
        record: serde_json::Value::String(build_payload_body(payload, payload_type)),
        invocation_id: Some(invocation_id.to_string()),
        trace_id,
        span_id,
        custom_attributes: vec![(
            crate::otlp::attributes::DASH0_FAAS_PAYLOAD_TYPE.to_string(),
            payload_type.to_string(),
        )],
    })
}

/// Hex trace and span IDs as OTLP bytes; all zeros when absent or invalid.
fn decode_ids(trace_id: Option<&str>, span_id: Option<&str>) -> (Vec<u8>, Vec<u8>) {
    let decode = |hex_id: Option<&str>, len: usize| {
        hex_id
            .and_then(|h| hex::decode(h).ok())
            .filter(|id| id.len() == len)
            .unwrap_or_else(|| vec![0u8; len])
    };
    (decode(trace_id, 16), decode(span_id, 8))
}

pub fn map_logs_to_otlp(logs: &[TelemetryLog]) -> Vec<LogRecord> {
    let mut log_records = Vec::with_capacity(logs.len());
    // The decoded IDs of the invocation the previous line belonged to.
    let mut invocation_ids: Option<(String, (Vec<u8>, Vec<u8>))> = None;
    for log in logs {
        // Determine the log body based on log type
        let body_message = if log.r#type == "function" {
            match &log.record {
                serde_json::Value::String(s) => Some(s.clone()),
                _ => None,
            }
        } else if log.r#type == "platform.report" {
            // Handle platform.report logs
            if let serde_json::Value::Object(record) = &log.record {
                Some(format_platform_report_message(record))
            } else {
                None
            }
        } else if log.r#type == "platform.start" {
            // Handle platform.start logs
            if let serde_json::Value::Object(record) = &log.record {
                Some(format_platform_start_message(record))
            } else {
                None
            }
        } else if log.r#type == "platform.runtimeDone" {
            // Handle platform.runtimeDone logs
            if let serde_json::Value::Object(record) = &log.record {
                Some(format_platform_runtime_done_message(record))
            } else {
                None
            }
        } else if log.r#type == "platform.logsDropped" {
            if let serde_json::Value::Object(record) = &log.record {
                Some(format_platform_logs_dropped_message(record))
            } else {
                None
            }
        } else if log.r#type == LOG_TEE_STOPPED {
            if let serde_json::Value::Object(record) = &log.record {
                Some(format_log_tee_stopped_message(record))
            } else {
                None
            }
        } else if log.r#type == LOG_TEE_DROPPED {
            if let serde_json::Value::Object(record) = &log.record {
                Some(format_log_tee_dropped_message(record))
            } else {
                None
            }
        } else {
            None
        };

        // Skip if we couldn't extract a body message
        let mut body_message = match body_message {
            Some(msg) => msg,
            None => continue,
        };

        // Determine if this is a platform log (START, END, REPORT)
        let is_platform_log = log.r#type == "platform.start"
            || log.r#type == "platform.runtimeDone"
            || log.r#type == "platform.report";

        // dash0_payload logs (lambda_event, lambda_return_value, http bodies, ...) are
        // synthetic diagnostic dumps generated by the extension itself, not user log
        // lines, so - like platform logs - INFO is accurate rather than "unparsed".
        let is_dash0_payload_log = log
            .custom_attributes
            .iter()
            .any(|(key, _)| key == crate::otlp::attributes::DASH0_FAAS_PAYLOAD_TYPE);

        // Common processing for all log types
        let timestamp_nanos = if let Ok(dt) = DateTime::parse_from_rfc3339(&log.time) {
            dt.timestamp_nanos_opt().unwrap_or(0) as u64
        } else {
            0
        };

        let mut attributes = Vec::new();
        let mut trace_id = vec![0u8; 16];
        let mut span_id = vec![0u8; 8];

        if let Some(invocation_id) = &log.invocation_id {
            attributes.push(opentelemetry_proto::tonic::common::v1::KeyValue {
                key: crate::otlp::attributes::FAAS_INVOCATION_ID.to_string(),
                value: Some(AnyValue {
                    value: Some(
                        opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                            invocation_id.clone(),
                        ),
                    ),
                }),
            });

            // Use trace/span IDs from the log entry itself if present,
            // otherwise fall back to looking them up from the invocation entry,
            // once per run of lines of the same invocation.
            (trace_id, span_id) = if log.trace_id.is_some() || log.span_id.is_some() {
                decode_ids(log.trace_id.as_deref(), log.span_id.as_deref())
            } else {
                match &invocation_ids {
                    Some((id, ids)) if id == invocation_id => ids.clone(),
                    _ => {
                        let (tid, sid) =
                            invocation_entry::get_trace_span_ids_for_logs(invocation_id)
                                .unwrap_or((None, None));
                        let ids = decode_ids(tid.as_deref(), sid.as_deref());
                        invocation_ids = Some((invocation_id.clone(), ids.clone()));
                        ids
                    }
                }
            };
        }

        for (key, value) in &log.custom_attributes {
            attributes.push(opentelemetry_proto::tonic::common::v1::KeyValue {
                key: key.clone(),
                value: Some(AnyValue {
                    value: Some(
                        opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                            value.clone(),
                        ),
                    ),
                }),
            });
        }

        // The log tee's reports carry what they are about as attributes.
        if let serde_json::Value::Object(record) = &log.record {
            use opentelemetry_proto::tonic::common::v1::any_value::Value;
            let attribute =
                |key: &str, value: Value| opentelemetry_proto::tonic::common::v1::KeyValue {
                    key: key.to_string(),
                    value: Some(AnyValue { value: Some(value) }),
                };
            if log.r#type == LOG_TEE_STOPPED {
                if let Some(channel) = record.get("channel").and_then(|v| v.as_str()) {
                    attributes.push(attribute(
                        crate::otlp::attributes::DASH0_FAAS_LOG_CHANNEL,
                        Value::StringValue(channel.to_string()),
                    ));
                }
            } else if log.r#type == LOG_TEE_DROPPED {
                if let Some(bytes) = record.get("droppedBytes").and_then(|v| v.as_i64()) {
                    attributes.push(attribute(
                        crate::otlp::attributes::DASH0_FAAS_LOG_DROPPED_BYTES,
                        Value::IntValue(bytes),
                    ));
                }
            }
        }

        // Platform logs and dash0_payload logs are synthetic entries emitted by the
        // extension itself, so INFO is accurate for them. For actual user log
        // lines, only set a severity when we could parse one from the message;
        // otherwise leave it unset (UNSPECIFIED / empty text) rather than
        // guessing INFO.
        let severity: Option<String> = if log.r#type == LOG_TEE_STOPPED {
            Some("ERROR".to_string())
        } else if log.r#type == "platform.logsDropped" || log.r#type == LOG_TEE_DROPPED {
            Some("WARN".to_string())
        } else if is_platform_log || is_dash0_payload_log {
            Some("INFO".to_string())
        } else if let Some((sev, body)) = parse_node_lambda_log_message(&body_message)
            .or_else(|| parse_python_lambda_log_message(&body_message))
        {
            let sev = sev.to_string();
            body_message = body.to_string();
            Some(sev)
        } else {
            None
        };

        let (severity_number, severity_text) = match &severity {
            Some(sev) => (severity_text_to_number(sev), sev.to_uppercase()),
            None => (0, String::new()),
        };

        let log_record = LogRecord {
            time_unix_nano: timestamp_nanos,
            observed_time_unix_nano: timestamp_nanos,
            severity_number,
            severity_text,
            body: Some(AnyValue {
                value: Some(
                    opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                        body_message,
                    ),
                ),
            }),
            attributes,
            trace_id,
            span_id,
            ..Default::default()
        };
        log_records.push(log_record);
    }
    log_records
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use serde_json::json;

    fn get_string_value(any_value: &Option<AnyValue>) -> Option<String> {
        match any_value {
            Some(AnyValue {
                value: Some(Value::StringValue(s)),
            }) => Some(s.clone()),
            _ => None,
        }
    }

    fn payload_log_body(payload: &str, payload_type: &str) -> String {
        let log = build_payload_log(payload, payload_type, "inv-1", None, None, None)
            .expect("payload log records are enabled by default");
        match log.record {
            serde_json::Value::String(s) => s,
            other => panic!("expected string record, got {other:?}"),
        }
    }

    #[test]
    fn build_payload_log_leaves_small_body_untouched() {
        let body = payload_log_body(r#"{"a":"b"}"#, "lambda_event");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["name"], "dash0_payload");
        assert_eq!(parsed["type"], "lambda_event");
        assert_eq!(parsed["message"], json!({"a": "b"}));
    }

    #[test]
    fn build_payload_log_caps_string_payload_body_at_log_body_limit() {
        // A plain-cut payload is embedded as a string, and every quote gains
        // a backslash when escaped, so a payload right at the limit renders
        // to a body well over it.
        let item = format!("\"{}\",", "x".repeat(30));
        let payload = format!("[{}", item.repeat(MAX_LOG_BODY_BYTES / item.len() + 1));
        assert!(serde_json::from_str::<serde_json::Value>(&payload).is_err());

        let body = payload_log_body(&payload, "lambda_event");

        assert!(
            body.len() <= MAX_LOG_BODY_BYTES,
            "body is {} bytes",
            body.len()
        );
        // Filled up to within one escaped character of the limit
        assert!(
            body.len() > MAX_LOG_BODY_BYTES - 6,
            "body is {} bytes",
            body.len()
        );
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let message = parsed["message"].as_str().unwrap();
        assert!(payload.starts_with(message));
        assert!(message.len() < payload.len());
    }

    #[test]
    fn build_payload_log_caps_json_payload_body_with_json_aware_truncation() {
        // Valid JSON just under the limit: the payload fits, the body with its
        // wrapper does not, so the longest string value gets replaced.
        let payload = format!(
            r#"{{"a":"{}","b":"{}"}}"#,
            "x".repeat(MAX_LOG_BODY_BYTES - 100),
            "y".repeat(30)
        );
        assert!(payload.len() <= MAX_LOG_BODY_BYTES);

        let body = payload_log_body(&payload, "lambda_return_value");

        assert!(
            body.len() <= MAX_LOG_BODY_BYTES,
            "body is {} bytes",
            body.len()
        );
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["message"]["a"], "[truncated]");
        assert_eq!(parsed["message"]["b"], "y".repeat(30));
    }

    #[test]
    fn cut_to_escaped_budget_counts_escaped_bytes_and_keeps_char_boundaries() {
        // `"` costs 2, a control char 6, a 3-byte char 3
        let s = "a\"\u{1}\u{d55c}b";
        assert_eq!(cut_to_escaped_budget(s, 0), "");
        assert_eq!(cut_to_escaped_budget(s, 2), "a");
        assert_eq!(cut_to_escaped_budget(s, 3), "a\"");
        assert_eq!(cut_to_escaped_budget(s, 8), "a\"");
        assert_eq!(cut_to_escaped_budget(s, 9), "a\"\u{1}");
        assert_eq!(cut_to_escaped_budget(s, 11), "a\"\u{1}");
        assert_eq!(cut_to_escaped_budget(s, 12), "a\"\u{1}\u{d55c}");
        assert_eq!(cut_to_escaped_budget(s, 13), s);
        assert_eq!(cut_to_escaped_budget(s, 100), s);
        for budget in 0..14 {
            let cut = cut_to_escaped_budget(s, budget);
            assert!(serde_json::to_string(&cut).unwrap().len() - 2 <= budget);
        }
    }

    #[test]
    fn test_map_logs_happy_path() {
        let logs = vec![TelemetryLog {
            time: "2023-10-26T12:00:00.000Z".to_string(),
            r#type: "function".to_string(),
            record: json!("Hello World"),
            invocation_id: Some("inv-123".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        // Verify Body
        assert_eq!(get_string_value(&log.body), Some("Hello World".to_string()));

        // Verify Timestamp (2023-10-26T12:00:00.000Z is 1698321600 seconds)
        assert_eq!(log.time_unix_nano, 1698321600000000000);

        // Verify Invocation ID Attribute
        assert_eq!(log.attributes.len(), 1);
        assert_eq!(log.attributes[0].key, "faas.invocation_id");
        assert_eq!(
            get_string_value(&log.attributes[0].value),
            Some("inv-123".to_string())
        );
    }

    #[test]
    fn test_map_logs_ignores_non_function_type() {
        let logs = vec![TelemetryLog {
            time: "2023-10-26T12:00:00.000Z".to_string(),
            r#type: "platform.start".to_string(),
            record: json!("Start"),
            invocation_id: Some("inv-123".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);
        assert!(result.is_empty());
    }

    #[test]
    fn test_map_logs_platform_logs_dropped_is_a_warning() {
        let logs = vec![TelemetryLog {
            time: "2026-11-27T19:59:39.786Z".to_string(),
            r#type: "platform.logsDropped".to_string(),
            record: json!({
                "reason": "Some logs were dropped because the downstream consumer is slower than the logs production rate",
                "droppedRecords": 1201,
                "droppedBytes": 1230848
            }),
            invocation_id: Some("inv-flood".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];
        assert_eq!(
            get_string_value(&log.body).unwrap(),
            "Lambda dropped 1201 log records (1230848 bytes): Some logs were dropped because the downstream consumer is slower than the logs production rate"
        );
        assert_eq!(log.severity_number, 13);
        assert_eq!(log.severity_text, "WARN");
        assert_eq!(
            get_string_value(&log.attributes[0].value),
            Some("inv-flood".to_string())
        );
    }

    #[test]
    fn test_map_logs_ignores_non_string_record() {
        let logs = vec![TelemetryLog {
            time: "2023-10-26T12:00:00.000Z".to_string(),
            r#type: "function".to_string(),
            record: json!({"foo": "bar"}), // Object instead of string
            invocation_id: Some("inv-123".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);
        assert!(result.is_empty());
    }

    #[test]
    fn test_map_logs_invalid_time_defaults_to_zero() {
        let logs = vec![TelemetryLog {
            time: "invalid-time".to_string(),
            r#type: "function".to_string(),
            record: json!("msg"),
            invocation_id: Some("inv-123".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].time_unix_nano, 0);
    }

    #[test]
    fn test_map_logs_without_invocation_id() {
        let logs = vec![TelemetryLog {
            time: "2023-10-26T12:00:00.000Z".to_string(),
            r#type: "function".to_string(),
            record: json!("msg"),
            invocation_id: None,
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);
        assert_eq!(result.len(), 1);
        assert!(result[0].attributes.is_empty());
    }

    #[test]
    fn test_map_logs_mixed_batch() {
        let logs = vec![
            TelemetryLog {
                time: "2023-10-26T12:00:00.000Z".to_string(),
                r#type: "function".to_string(),
                record: json!("Valid 1"),
                invocation_id: Some("1".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2023-10-26T12:00:01.000Z".to_string(),
                r#type: "platform.end".to_string(),
                record: json!("Ignored"),
                invocation_id: Some("2".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2023-10-26T12:00:02.000Z".to_string(),
                r#type: "function".to_string(),
                record: json!("Valid 2"),
                invocation_id: Some("3".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
        ];

        let result = map_logs_to_otlp(&logs);
        assert_eq!(result.len(), 2);
        assert_eq!(
            get_string_value(&result[0].body),
            Some("Valid 1".to_string())
        );
        assert_eq!(
            get_string_value(&result[1].body),
            Some("Valid 2".to_string())
        );
    }

    #[test]
    fn test_map_logs_with_trace_and_span_id_from_store() {
        use crate::state::invocation_entry;

        let invocation_id = "inv-with-trace";
        let trace_id_hex = "5b8eff129842a1b9c9283745a23f54b1";
        let span_id_hex = "023f54b19283745a";

        // Store the mapping
        invocation_entry::update(invocation_id, |entry| {
            entry.trace_id = Some(trace_id_hex.to_string());
            entry.root_span_id = Some(span_id_hex.to_string());
        });

        let logs = vec![TelemetryLog {
            time: "2023-10-26T12:00:00.000Z".to_string(),
            r#type: "function".to_string(),
            record: json!("Log with trace"),
            invocation_id: Some(invocation_id.to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        // Verify trace_id
        let expected_trace_id = hex::decode(trace_id_hex).unwrap();
        assert_eq!(log.trace_id, expected_trace_id);

        // Verify span_id
        let expected_span_id = hex::decode(span_id_hex).unwrap();
        assert_eq!(log.span_id, expected_span_id);
    }

    #[test]
    fn test_map_logs_platform_report_with_init_duration() {
        let logs = vec![TelemetryLog {
            time: "2025-12-07T12:09:10.254Z".to_string(),
            r#type: "platform.report".to_string(),
            record: json!({
                "requestId": "3b496829-c13e-47fa-83ef-a779f19adfc3",
                "metrics": {
                    "durationMs": 3729.809,
                    "billedDurationMs": 4747,
                    "memorySizeMB": 128,
                    "maxMemoryUsedMB": 94,
                    "initDurationMs": 1016.77
                }
            }),
            invocation_id: Some("inv-report-1".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        let body = get_string_value(&log.body).expect("body should be present");
        assert!(body.starts_with("REPORT RequestId: 3b496829-c13e-47fa-83ef-a779f19adfc3"));
        assert!(body.contains("Duration: 3729.81 ms"));
        assert!(body.contains("Billed Duration: 4747 ms"));
        assert!(body.contains("Memory Size: 128 MB"));
        assert!(body.contains("Max Memory Used: 94 MB"));
        assert!(body.contains("Init Duration: 1016.77 ms"));

        // Verify invocation_id attribute
        assert_eq!(log.attributes.len(), 1);
        assert_eq!(log.attributes[0].key, "faas.invocation_id");
        assert_eq!(
            get_string_value(&log.attributes[0].value),
            Some("inv-report-1".to_string())
        );
    }

    #[test]
    fn test_map_logs_platform_report_without_init_duration() {
        let logs = vec![TelemetryLog {
            time: "2025-12-07T12:09:10.254Z".to_string(),
            r#type: "platform.report".to_string(),
            record: json!({
                "requestId": "test-request-id",
                "metrics": {
                    "durationMs": 100.5,
                    "billedDurationMs": 101,
                    "memorySizeMB": 256,
                    "maxMemoryUsedMB": 128
                }
            }),
            invocation_id: Some("inv-report-2".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        let body = get_string_value(&log.body).expect("body should be present");
        assert!(body.starts_with("REPORT RequestId: test-request-id"));
        assert!(body.contains("Duration: 100.50 ms"));
        assert!(body.contains("Billed Duration: 101 ms"));
        assert!(body.contains("Memory Size: 256 MB"));
        assert!(body.contains("Max Memory Used: 128 MB"));
        assert!(
            !body.contains("Init Duration"),
            "should not contain Init Duration when not present"
        );
    }

    #[test]
    fn test_map_logs_platform_report_with_timeout_status() {
        let logs = vec![TelemetryLog {
            time: "2025-12-08T10:24:35.486Z".to_string(),
            r#type: "platform.report".to_string(),
            record: json!({
                "requestId": "eee48020-0cfd-4761-be0c-3eaa76fd0a31",
                "metrics": {
                    "durationMs": 10000.0,
                    "billedDurationMs": 11029,
                    "memorySizeMB": 128,
                    "maxMemoryUsedMB": 94,
                    "initDurationMs": 1028.322
                },
                "status": "timeout"
            }),
            invocation_id: Some("inv-timeout-1".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        let body = get_string_value(&log.body).expect("body should be present");
        assert!(body.starts_with("REPORT RequestId: eee48020-0cfd-4761-be0c-3eaa76fd0a31"));
        assert!(body.contains("Duration: 10000.00 ms"));
        assert!(body.contains("Billed Duration: 11029 ms"));
        assert!(body.contains("Memory Size: 128 MB"));
        assert!(body.contains("Max Memory Used: 94 MB"));
        assert!(body.contains("Init Duration: 1028.32 ms"));
        assert!(body.contains("Status: timeout"));

        // Verify invocation_id attribute
        assert_eq!(log.attributes.len(), 1);
        assert_eq!(log.attributes[0].key, "faas.invocation_id");
        assert_eq!(
            get_string_value(&log.attributes[0].value),
            Some("inv-timeout-1".to_string())
        );

        // Verify it has INFO severity (platform logs should have INFO severity)
        assert_eq!(log.severity_number, 9); // INFO
        assert_eq!(log.severity_text, "INFO");
    }

    #[test]
    fn test_map_logs_platform_report_with_success_status() {
        let logs = vec![TelemetryLog {
            time: "2025-12-08T10:24:35.486Z".to_string(),
            r#type: "platform.report".to_string(),
            record: json!({
                "requestId": "success-request-id",
                "metrics": {
                    "durationMs": 150.5,
                    "billedDurationMs": 151,
                    "memorySizeMB": 128,
                    "maxMemoryUsedMB": 64,
                    "initDurationMs": 100.0
                },
                "status": "success"
            }),
            invocation_id: Some("inv-success-1".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        let body = get_string_value(&log.body).expect("body should be present");
        assert!(body.starts_with("REPORT RequestId: success-request-id"));
        assert!(body.contains("Duration: 150.50 ms"));
        assert!(body.contains("Billed Duration: 151 ms"));
        assert!(body.contains("Memory Size: 128 MB"));
        assert!(body.contains("Max Memory Used: 64 MB"));
        assert!(body.contains("Init Duration: 100.00 ms"));
        // Status should NOT be included when it's "success"
        assert!(
            !body.contains("Status:"),
            "should not contain Status when status is success"
        );
    }

    #[test]
    fn test_map_logs_platform_report_with_error_status() {
        let logs = vec![TelemetryLog {
            time: "2025-12-08T10:24:35.486Z".to_string(),
            r#type: "platform.report".to_string(),
            record: json!({
                "requestId": "error-request-id",
                "metrics": {
                    "durationMs": 250.75,
                    "billedDurationMs": 251,
                    "memorySizeMB": 256,
                    "maxMemoryUsedMB": 128
                },
                "status": "error",
                "errorType": "Runtime.OutOfMemory"
            }),
            invocation_id: Some("inv-error-1".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        let body = get_string_value(&log.body).expect("body should be present");
        assert!(body.starts_with("REPORT RequestId: error-request-id"));
        assert!(body.contains("Duration: 250.75 ms"));
        assert!(body.contains("Billed Duration: 251 ms"));
        assert!(body.contains("Memory Size: 256 MB"));
        assert!(body.contains("Max Memory Used: 128 MB"));
        assert!(body.contains("Status: error"));
        assert!(body.contains("Error Type: Runtime.OutOfMemory"));
    }

    #[test]
    fn test_map_logs_mixed_function_and_platform_report() {
        let logs = vec![
            TelemetryLog {
                time: "2025-12-07T12:09:09.000Z".to_string(),
                r#type: "function".to_string(),
                record: json!("User log message"),
                invocation_id: Some("inv-123".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2025-12-07T12:09:10.254Z".to_string(),
                r#type: "platform.report".to_string(),
                record: json!({
                    "requestId": "inv-123",
                    "metrics": {
                        "durationMs": 1000.0,
                        "billedDurationMs": 1000,
                        "memorySizeMB": 512,
                        "maxMemoryUsedMB": 256,
                        "initDurationMs": 500.0
                    }
                }),
                invocation_id: Some("inv-123".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
        ];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 2);

        // First log should be the function log
        assert_eq!(
            get_string_value(&result[0].body),
            Some("User log message".to_string())
        );

        // Second log should be the REPORT
        let report_body = get_string_value(&result[1].body).expect("report body should be present");
        assert!(report_body.starts_with("REPORT RequestId: inv-123"));
        assert!(report_body.contains("Duration: 1000.00 ms"));
    }

    #[test]
    fn test_map_logs_platform_start() {
        let logs = vec![TelemetryLog {
            time: "2025-12-07T12:09:06.523Z".to_string(),
            r#type: "platform.start".to_string(),
            record: json!({
                "requestId": "3b496829-c13e-47fa-83ef-a779f19adfc3",
                "version": "$LATEST"
            }),
            invocation_id: Some("inv-start-1".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        let body = get_string_value(&log.body).expect("body should be present");
        assert_eq!(
            body,
            "START RequestId: 3b496829-c13e-47fa-83ef-a779f19adfc3 Version: $LATEST"
        );

        // Verify invocation_id attribute
        assert_eq!(log.attributes.len(), 1);
        assert_eq!(log.attributes[0].key, "faas.invocation_id");
        assert_eq!(
            get_string_value(&log.attributes[0].value),
            Some("inv-start-1".to_string())
        );
    }

    #[test]
    fn test_map_logs_platform_runtime_done() {
        let logs = vec![TelemetryLog {
            time: "2025-12-07T12:09:10.252Z".to_string(),
            r#type: "platform.runtimeDone".to_string(),
            record: json!({
                "requestId": "3b496829-c13e-47fa-83ef-a779f19adfc3",
                "status": "success",
                "spans": [{
                    "name": "responseLatency",
                    "start": "2025-12-07T12:09:06.523Z",
                    "durationMs": 3049.951
                }],
                "metrics": {
                    "durationMs": 3729.3,
                    "producedBytes": 53
                }
            }),
            invocation_id: Some("inv-end-1".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 1);
        let log = &result[0];

        let body = get_string_value(&log.body).expect("body should be present");
        assert_eq!(body, "END RequestId: 3b496829-c13e-47fa-83ef-a779f19adfc3");

        // Verify invocation_id attribute
        assert_eq!(log.attributes.len(), 1);
        assert_eq!(log.attributes[0].key, "faas.invocation_id");
        assert_eq!(
            get_string_value(&log.attributes[0].value),
            Some("inv-end-1".to_string())
        );
    }

    #[test]
    fn test_map_logs_complete_invocation_lifecycle() {
        let logs = vec![
            TelemetryLog {
                time: "2025-12-07T12:09:06.523Z".to_string(),
                r#type: "platform.start".to_string(),
                record: json!({
                    "requestId": "test-lifecycle",
                    "version": "$LATEST"
                }),
                invocation_id: Some("test-lifecycle".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2025-12-07T12:09:07.000Z".to_string(),
                r#type: "function".to_string(),
                record: json!("Processing request..."),
                invocation_id: Some("test-lifecycle".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2025-12-07T12:09:10.252Z".to_string(),
                r#type: "platform.runtimeDone".to_string(),
                record: json!({
                    "requestId": "test-lifecycle",
                    "status": "success"
                }),
                invocation_id: Some("test-lifecycle".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2025-12-07T12:09:10.254Z".to_string(),
                r#type: "platform.report".to_string(),
                record: json!({
                    "requestId": "test-lifecycle",
                    "metrics": {
                        "durationMs": 3729.809,
                        "billedDurationMs": 4747,
                        "memorySizeMB": 128,
                        "maxMemoryUsedMB": 94
                    }
                }),
                invocation_id: Some("test-lifecycle".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
        ];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 4);

        // Verify START
        let start_body = get_string_value(&result[0].body).expect("start body should be present");
        assert!(start_body.starts_with("START RequestId: test-lifecycle"));

        // Verify function log
        assert_eq!(
            get_string_value(&result[1].body),
            Some("Processing request...".to_string())
        );

        // Verify END
        let end_body = get_string_value(&result[2].body).expect("end body should be present");
        assert_eq!(end_body, "END RequestId: test-lifecycle");

        // Verify REPORT
        let report_body = get_string_value(&result[3].body).expect("report body should be present");
        assert!(report_body.starts_with("REPORT RequestId: test-lifecycle"));
    }

    #[test]
    fn test_platform_logs_have_info_severity() {
        let logs = vec![
            TelemetryLog {
                time: "2025-12-07T12:09:06.523Z".to_string(),
                r#type: "platform.start".to_string(),
                record: json!({
                    "requestId": "test-severity",
                    "version": "$LATEST"
                }),
                invocation_id: Some("test-severity".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2025-12-07T12:09:07.000Z".to_string(),
                r#type: "function".to_string(),
                record: json!("User log"),
                invocation_id: Some("test-severity".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2025-12-07T12:09:10.252Z".to_string(),
                r#type: "platform.runtimeDone".to_string(),
                record: json!({
                    "requestId": "test-severity",
                    "status": "success"
                }),
                invocation_id: Some("test-severity".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
            TelemetryLog {
                time: "2025-12-07T12:09:10.254Z".to_string(),
                r#type: "platform.report".to_string(),
                record: json!({
                    "requestId": "test-severity",
                    "metrics": {
                        "durationMs": 100.0,
                        "billedDurationMs": 100,
                        "memorySizeMB": 128,
                        "maxMemoryUsedMB": 64
                    }
                }),
                invocation_id: Some("test-severity".to_string()),
                trace_id: None,
                span_id: None,
                custom_attributes: vec![],
            },
        ];

        let result = map_logs_to_otlp(&logs);

        assert_eq!(result.len(), 4);

        // Verify START has INFO severity
        assert_eq!(result[0].severity_number, 9); // INFO
        assert_eq!(result[0].severity_text, "INFO");

        // Verify function log has unset severity when no severity pattern found
        assert_eq!(result[1].severity_number, 0); // UNSPECIFIED
        assert_eq!(result[1].severity_text, "");

        // Verify END has INFO severity
        assert_eq!(result[2].severity_number, 9); // INFO
        assert_eq!(result[2].severity_text, "INFO");

        // Verify REPORT has INFO severity
        assert_eq!(result[3].severity_number, 9); // INFO
        assert_eq!(result[3].severity_text, "INFO");
    }

    #[test]
    fn test_parse_node_lambda_log_message() {
        assert_eq!(
            parse_node_lambda_log_message(
                "2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tINFO\tresponse.statusCode: 201"
            ),
            Some(("INFO", "response.statusCode: 201"))
        );
        assert_eq!(
            parse_node_lambda_log_message(
                "2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tERROR\tsomething went wrong"
            ),
            Some(("ERROR", "something went wrong"))
        );
        assert_eq!(
            parse_node_lambda_log_message(
                "2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tWARN\tlow memory"
            ),
            Some(("WARN", "low memory"))
        );
        assert_eq!(
            parse_node_lambda_log_message(
                "2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tDEBUG\tverbose output"
            ),
            Some(("DEBUG", "verbose output"))
        );
        // JSON body with trailing newline is preserved as-is in the body
        assert_eq!(
            parse_node_lambda_log_message(
                "2026-05-27T19:59:22.469Z\t07c660f0-ea0a-4b1c-bfcf-49fa39e154ca\tINFO\t{\"hello\":\"ok\"}\n"
            ),
            Some(("INFO", "{\"hello\":\"ok\"}\n"))
        );
        // No tabs, can't parse
        assert_eq!(parse_node_lambda_log_message("Hello World"), None);
        // Only one tab
        assert_eq!(parse_node_lambda_log_message("a\tb"), None);
        // Three parts but no body
        assert_eq!(
            parse_node_lambda_log_message(
                "2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tINFO"
            ),
            None
        );
        // Invalid timestamp format
        assert_eq!(
            parse_node_lambda_log_message(
                "not-a-timestamp\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tINFO\tmsg"
            ),
            None
        );
        // Init phase: no request yet, nodejs24.x writes `-`, earlier runtimes `undefined`
        assert_eq!(
            parse_node_lambda_log_message(
                "2026-11-19T08:12:01.123Z\t-\tERROR\t{\"msg\":\"config missing\"}\n"
            ),
            Some(("ERROR", "{\"msg\":\"config missing\"}\n"))
        );
        assert_eq!(
            parse_node_lambda_log_message("2026-11-19T08:12:01.123Z\tundefined\tWARN\tmsg"),
            Some(("WARN", "msg"))
        );
        // Invalid request ID format
        assert_eq!(
            parse_node_lambda_log_message("2026-03-02T11:53:38.040Z\tnot-a-uuid\tINFO\tmsg"),
            None
        );
        assert_eq!(
            parse_node_lambda_log_message("2026-03-02T11:53:38.040Z\t--\tINFO\tmsg"),
            None
        );
        // Uppercase hex in request ID should not match
        assert_eq!(
            parse_node_lambda_log_message(
                "2026-03-02T11:53:38.040Z\tF0AE1BC7-AE4B-4317-ABF9-3A562E3127EF\tINFO\tmsg"
            ),
            None
        );
    }

    #[test]
    fn test_parse_python_lambda_log_message() {
        assert_eq!(
            parse_python_lambda_log_message(
                "[INFO]\t2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tresponse.statusCode: 201"
            ),
            Some(("INFO", "response.statusCode: 201"))
        );
        assert_eq!(
            parse_python_lambda_log_message(
                "[ERROR]\t2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tsomething went wrong"
            ),
            Some(("ERROR", "something went wrong"))
        );
        assert_eq!(
            parse_python_lambda_log_message(
                "[WARNING]\t2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tlow memory"
            ),
            Some(("WARNING", "low memory"))
        );
        assert_eq!(
            parse_python_lambda_log_message(
                "[DEBUG]\t2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tverbose output"
            ),
            Some(("DEBUG", "verbose output"))
        );
        // JSON body with trailing newline is preserved as-is in the body
        assert_eq!(
            parse_python_lambda_log_message(
                "[INFO]\t2026-05-27T19:59:22.469Z\t07c660f0-ea0a-4b1c-bfcf-49fa39e154ca\t{\"hello\":\"ok\"}\n"
            ),
            Some(("INFO", "{\"hello\":\"ok\"}\n"))
        );
        // No tabs, can't parse
        assert_eq!(parse_python_lambda_log_message("Hello World"), None);
        // Only one tab
        assert_eq!(parse_python_lambda_log_message("[INFO]\tb"), None);
        // Three parts but no body
        assert_eq!(
            parse_python_lambda_log_message(
                "[INFO]\t2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef"
            ),
            None
        );
        // Level missing brackets
        assert_eq!(
            parse_python_lambda_log_message(
                "INFO\t2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tmsg"
            ),
            None
        );
        // Invalid timestamp format
        assert_eq!(
            parse_python_lambda_log_message(
                "[INFO]\tnot-a-timestamp\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tmsg"
            ),
            None
        );
        // Init phase: no request yet, the runtime leaves the request id empty
        assert_eq!(
            parse_python_lambda_log_message(
                "[ERROR]\t2026-12-07T11:16:19.631Z\t\tmodule-scope error"
            ),
            Some(("ERROR", "module-scope error"))
        );
        // Invalid request ID format
        assert_eq!(
            parse_python_lambda_log_message("[INFO]\t2026-03-02T11:53:38.040Z\t-\tmsg"),
            None
        );
        assert_eq!(
            parse_python_lambda_log_message("[INFO]\t2026-03-02T11:53:38.040Z\tnot-a-uuid\tmsg"),
            None
        );
    }

    #[test]
    fn test_function_log_with_python_severity_parsed() {
        let logs = vec![TelemetryLog {
            time: "2026-03-02T11:53:38.040Z".to_string(),
            r#type: "function".to_string(),
            record: json!("[ERROR]\t2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tsomething failed"),
            invocation_id: Some("inv-sev-3".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].severity_number, 17); // ERROR
        assert_eq!(result[0].severity_text, "ERROR");
        let body = result[0]
            .body
            .as_ref()
            .and_then(|v| v.value.as_ref())
            .and_then(|v| match v {
                opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(s) => {
                    Some(s.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(body, "something failed");
    }

    #[test]
    fn test_severity_text_to_number_mapping() {
        assert_eq!(severity_text_to_number("TRACE"), 1);
        assert_eq!(severity_text_to_number("DEBUG"), 5);
        assert_eq!(severity_text_to_number("INFO"), 9);
        assert_eq!(severity_text_to_number("WARN"), 13);
        assert_eq!(severity_text_to_number("WARNING"), 13);
        assert_eq!(severity_text_to_number("ERROR"), 17);
        assert_eq!(severity_text_to_number("FATAL"), 21);
        assert_eq!(severity_text_to_number("CRITICAL"), 21);
        // Unrecognized severity text maps to UNSPECIFIED
        assert_eq!(severity_text_to_number("UNKNOWN"), 0);
    }

    #[test]
    fn test_function_log_with_node_severity_parsed() {
        let logs = vec![TelemetryLog {
            time: "2026-03-02T11:53:38.040Z".to_string(),
            r#type: "function".to_string(),
            record: json!("2026-03-02T11:53:38.040Z\tf0ae1bc7-ae4b-4317-abf9-3a562e3127ef\tERROR\tsomething failed"),
            invocation_id: Some("inv-sev-1".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].severity_number, 17); // ERROR
        assert_eq!(result[0].severity_text, "ERROR");
        // Body should be just the message, with timestamp/request-id/severity stripped.
        let body = result[0]
            .body
            .as_ref()
            .and_then(|v| v.value.as_ref())
            .and_then(|v| match v {
                opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(s) => {
                    Some(s.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(body, "something failed");
    }

    #[test]
    fn test_dash0_payload_log_has_info_severity() {
        // dash0_payload logs (built via build_payload_log) are synthetic entries the
        // extension generates itself; they never carry a Lambda-runtime severity
        // prefix, but they should still be reported as INFO rather than unset.
        let logs = vec![TelemetryLog {
            time: "2026-03-02T11:53:38.040Z".to_string(),
            r#type: "function".to_string(),
            record: json!(serde_json::json!({
                "name": "dash0_payload",
                "type": "lambda_event",
                "message": {"foo": "bar"},
            })
            .to_string()),
            invocation_id: Some("inv-payload".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![(
                crate::otlp::attributes::DASH0_FAAS_PAYLOAD_TYPE.to_string(),
                "lambda_event".to_string(),
            )],
        }];

        let result = map_logs_to_otlp(&logs);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].severity_number, 9); // INFO
        assert_eq!(result[0].severity_text, "INFO");
    }

    #[test]
    fn test_function_log_without_node_pattern_leaves_severity_unset() {
        let logs = vec![TelemetryLog {
            time: "2026-03-02T11:53:38.040Z".to_string(),
            r#type: "function".to_string(),
            record: json!("just a plain log message"),
            invocation_id: Some("inv-sev-2".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];

        let result = map_logs_to_otlp(&logs);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].severity_number, 0); // UNSPECIFIED
        assert_eq!(result[0].severity_text, "");
        // No Node prefix → body is unchanged.
        let body = result[0]
            .body
            .as_ref()
            .and_then(|v| v.value.as_ref())
            .and_then(|v| match v {
                opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(s) => {
                    Some(s.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(body, "just a plain log message");
    }

    /// Runs a single "function" log body through `map_logs_to_otlp` and returns the
    /// resulting (severity_number, severity_text).
    fn severity_for_body(body: &str) -> (i32, String) {
        let logs = vec![TelemetryLog {
            time: "2026-03-02T11:53:38.040Z".to_string(),
            r#type: "function".to_string(),
            record: json!(body),
            invocation_id: Some("inv-table".to_string()),
            trace_id: None,
            span_id: None,
            custom_attributes: vec![],
        }];
        let result = map_logs_to_otlp(&logs);
        assert_eq!(result.len(), 1);
        (result[0].severity_number, result[0].severity_text.clone())
    }

    const KNOWN_LEVELS: &[(&str, i32)] = &[
        ("TRACE", 1),
        ("DEBUG", 5),
        ("INFO", 9),
        ("WARN", 13),
        ("WARNING", 13),
        ("ERROR", 17),
        ("FATAL", 21),
        ("CRITICAL", 21),
    ];

    #[test]
    fn test_node_severity_levels_table() {
        let uuid = "f0ae1bc7-ae4b-4317-abf9-3a562e3127ef";
        let ts = "2026-03-02T11:53:38.040Z";
        for (level, expected_number) in KNOWN_LEVELS {
            let body = format!("{ts}\t{uuid}\t{level}\tmessage body");
            let (num, text) = severity_for_body(&body);
            assert_eq!(num, *expected_number, "level {level}");
            assert_eq!(text, *level, "level {level}");
        }
    }

    #[test]
    fn test_python_severity_levels_table() {
        let uuid = "f0ae1bc7-ae4b-4317-abf9-3a562e3127ef";
        let ts = "2026-03-02T11:53:38.040Z";
        for (level, expected_number) in KNOWN_LEVELS {
            let body = format!("[{level}]\t{ts}\t{uuid}\tmessage body");
            let (num, text) = severity_for_body(&body);
            assert_eq!(num, *expected_number, "level {level}");
            assert_eq!(text, *level, "level {level}");
        }
    }

    #[test]
    fn test_unrecognized_severity_token_maps_to_unspecified_number() {
        // The Node/Python prefix patterns will happily capture a token in the
        // severity slot even if it isn't one of the canonical OTel levels (e.g. a
        // custom log-level name). severity_text should reflect what was parsed, but
        // severity_number must not guess a level for text it doesn't recognize.
        let uuid = "f0ae1bc7-ae4b-4317-abf9-3a562e3127ef";
        let ts = "2026-03-02T11:53:38.040Z";
        let body = format!("{ts}\t{uuid}\tNOTICE\tsomething happened");
        let (num, text) = severity_for_body(&body);
        assert_eq!(num, 0); // UNSPECIFIED
        assert_eq!(text, "NOTICE");
    }

    #[test]
    fn test_arbitrary_unparseable_payloads_leave_severity_unset() {
        let uuid = "f0ae1bc7-ae4b-4317-abf9-3a562e3127ef";
        let ts = "2026-03-02T11:53:38.040Z";
        let cases: Vec<String> = vec![
            String::new(),
            "just a plain message with no structure".to_string(),
            r#"{"jsonLog": true, "value": "parsed"}"#.to_string(),
            format!("{ts}\t{uuid}\tmessage missing the severity field"), // only 3 fields
            format!("not-a-timestamp\t{uuid}\tINFO\tmessage"),
            format!("{ts}\tnot-a-uuid\tINFO\tmessage"),
            format!("[INFO]\tnot-a-timestamp\t{uuid}\tmessage"),
            format!("[INFO]\t{ts}\tnot-a-uuid\tmessage"),
            "🚀 unicode log message with no structure 日本語".to_string(),
            "a".repeat(200_000), // large unstructured payload
        ];
        for body in cases {
            let (num, text) = severity_for_body(&body);
            let preview: String = body.chars().take(60).collect();
            assert_eq!(num, 0, "body: {preview}");
            assert_eq!(text, "", "body: {preview}");
        }
    }

    #[test]
    fn test_severity_parsing_at_various_payload_sizes() {
        let uuid = "f0ae1bc7-ae4b-4317-abf9-3a562e3127ef";
        let ts = "2026-03-02T11:53:38.040Z";
        for size in [0usize, 1, 100, 10_000, 500_000] {
            let message = "x".repeat(size);
            let body = format!("{ts}\t{uuid}\tERROR\t{message}");
            let (num, text) = severity_for_body(&body);
            assert_eq!(num, 17, "size {size}");
            assert_eq!(text, "ERROR", "size {size}");
        }
    }
}
