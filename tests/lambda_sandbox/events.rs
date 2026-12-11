//! What Lambda sends: invocations and Telemetry API records.
//!
//! Field names follow the AWS docs for the Extensions API and the
//! Telemetry API schema 2022-07-01, so each test states its inputs exactly.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};

/// A moment on Lambda's clock, as Telemetry records carry it (millisecond
/// precision). Tests take [`LambdaTime::now`] when an invocation starts and add
/// offsets, so the times sit where real Lambda puts them: next to the
/// extension's own clock, which it reads for some spans.
#[derive(Clone, Copy, Debug)]
pub struct LambdaTime(DateTime<Utc>);

impl LambdaTime {
    pub fn now() -> Self {
        Self(DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap())
    }

    pub fn plus_ms(self, ms: i64) -> Self {
        Self(self.0 + chrono::Duration::milliseconds(ms))
    }

    pub fn unix_nanos(self) -> u64 {
        self.0.timestamp_nanos_opt().unwrap() as u64
    }

    fn rfc3339(self) -> String {
        self.0.to_rfc3339_opts(SecondsFormat::Millis, true)
    }
}

pub const FUNCTION_NAME: &str = "test-function";
pub const FUNCTION_ARN: &str = "arn:aws:lambda:eu-central-1:123456789012:function:test-function";

/// One invocation, as Lambda hands it to the extension (INVOKE event) and to
/// the runtime (`/runtime/invocation/next` response).
#[derive(Clone, Debug)]
pub struct Invocation {
    pub request_id: String,
    pub payload: String,
    pub trace_header: Option<String>,
}

impl Invocation {
    pub fn new(request_id: &str) -> Self {
        Self {
            request_id: request_id.to_string(),
            payload: r#"{"hello":"world"}"#.to_string(),
            trace_header: None,
        }
    }

    /// Sets the `X-Amzn-Trace-Id` value Lambda passes on, such as
    /// `Root=1-...;Parent=...;Sampled=1`.
    pub fn with_trace_header(mut self, header: &str) -> Self {
        self.trace_header = Some(header.to_string());
        self
    }

    pub(crate) fn deadline_ms(&self) -> u64 {
        // Far enough in the future that nothing in a test times out.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        now + 60_000
    }

    pub(crate) fn invoke_event(&self) -> Value {
        let mut event = json!({
            "eventType": "INVOKE",
            "deadlineMs": self.deadline_ms(),
            "requestId": self.request_id,
            "invokedFunctionArn": FUNCTION_ARN,
        });
        if let Some(header) = &self.trace_header {
            event["tracing"] = json!({ "type": "X-Amzn-Trace-Id", "value": header });
        }
        event
    }
}

pub(crate) fn shutdown_event(reason: &str) -> Value {
    json!({ "eventType": "SHUTDOWN", "shutdownReason": reason, "deadlineMs": 0 })
}

/// `platform.start`: Lambda started the invocation at `time`.
pub fn platform_start(request_id: &str, time: LambdaTime) -> Value {
    json!({
        "time": time.rfc3339(),
        "type": "platform.start",
        "record": { "requestId": request_id, "version": "$LATEST" }
    })
}

/// `platform.runtimeDone` for a runtime that answered `/response` in time.
pub fn runtime_done_success(request_id: &str, time: LambdaTime, duration_ms: f64) -> Value {
    json!({
        "time": time.rfc3339(),
        "type": "platform.runtimeDone",
        "record": {
            "requestId": request_id,
            "status": "success",
            "metrics": { "durationMs": duration_ms, "producedBytes": 18 }
        }
    })
}

/// `platform.runtimeDone` for an invocation that ended without a response,
/// such as a crash (`Runtime.ExitError`).
pub fn runtime_done_error(request_id: &str, time: LambdaTime, error_type: &str) -> Value {
    json!({
        "time": time.rfc3339(),
        "type": "platform.runtimeDone",
        "record": {
            "requestId": request_id,
            "status": "error",
            "errorType": error_type,
            "metrics": { "durationMs": 0.0, "producedBytes": 0 }
        }
    })
}

/// `platform.runtimeDone` for an invocation that ran into its timeout.
pub fn runtime_done_timeout(request_id: &str, time: LambdaTime, duration_ms: f64) -> Value {
    json!({
        "time": time.rfc3339(),
        "type": "platform.runtimeDone",
        "record": {
            "requestId": request_id,
            "status": "timeout",
            "metrics": { "durationMs": duration_ms, "producedBytes": 0 }
        }
    })
}

/// The numbers Lambda prints in the REPORT line.
pub struct ReportMetrics {
    pub duration_ms: f64,
    pub billed_duration_ms: f64,
    pub memory_size_mb: u64,
    pub max_memory_used_mb: u64,
}

/// `platform.report`: Lambda's final numbers for the invocation.
pub fn platform_report(request_id: &str, time: LambdaTime, metrics: ReportMetrics) -> Value {
    json!({
        "time": time.rfc3339(),
        "type": "platform.report",
        "record": {
            "requestId": request_id,
            "status": "success",
            "metrics": {
                "durationMs": metrics.duration_ms,
                "billedDurationMs": metrics.billed_duration_ms,
                "memorySizeMB": metrics.memory_size_mb,
                "maxMemoryUsedMB": metrics.max_memory_used_mb
            }
        }
    })
}

/// A line the function printed to stdout.
pub fn function_log(time: LambdaTime, line: &str) -> Value {
    json!({ "time": time.rfc3339(), "type": "function", "record": line })
}
