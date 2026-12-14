//! A simulated Lambda sandbox for black-box tests of the extension binary.
//!
//! [`LambdaSandbox::start`] runs the real binary as a child process, wired to
//! three fakes it cannot tell apart from Lambda:
//!
//! - [`FakeLambda`]: the Extensions API, the Telemetry API and the runtime API.
//!   The test decides every event and every Telemetry record.
//! - [`FakeFunction`]: the function's runtime, calling the extension's proxy.
//! - [`FakeDash0`]: the OTLP endpoint; it records everything the extension exports.
//!
//! Tests wait on the extension's next `/event/next` call, the signal Lambda
//! itself uses to freeze the sandbox, instead of fixed sleeps. Like Lambda, the
//! fake holds Telemetry batches for the buffering window the extension
//! subscribed with.
#![allow(dead_code)]

pub mod events;
pub mod extension;
pub mod fake_dash0;
pub mod fake_lambda;
pub mod function;
pub mod http;

use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::trace::v1::status::StatusCode;
use opentelemetry_proto::tonic::trace::v1::Span;

pub use events::*;
pub use extension::Extension;
pub use fake_dash0::FakeDash0;
pub use fake_lambda::FakeLambda;
pub use function::FakeFunction;
pub use http::free_port;

/// Which behavior of the extension a test runs against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Today's behavior.
    Default,
    /// The behavior behind `DASH0_NEXT=true`.
    Next,
}

pub struct LambdaSandbox {
    pub lambda: FakeLambda,
    pub function: FakeFunction,
    pub dash0: FakeDash0,
    pub extension: Extension,
}

impl LambdaSandbox {
    /// Starts the extension in `mode` and waits until it registered.
    pub async fn start(mode: Mode) -> Self {
        Self::start_with_env(mode, &[]).await
    }

    /// Starts the extension in `mode` with extra environment variables, such
    /// as `("AWS_LAMBDA_EXEC_WRAPPER", "/opt/dash0_wrapper")`.
    pub async fn start_with_env(mode: Mode, env: &[(&str, &str)]) -> Self {
        let mut env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if mode == Mode::Next {
            env.push(("DASH0_NEXT".to_string(), "true".to_string()));
        }
        let dash0 = FakeDash0::start().await;
        let lambda = FakeLambda::start().await;
        let extension = Extension::start(&lambda, &dash0, &env);
        lambda.wait_for_extension_to_register().await;
        let function = FakeFunction::new(extension.port);
        Self {
            lambda,
            function,
            dash0,
            extension,
        }
    }
}

// ----- Small readers for exported spans -----

pub fn hex_id(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

pub fn attribute(attributes: &[KeyValue], key: &str) -> Option<String> {
    let value = attributes.iter().find(|kv| kv.key == key)?.value.as_ref()?;
    match value.value.as_ref()? {
        Value::StringValue(s) => Some(s.clone()),
        Value::IntValue(i) => Some(i.to_string()),
        Value::DoubleValue(d) => Some(d.to_string()),
        Value::BoolValue(b) => Some(b.to_string()),
        other => Some(format!("{other:?}")),
    }
}

pub fn is_error(span: &Span) -> bool {
    span.status.as_ref().map(|s| s.code) == Some(StatusCode::Error as i32)
}

/// The `exception.type` of each exception event on the span.
pub fn exception_types(span: &Span) -> Vec<String> {
    span.events
        .iter()
        .filter(|e| e.name == "exception")
        .filter_map(|e| attribute(&e.attributes, "exception.type"))
        .collect()
}

/// Asserts a span timestamp is the moment `time`. The extension computes
/// timestamps from f64 milliseconds, so it may be a few hundred nanoseconds
/// off; anything below a microsecond counts as the same moment.
#[track_caller]
pub fn assert_same_instant(actual_nanos: u64, time: LambdaTime) {
    let expected = time.unix_nanos();
    assert!(
        actual_nanos.abs_diff(expected) < 1_000,
        "timestamp {actual_nanos} is not {time:?} ({expected})"
    );
}
