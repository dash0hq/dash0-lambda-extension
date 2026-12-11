//! Drives the real extension binary through whole Lambda invocations and
//! checks what it exports. See `tests/lambda_sandbox/mod.rs` for how the fakes work.
//!
//! Expected values come from the inputs each test sends, never from running
//! the extension: Lambda's times and REPORT numbers are chosen here, so the
//! spans and metrics they turn into are known in advance. Times are offsets
//! from the moment an invocation starts (`LambdaTime::now()`), as on Lambda.

mod lambda_sandbox;

use lambda_sandbox::*;
use opentelemetry_proto::tonic::trace::v1::span::SpanKind;

/// An X-Ray header with a sampled parent, as Lambda passes it on.
const TRACE_HEADER: &str =
    "Root=1-675d6f2a-3a1b2c3d4e5f60718293a4b5;Parent=53995c3f42cd8ad8;Sampled=1";
/// The same trace and parent in OpenTelemetry form.
const TRACE_ID: &str = "675d6f2a3a1b2c3d4e5f60718293a4b5";
const PARENT_SPAN_ID: &str = "53995c3f42cd8ad8";

#[tokio::test]
async fn registers_and_subscribes_to_platform_and_function_telemetry() {
    // Arrange + Act: starting the sandbox runs the extension's init phase.
    let sandbox = LambdaSandbox::start().await;

    // Assert
    let registrations = sandbox.lambda.registrations();
    assert_eq!(registrations.len(), 1);
    assert_eq!(
        registrations[0].header("lambda-extension-name"),
        Some("dash0")
    );

    let subscriptions = sandbox.lambda.telemetry_subscriptions();
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(
        subscriptions[0].header("lambda-extension-identifier"),
        Some("test-extension-id"),
        "the subscription must use the identifier Lambda returned at registration"
    );
    let subscription: serde_json::Value = serde_json::from_slice(&subscriptions[0].body).unwrap();
    assert_eq!(
        subscription["types"],
        serde_json::json!(["platform", "function"])
    );
    assert_eq!(subscription["buffering"]["timeoutMs"], 50);
}

#[tokio::test]
async fn successful_invocation_exports_a_root_span_timed_by_lambda() {
    // Arrange
    let sandbox = LambdaSandbox::start().await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act
    let started = LambdaTime::now();
    let done = started.plus_ms(250);
    sandbox.lambda.invoke(&invocation);
    let event = sandbox.function.next().await;
    sandbox
        .function
        .respond(&event.request_id, r#"{"ok":true}"#)
        .await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_success("req-1", done, 250.0),
        ])
        .await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    let root = sandbox.dash0.span_named(FUNCTION_NAME);
    assert_eq!(root.kind, SpanKind::Server as i32);
    assert_eq!(
        hex_id(&root.trace_id),
        TRACE_ID,
        "trace comes from the X-Ray Root"
    );
    assert_eq!(
        hex_id(&root.parent_span_id),
        PARENT_SPAN_ID,
        "parent comes from the X-Ray Parent"
    );
    assert_same_instant(root.start_time_unix_nano, started);
    assert_same_instant(root.end_time_unix_nano, done);
    assert!(!is_error(&root));

    let handler = sandbox.dash0.span_named("handler");
    assert_eq!(handler.trace_id, root.trace_id);
    assert_eq!(handler.parent_span_id, root.span_id);
}

#[tokio::test]
async fn report_values_become_faas_metrics() {
    // Arrange
    let sandbox = LambdaSandbox::start().await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_success("req-1", started.plus_ms(120), 120.0),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    // Lambda sends REPORT after the extension finished the invocation.
    sandbox
        .lambda
        .send_telemetry(vec![platform_report(
            "req-1",
            started.plus_ms(130),
            ReportMetrics {
                duration_ms: 123.0,
                billed_duration_ms: 124.0,
                memory_size_mb: 512,
                max_memory_used_mb: 87,
            },
        )])
        .await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert: OpenTelemetry units, seconds and bytes.
    let dash0 = &sandbox.dash0;
    assert_eq!(dash0.histogram_value("faas.invoke_duration"), 0.123);
    assert_eq!(dash0.histogram_value("dash0.faas.billed_duration"), 0.124);
    assert_eq!(
        dash0.histogram_value("faas.mem_usage"),
        87.0 * 1024.0 * 1024.0
    );
    assert!(
        dash0
            .metrics()
            .iter()
            .all(|m| m.name != "faas.init_duration"),
        "a warm invocation has no init duration"
    );
}

#[tokio::test]
async fn late_report_is_attributed_to_its_own_invocation() {
    // Arrange: Lambda delivers the REPORT of one invocation during the next
    // one, and does not promise the order of records across batches. The
    // extension must go by each record's requestId, not by what started last.
    let sandbox = LambdaSandbox::start().await;
    let first = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let second = Invocation::new("req-2").with_trace_header(TRACE_HEADER);
    let memory = |max_memory_used_mb| ReportMetrics {
        duration_ms: 100.0,
        billed_duration_ms: 100.0,
        memory_size_mb: 512,
        max_memory_used_mb,
    };

    // Act
    let first_started = LambdaTime::now();
    let first_done = first_started.plus_ms(100);
    sandbox.lambda.invoke(&first);
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", first_started),
            runtime_done_success("req-1", first_done, 100.0),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;

    let second_started = LambdaTime::now();
    let second_done = second_started.plus_ms(100);
    sandbox.lambda.invoke(&second);
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![platform_start("req-2", second_started)])
        .await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_report("req-1", first_done.plus_ms(10), memory(87)),
            runtime_done_success("req-2", second_done, 100.0),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox
        .lambda
        .send_telemetry(vec![platform_report(
            "req-2",
            second_done.plus_ms(10),
            memory(50),
        )])
        .await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert: each memory value ends at its own invocation's runtimeDone.
    let mib = 1024.0 * 1024.0;
    let points = sandbox.dash0.histogram_points("faas.mem_usage");
    assert_eq!(
        points.len(),
        2,
        "one memory value per invocation: {points:?}"
    );
    assert_same_instant(points[0].0, first_done);
    assert_eq!(points[0].1, 87.0 * mib);
    assert_same_instant(points[1].0, second_done);
    assert_eq!(points[1].1, 50.0 * mib);
}

#[tokio::test]
async fn handler_error_is_forwarded_unchanged_to_lambda() {
    // Arrange
    let sandbox = LambdaSandbox::start().await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let error_body = r#"{"errorMessage":"boom","errorType":"KeyError"}"#;

    // Act
    sandbox.lambda.invoke(&invocation);
    let event = sandbox.function.next().await;
    let answer = sandbox
        .function
        .report_error(&event.request_id, "KeyError", error_body)
        .await;

    // Assert: Lambda got the error exactly as the runtime sent it,
    // and the runtime got Lambda's answer.
    assert_eq!(answer.status, 202);
    let forwarded = sandbox.lambda.requests_from_runtime();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(
        forwarded[0].path,
        "/2018-06-01/runtime/invocation/req-1/error"
    );
    assert_eq!(
        forwarded[0].header("lambda-runtime-function-error-type"),
        Some("KeyError")
    );
    assert_eq!(forwarded[0].body_text(), error_body);
}

#[tokio::test]
#[ignore = "known bug: without the wrapper, a handler error exports two handler spans; \
            the second reuses the root span's ID and is its own parent"]
async fn handler_error_exports_one_handler_span_with_the_error() {
    // Arrange
    let sandbox = LambdaSandbox::start().await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    let event = sandbox.function.next().await;
    sandbox
        .function
        .report_error(&event.request_id, "KeyError", r#"{"errorType":"KeyError"}"#)
        .await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_error("req-1", started.plus_ms(40), "KeyError"),
        ])
        .await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    let root = sandbox.dash0.span_named(FUNCTION_NAME);
    let handler = sandbox.dash0.span_named("handler");
    assert!(is_error(&handler));
    assert_eq!(exception_types(&handler), vec!["KeyError"]);
    assert_eq!(handler.parent_span_id, root.span_id);
    assert_ne!(handler.span_id, root.span_id);
}

#[tokio::test]
async fn crash_without_a_response_exports_the_error_type_lambda_reported() {
    // Arrange
    let sandbox = LambdaSandbox::start().await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act: the runtime takes the event and dies before it answers.
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    sandbox.function.next().await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_error("req-1", started.plus_ms(300), "Runtime.ExitError"),
        ])
        .await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    assert!(sandbox.lambda.requests_from_runtime().is_empty());
    let handler = sandbox.dash0.span_named("handler");
    assert!(is_error(&handler));
    assert_eq!(exception_types(&handler), vec!["Runtime.ExitError"]);
    let root = sandbox.dash0.span_named(FUNCTION_NAME);
    assert_eq!(handler.parent_span_id, root.span_id);
}

#[tokio::test]
async fn wrapper_without_an_sdk_gets_one_handler_span_per_invocation_and_one_warning() {
    // Arrange: the wrapper is set, but no OpenTelemetry SDK ever sends spans.
    let sandbox =
        LambdaSandbox::start_with_env(&[("AWS_LAMBDA_EXEC_WRAPPER", "/opt/dash0_wrapper")]).await;
    let first = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let second = Invocation::new("req-2").with_trace_header(TRACE_HEADER);

    let mut starts = Vec::new();

    // Act: two invocations that both succeed.
    for invocation in [&first, &second] {
        let started = LambdaTime::now();
        starts.push(started);
        sandbox.lambda.invoke(invocation);
        let event = sandbox.function.next().await;
        sandbox.function.respond(&event.request_id, "{}").await;
        sandbox
            .lambda
            .send_telemetry(vec![
                platform_start(&invocation.request_id, started),
                runtime_done_success(&invocation.request_id, started.plus_ms(50), 50.0),
            ])
            .await;
        sandbox.lambda.wait_for_extension_to_finish().await;
    }
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    let handlers = sandbox.dash0.spans_named("handler");
    let invocation_ids: Vec<_> = handlers
        .iter()
        .map(|span| attribute(&span.attributes, "faas.invocation_id"))
        .collect();
    assert_eq!(
        invocation_ids,
        vec![Some("req-1".to_string()), Some("req-2".to_string())]
    );
    // The extension builds this span itself: it starts when Lambda started
    // the invocation and ends when the extension learned it was done.
    let test_ended = LambdaTime::now().unix_nanos();
    for (handler, started) in handlers.iter().zip(&starts) {
        assert_same_instant(handler.start_time_unix_nano, *started);
        assert!(handler.end_time_unix_nano >= handler.start_time_unix_nano);
        assert!(handler.end_time_unix_nano <= test_ended);
    }
    assert_eq!(
        sandbox
            .extension
            .log_lines_containing("no spans arrived")
            .len(),
        1,
        "the missing-SDK warning is logged once per process"
    );
}

#[tokio::test]
#[ignore = "known bug: with send-on-end (the default), a runtimeDone that arrives before \
            the extension handled INVOKE is lost; the extension then waits up to 900 s \
            and the invocation gets no root span"]
async fn runtime_done_before_the_extension_sees_invoke_still_completes_the_invocation() {
    // Arrange
    let sandbox = LambdaSandbox::start().await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act: the function finishes, and Lambda reports it, before the
    // extension's INVOKE arrives.
    let started = LambdaTime::now();
    sandbox.lambda.invoke_runtime_first(&invocation);
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_success("req-1", started.plus_ms(10), 10.0),
        ])
        .await;
    sandbox.lambda.deliver_invoke_to_extension(&invocation);
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    let root = sandbox.dash0.span_named(FUNCTION_NAME);
    assert_eq!(hex_id(&root.trace_id), TRACE_ID);
}
