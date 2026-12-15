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

/// Runs each `async fn name(mode: Mode)` twice, as `name::default` (today's
/// behavior) and `name::next` (`DASH0_NEXT=true`). Both must pass, so the
/// flag cannot change what these tests check.
macro_rules! in_both_modes {
    ($($test:ident),* $(,)?) => {$(
        mod $test {
            #[tokio::test]
            async fn default() {
                super::$test(super::Mode::Default).await
            }
            #[tokio::test]
            async fn next() {
                super::$test(super::Mode::Next).await
            }
        }
    )*};
}

in_both_modes!(
    registers_and_subscribes_to_platform_and_function_telemetry,
    successful_invocation_exports_a_root_span_timed_by_lambda,
    web_adapter_connects_the_application_to_the_lambda_handler,
    report_values_become_faas_metrics,
    late_report_is_attributed_to_its_own_invocation,
    handler_error_is_forwarded_unchanged_to_lambda,
    crash_without_a_response_exports_the_error_type_lambda_reported,
    wrapper_without_an_sdk_gets_one_handler_span_per_invocation_and_one_warning,
    timeout_exports_the_timeout_on_the_handler_span,
    send_on_end_off_exports_each_invocation_at_the_next_invoke,
    invocation_that_finishes_during_a_slow_export_still_gets_its_handler_span,
    error_is_exported_before_the_telemetry_batch_is_answered,
    send_on_end_off_handler_span_without_an_sdk_ends_when_the_invocation_ends,
);

mod error_runtime_done_repeated_in_one_batch_exports_one_handler_span {
    #[tokio::test]
    #[ignore = "known bug: a batch that repeats an error runtimeDone exports the error twice"]
    async fn default() {
        super::error_runtime_done_repeated_in_one_batch_exports_one_handler_span(
            super::Mode::Default,
        )
        .await
    }
    #[tokio::test]
    async fn next() {
        super::error_runtime_done_repeated_in_one_batch_exports_one_handler_span(super::Mode::Next)
            .await
    }
}

mod error_runtime_done_repeated_during_a_slow_export_exports_one_handler_span {
    #[tokio::test]
    #[ignore = "known bug: a repeated error runtimeDone exports the error spans again"]
    async fn default() {
        super::error_runtime_done_repeated_during_a_slow_export_exports_one_handler_span(
            super::Mode::Default,
        )
        .await
    }
    #[tokio::test]
    async fn next() {
        super::error_runtime_done_repeated_during_a_slow_export_exports_one_handler_span(
            super::Mode::Next,
        )
        .await
    }
}

mod error_runtime_done_repeated_after_cleanup_exports_one_handler_span {
    #[tokio::test]
    #[ignore = "known bug: a repeated error runtimeDone exports the error spans again"]
    async fn default() {
        super::error_runtime_done_repeated_after_cleanup_exports_one_handler_span(
            super::Mode::Default,
        )
        .await
    }
    #[tokio::test]
    async fn next() {
        super::error_runtime_done_repeated_after_cleanup_exports_one_handler_span(super::Mode::Next)
            .await
    }
}

mod duplicate_runtime_done_exports_one_root_span {
    #[tokio::test]
    #[ignore = "known bug: a repeated runtimeDone builds the root span again"]
    async fn default() {
        super::duplicate_runtime_done_exports_one_root_span(super::Mode::Default).await
    }
    #[tokio::test]
    async fn next() {
        super::duplicate_runtime_done_exports_one_root_span(super::Mode::Next).await
    }
}

mod duplicate_error_runtime_done_exports_one_handler_span {
    #[tokio::test]
    #[ignore = "known bug: a repeated error runtimeDone exports the error spans again"]
    async fn default() {
        super::duplicate_error_runtime_done_exports_one_handler_span(super::Mode::Default).await
    }
    #[tokio::test]
    async fn next() {
        super::duplicate_error_runtime_done_exports_one_handler_span(super::Mode::Next).await
    }
}

mod handler_error_exports_one_handler_span_with_the_error {
    #[tokio::test]
    #[ignore = "known bug: without the wrapper, a handler error exports two handler spans; \
                the second reuses the root span's ID and is its own parent"]
    async fn default() {
        super::handler_error_exports_one_handler_span_with_the_error(super::Mode::Default).await
    }
    #[tokio::test]
    #[ignore = "same known bug as in the default mode"]
    async fn next() {
        super::handler_error_exports_one_handler_span_with_the_error(super::Mode::Next).await
    }
}

mod runtime_done_before_the_extension_sees_invoke_still_completes_the_invocation {
    #[tokio::test]
    #[ignore = "known bug: with send-on-end (the default), a runtimeDone that arrives before \
                the extension handled INVOKE is lost; the extension then waits up to 900 s \
                and the invocation gets no root span. Fixed by DASH0_NEXT"]
    async fn default() {
        super::runtime_done_before_the_extension_sees_invoke_still_completes_the_invocation(
            super::Mode::Default,
        )
        .await
    }
    #[tokio::test]
    async fn next() {
        super::runtime_done_before_the_extension_sees_invoke_still_completes_the_invocation(
            super::Mode::Next,
        )
        .await
    }
}

async fn registers_and_subscribes_to_platform_and_function_telemetry(mode: Mode) {
    // Arrange + Act: starting the sandbox runs the extension's init phase.
    let sandbox = LambdaSandbox::start(mode).await;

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

async fn successful_invocation_exports_a_root_span_timed_by_lambda(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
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
    // Send-on-end (the default): the spans are out before the extension asks
    // for the next event, after which Lambda may freeze the environment.
    sandbox.lambda.wait_for_extension_to_finish().await;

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

async fn web_adapter_connects_the_application_to_the_lambda_handler(mode: Mode) {
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};

    let sandbox = LambdaSandbox::start_with_env(
        mode,
        &[
            ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
            ("_DASH0_WEB_ADAPTER", "true"),
        ],
    )
    .await;
    let mut invocation = Invocation::new("web-1").with_trace_header(TRACE_HEADER);
    let trace = "11111111111111111111111111111111";
    let caller = "2222222222222222";
    invocation.payload = serde_json::json!({
        "httpMethod":"GET", "path":"/probe", "requestContext":{},
        "headers":{"Traceparent":format!("00-{trace}-{caller}-01"), "host":"example.org"},
        "multiValueHeaders":{"traceparent":[format!("00-{trace}-{caller}-01")]}
    })
    .to_string();
    let started = LambdaTime::now();
    sandbox.lambda.invoke_runtime_first(&invocation);
    let event = sandbox.function.next().await;
    sandbox.lambda.deliver_invoke_to_extension(&invocation);
    let body: serde_json::Value = serde_json::from_str(&event.body).unwrap();
    let context = body["headers"]["traceparent"].as_str().unwrap();
    assert_eq!(body["multiValueHeaders"]["traceparent"][0], context);
    assert!(body["headers"].get("Traceparent").is_none());
    assert_eq!(body["headers"]["host"], "example.org");

    // The app sends a normal HTTP server span without a faas.invocation_id.
    let app = Span {
        name: "GET /probe".into(),
        kind: SpanKind::Server as i32,
        trace_id: hex::decode(trace).unwrap(),
        span_id: vec![3; 8],
        parent_span_id: hex::decode(context.split('-').nth(2).unwrap()).unwrap(),
        ..Default::default()
    };
    sandbox
        .function
        .send_spans(ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![app],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        })
        .await;
    sandbox
        .function
        .respond("web-1", r#"{"statusCode":200}"#)
        .await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("web-1", started),
            runtime_done_success("web-1", started.plus_ms(50), 50.0),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    let root = sandbox.dash0.span_named(FUNCTION_NAME);
    let handler = sandbox.dash0.span_named("handler");
    let server = sandbox.dash0.span_named("GET /probe");
    assert_eq!(hex_id(&root.parent_span_id), caller);
    assert_eq!(hex_id(&root.trace_id), trace);
    assert_eq!(handler.trace_id, root.trace_id);
    assert_eq!(handler.parent_span_id, root.span_id);
    assert_eq!(
        context,
        format!("00-{trace}-{}-01", hex_id(&handler.span_id))
    );
    assert_eq!(server.parent_span_id, handler.span_id);
}

async fn report_values_become_faas_metrics(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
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

async fn late_report_is_attributed_to_its_own_invocation(mode: Mode) {
    // Arrange: Lambda delivers the REPORT of one invocation during the next
    // one, and does not promise the order of records across batches. The
    // extension must go by each record's requestId, not by what started last.
    let sandbox = LambdaSandbox::start(mode).await;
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

async fn handler_error_is_forwarded_unchanged_to_lambda(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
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

async fn handler_error_exports_one_handler_span_with_the_error(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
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

async fn crash_without_a_response_exports_the_error_type_lambda_reported(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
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

async fn wrapper_without_an_sdk_gets_one_handler_span_per_invocation_and_one_warning(mode: Mode) {
    // Arrange: the wrapper is set, but no OpenTelemetry SDK ever sends spans.
    let sandbox =
        LambdaSandbox::start_with_env(mode, &[("AWS_LAMBDA_EXEC_WRAPPER", "/opt/dash0_wrapper")])
            .await;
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

async fn runtime_done_before_the_extension_sees_invoke_still_completes_the_invocation(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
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

async fn timeout_exports_the_timeout_on_the_handler_span(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act: the runtime takes the event and never answers.
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    sandbox.function.next().await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_timeout("req-1", started.plus_ms(3000), 3000.0),
        ])
        .await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    let root = sandbox.dash0.span_named(FUNCTION_NAME);
    let handler = sandbox.dash0.span_named("handler");
    assert!(is_error(&handler));
    assert_eq!(exception_types(&handler), vec!["timeout"]);
    assert_eq!(handler.parent_span_id, root.span_id);
    assert_same_instant(root.end_time_unix_nano, started.plus_ms(3000));
}

async fn send_on_end_off_exports_each_invocation_at_the_next_invoke(mode: Mode) {
    // Arrange: the extension does not wait for runtimeDone, so Lambda can
    // deliver one invocation's runtimeDone while the next one runs.
    let sandbox =
        LambdaSandbox::start_with_env(mode, &[("DASH0_SEND_ON_INVOCATION_END", "false")]).await;
    let first = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let second = Invocation::new("req-2").with_trace_header(TRACE_HEADER);

    // Act
    let first_started = LambdaTime::now();
    sandbox.lambda.invoke(&first);
    sandbox.lambda.wait_for_extension_to_finish().await;
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;

    let second_started = LambdaTime::now();
    sandbox.lambda.invoke(&second);
    sandbox.lambda.wait_for_extension_to_finish().await;
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", first_started),
            runtime_done_success("req-1", first_started.plus_ms(20), 20.0),
            platform_start("req-2", second_started),
            runtime_done_success("req-2", second_started.plus_ms(30), 30.0),
        ])
        .await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert: one root span per invocation, each ending at its own runtimeDone.
    let mut roots = sandbox.dash0.spans_named(FUNCTION_NAME);
    roots.sort_by_key(|span| span.start_time_unix_nano);
    assert_eq!(roots.len(), 2, "one root span per invocation");
    assert_eq!(
        attribute(&roots[0].attributes, "faas.invocation_id").as_deref(),
        Some("req-1")
    );
    assert_same_instant(roots[0].end_time_unix_nano, first_started.plus_ms(20));
    assert_eq!(
        attribute(&roots[1].attributes, "faas.invocation_id").as_deref(),
        Some("req-2")
    );
    assert_same_instant(roots[1].end_time_unix_nano, second_started.plus_ms(30));
}

async fn duplicate_runtime_done_exports_one_root_span(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act: Lambda repeats runtimeDone after the extension finished.
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    let done = runtime_done_success("req-1", started.plus_ms(15), 15.0);
    sandbox
        .lambda
        .send_telemetry(vec![platform_start("req-1", started), done.clone()])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox.lambda.send_telemetry(vec![done]).await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    sandbox.dash0.span_named(FUNCTION_NAME);
    sandbox.dash0.span_named("handler");
}

async fn invocation_that_finishes_during_a_slow_export_still_gets_its_handler_span(mode: Mode) {
    // Arrange: without send-on-end, the extension exports the previous
    // invocation when the next one starts. In X-Ray mode the extension builds
    // no root or overhead span, and without log collection or payload logs it
    // keeps no logs, so nothing but its finished state keeps an invocation
    // from cleanup. The
    // wrapper without an SDK makes the extension build each handler span.
    let sandbox = LambdaSandbox::start_with_env(
        mode,
        &[
            ("DASH0_SEND_ON_INVOCATION_END", "false"),
            ("DASH0_DISABLE_TELEMETRY_LOG_COLLECTION", "true"),
            ("DASH0_CREATE_PAYLOAD_LOG_RECORDS", "false"),
            ("DASH0_XRAY_TRACES_ENABLED", "true"),
            ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/dash0_wrapper"),
        ],
    )
    .await;
    let first = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let second = Invocation::new("req-2").with_trace_header(TRACE_HEADER);

    let first_started = LambdaTime::now();
    sandbox.lambda.invoke(&first);
    sandbox.lambda.wait_for_extension_to_finish().await;
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", first_started),
            runtime_done_success("req-1", first_started.plus_ms(20), 20.0),
        ])
        .await;

    // Act: the second INVOKE exports req-1 to a slow backend, and req-2
    // finishes, REPORT included, while that export is still in flight.
    let exports_before = sandbox.dash0.exports().len();
    let slow_backend = sandbox.dash0.hold_exports().await;
    let second_started = LambdaTime::now();
    sandbox.lambda.invoke(&second);
    sandbox.dash0.wait_for_exports(exports_before + 1).await;
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry_now(vec![
            platform_start("req-2", second_started),
            runtime_done_success("req-2", second_started.plus_ms(30), 30.0),
            platform_report(
                "req-2",
                second_started.plus_ms(31),
                ReportMetrics {
                    duration_ms: 30.0,
                    billed_duration_ms: 31.0,
                    memory_size_mb: 128,
                    max_memory_used_mb: 60,
                },
            ),
        ])
        .await;
    drop(slow_backend);
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert: both invocations get their handler span.
    assert_eq!(
        sandbox.dash0.spans_named("handler").len(),
        2,
        "one handler span per invocation"
    );
}

async fn error_is_exported_before_the_telemetry_batch_is_answered(mode: Mode) {
    // Arrange: without send-on-end, the extension already waits for the next
    // event. After an import error, a timeout or running out of memory, Lambda
    // may reset the environment as soon as the Telemetry batch is answered.
    let sandbox =
        LambdaSandbox::start_with_env(mode, &[("DASH0_SEND_ON_INVOCATION_END", "false")]).await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act: the runtime times out.
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox.function.next().await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_timeout("req-1", started.plus_ms(3000), 3000.0),
        ])
        .await;

    // Assert: no SHUTDOWN or next INVOKE; the answer alone must be enough.
    let handler = sandbox.dash0.span_named("handler");
    assert_eq!(exception_types(&handler), vec!["timeout"]);
    sandbox.dash0.span_named(FUNCTION_NAME);
}

async fn duplicate_error_runtime_done_exports_one_handler_span(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act: the runtime crashes, and Lambda repeats the error runtimeDone.
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    sandbox.function.next().await;
    let done = runtime_done_error("req-1", started.plus_ms(40), "Runtime.ExitError");
    sandbox
        .lambda
        .send_telemetry(vec![platform_start("req-1", started), done.clone()])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox.lambda.send_telemetry(vec![done]).await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    let handler = sandbox.dash0.span_named("handler");
    assert_eq!(exception_types(&handler), vec!["Runtime.ExitError"]);
    sandbox.dash0.span_named(FUNCTION_NAME);
}

/// The REPORT values of a short invocation; only their arrival matters here.
fn short_report(request_id: &str, time: LambdaTime) -> serde_json::Value {
    platform_report(
        request_id,
        time,
        ReportMetrics {
            duration_ms: 20.0,
            billed_duration_ms: 21.0,
            memory_size_mb: 128,
            max_memory_used_mb: 60,
        },
    )
}

async fn send_on_end_off_handler_span_without_an_sdk_ends_when_the_invocation_ends(mode: Mode) {
    // Arrange: the extension builds the handler span (wrapper, no SDK), and
    // without send-on-end it exports req-1 only at the next INVOKE.
    let sandbox = LambdaSandbox::start_with_env(
        mode,
        &[
            ("DASH0_SEND_ON_INVOCATION_END", "false"),
            ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/dash0_wrapper"),
        ],
    )
    .await;
    let first = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let second = Invocation::new("req-2").with_trace_header(TRACE_HEADER);
    let idle = std::time::Duration::from_millis(1000);

    // Act: req-1 takes 20 ms, then the environment sits idle before req-2.
    let first_started = LambdaTime::now();
    let first_done = first_started.plus_ms(20);
    sandbox.lambda.invoke(&first);
    sandbox.lambda.wait_for_extension_to_finish().await;
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", first_started),
            runtime_done_success("req-1", first_done, 20.0),
            short_report("req-1", first_started.plus_ms(21)),
        ])
        .await;
    tokio::time::sleep(idle).await;
    sandbox.lambda.invoke(&second);
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert: the handler span ends around runtimeDone, not at the next INVOKE.
    let handler = sandbox
        .dash0
        .spans_named("handler")
        .into_iter()
        .find(|span| attribute(&span.attributes, "faas.invocation_id").as_deref() == Some("req-1"))
        .expect("req-1 has a handler span");
    assert_same_instant(handler.start_time_unix_nano, first_started);
    let ended_after_done_ms = handler
        .end_time_unix_nano
        .saturating_sub(first_done.unix_nanos())
        / 1_000_000;
    assert!(
        ended_after_done_ms < idle.as_millis() as u64 / 2,
        "the handler span ends {ended_after_done_ms} ms after runtimeDone; \
         it must not cover the idle time before the next invocation"
    );
}

async fn error_runtime_done_repeated_in_one_batch_exports_one_handler_span(mode: Mode) {
    // Arrange
    let sandbox = LambdaSandbox::start(mode).await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act: the runtime crashes, and one batch carries its runtimeDone twice.
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    sandbox.function.next().await;
    let done = runtime_done_error("req-1", started.plus_ms(40), "Runtime.ExitError");
    sandbox
        .lambda
        .send_telemetry(vec![platform_start("req-1", started), done.clone(), done])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    let handler = sandbox.dash0.span_named("handler");
    assert_eq!(exception_types(&handler), vec!["Runtime.ExitError"]);
    sandbox.dash0.span_named(FUNCTION_NAME);
}

async fn error_runtime_done_repeated_during_a_slow_export_exports_one_handler_span(mode: Mode) {
    // Arrange: the first error batch is exported to a slow backend.
    let sandbox = LambdaSandbox::start(mode).await;
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    sandbox.function.next().await;
    let done = runtime_done_error("req-1", started.plus_ms(40), "Runtime.ExitError");
    let exports_before = sandbox.dash0.exports().len();
    let slow_backend = sandbox.dash0.hold_exports().await;

    // Act: Lambda repeats the runtimeDone while that export is in flight.
    let first_batch = sandbox
        .lambda
        .send_telemetry(vec![platform_start("req-1", started), done.clone()]);
    let repeated_batch = async {
        sandbox.dash0.wait_for_exports(exports_before + 1).await;
        sandbox.lambda.send_telemetry_now(vec![done.clone()]).await;
        // The repeat must not let the extension finish before the export did.
        let finished_during_export = sandbox.lambda.extension_has_finished();
        drop(slow_backend);
        finished_during_export
    };
    let ((), finished_during_export) = tokio::join!(first_batch, repeated_batch);
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    assert!(
        !finished_during_export,
        "the extension asked for the next event before the error was exported"
    );
    let handler = sandbox.dash0.span_named("handler");
    assert_eq!(exception_types(&handler), vec!["Runtime.ExitError"]);
    sandbox.dash0.span_named(FUNCTION_NAME);
}

async fn error_runtime_done_repeated_after_cleanup_exports_one_handler_span(mode: Mode) {
    // Arrange: req-1 crashes, and its entry is deleted after its REPORT and
    // the next invocation.
    let sandbox = LambdaSandbox::start(mode).await;
    let first = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let second = Invocation::new("req-2").with_trace_header(TRACE_HEADER);
    let first_started = LambdaTime::now();
    sandbox.lambda.invoke(&first);
    sandbox.function.next().await;
    let first_done = runtime_done_error("req-1", first_started.plus_ms(40), "Runtime.ExitError");
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", first_started),
            first_done.clone(),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox
        .lambda
        .send_telemetry_now(vec![short_report("req-1", first_started.plus_ms(41))])
        .await;
    let second_started = LambdaTime::now();
    sandbox.lambda.invoke(&second);
    let event = sandbox.function.next().await;
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-2", second_started),
            runtime_done_success("req-2", second_started.plus_ms(20), 20.0),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    sandbox
        .lambda
        .send_telemetry_now(vec![short_report("req-2", second_started.plus_ms(21))])
        .await;

    // Act: Lambda repeats req-1's runtimeDone.
    sandbox.lambda.send_telemetry_now(vec![first_done]).await;
    sandbox.lambda.shutdown("spindown").await;

    // Assert
    let handlers = sandbox.dash0.spans_named("handler");
    let errors: Vec<_> = handlers.iter().filter(|span| is_error(span)).collect();
    assert_eq!(errors.len(), 1, "req-1's error is exported once");
    assert_eq!(
        sandbox.dash0.spans_named(FUNCTION_NAME).len(),
        2,
        "one root span per invocation"
    );
}

/// The body of a log record, if it is a string.
fn body_text(log: &opentelemetry_proto::tonic::logs::v1::LogRecord) -> Option<String> {
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    match log.body.as_ref()?.value.as_ref()? {
        Value::StringValue(s) => Some(s.clone()),
        _ => None,
    }
}

/// A runtime process that sources the wrapper's `opt/shared.sh` and runs
/// `script` with stdin, stdout and stderr piped to the test. `dir` is the
/// tee directory the extension was started with.
fn spawn_tee_runtime(
    script: &str,
    dir: &std::path::Path,
    env: &[(&str, &std::path::Path)],
) -> tokio::process::Child {
    let mut command = tokio::process::Command::new("bash");
    command
        .arg("-c")
        .arg(script)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("_DASH0_LOG_TEE_DIR", dir)
        .env(
            "SHARED_SH",
            concat!(env!("CARGO_MANIFEST_DIR"), "/opt/shared.sh"),
        )
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command.spawn().unwrap()
}

/// The types of the extension's Telemetry API subscription, once it made one.
async fn subscribed_types(sandbox: &LambdaSandbox) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(s) = sandbox.lambda.telemetry_subscriptions().first() {
            return serde_json::from_slice::<serde_json::Value>(&s.body).unwrap()["types"].clone();
        }
        assert!(std::time::Instant::now() < deadline, "no subscription");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn with_the_log_tee_running_telemetry_delivers_no_function_records() {
    // Arrange: a function with the wrapper.
    let dir = std::env::temp_dir().join(format!("dash0-tee-{}", free_port()));
    let dir_text = dir.display().to_string();
    let env = [
        ("_DASH0_LOG_TEE_DIR", dir_text.as_str()),
        ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
    ];

    // Act: as on Lambda, the runtime starts while the extension is still in
    // its init phase, and the wrapper redirects its output through the tee.
    let runtime = async {
        while !dir.join("ready").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        spawn_tee_runtime(r#"source "$SHARED_SH"; setup_log_tee; sleep 5"#, &dir, &[])
    };
    let (sandbox, _runtime) =
        tokio::join!(LambdaSandbox::start_with_env(Mode::Next, &env), runtime);
    let types = subscribed_types(&sandbox).await;

    // Assert: the tee carries the function's logs; Telemetry would send them twice.
    assert_eq!(types, serde_json::json!(["platform"]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn when_the_wrapper_does_not_start_the_log_tee_telemetry_still_delivers_function_records() {
    // Arrange: a function with the wrapper configured, whose runtime never
    // sets up the tee.
    let dir = std::env::temp_dir().join(format!("dash0-tee-{}", free_port()));
    let dir_text = dir.display().to_string();
    let sandbox = LambdaSandbox::start_with_env(
        Mode::Next,
        &[
            ("_DASH0_LOG_TEE_DIR", &dir_text),
            ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
        ],
    )
    .await;

    // Act
    let types = subscribed_types(&sandbox).await;

    // Assert: after the wait, the logs come from Telemetry as without the tee.
    assert_eq!(types, serde_json::json!(["platform", "function"]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn log_tee_forwards_runtime_output_unchanged_and_exports_it_once() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Arrange: a runtime that runs the wrapper's setup_log_tee, as on Lambda,
    // then writes one framed record and one line each to stdout and stderr.
    let dir = std::env::temp_dir().join(format!("dash0-tee-{}", free_port()));
    let dir_text = dir.display().to_string();
    let sandbox = LambdaSandbox::start_with_env(
        Mode::Next,
        &[
            ("_DASH0_LOG_TEE_DIR", &dir_text),
            ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
        ],
    )
    .await;
    // Lambda's log channels are pipes; so are the test's.
    let tl_original = dir.with_extension("tl-original");
    let _ = std::fs::remove_file(&tl_original);
    let status = std::process::Command::new("mkfifo")
        .arg(&tl_original)
        .status()
        .unwrap();
    assert!(status.success());
    let script = r#"
        exec 62<>"$TL_ORIGINAL"
        export _LAMBDA_TELEMETRY_LOG_FD=62
        source "$SHARED_SH"
        setup_log_tee
        read -r go
        printf '\xa5\x5a\x00\x03\x00\x00\x00\x0b\x00\x06\x0a\x24\x18\x20\x22\x40framed line' >&$_LAMBDA_TELEMETRY_LOG_FD
        echo "stdout line"
        echo "stderr line" >&2
        read -r done
    "#;
    let mut runtime = spawn_tee_runtime(script, &dir, &[("TL_ORIGINAL", &tl_original)]);
    let mut original_tl = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&tl_original)
        .await
        .unwrap();
    let mut stdin = runtime.stdin.take().unwrap();
    let mut original_stdout = runtime.stdout.take().unwrap();
    let mut original_stderr = runtime.stderr.take().unwrap();
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    let event = sandbox.function.next().await;
    stdin.write_all(b"go\n").await.unwrap();
    let mut frame = [0u8; 16 + 11];
    let mut stdout_line = [0u8; 12];
    let mut stderr_line = [0u8; 12];
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        original_tl.read_exact(&mut frame).await.unwrap();
        original_stdout.read_exact(&mut stdout_line).await.unwrap();
        original_stderr.read_exact(&mut stderr_line).await.unwrap();
    })
    .await
    .expect("the runtime's output did not reach its original channels");
    sandbox.function.respond(&event.request_id, "{}").await;
    // Lambda's own copy of the stdout line, which the tee already captured.
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            function_log(started.plus_ms(1), "stdout line"),
            runtime_done_success("req-1", started.plus_ms(20), 20.0),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    stdin.write_all(b"done\n").await.unwrap();
    let _ = runtime.wait().await;

    // Assert: the original channels got the bytes unchanged.
    assert_eq!(&stdout_line, b"stdout line\n");
    assert_eq!(&stderr_line, b"stderr line\n");
    assert!(frame.ends_with(b"framed line"), "one whole frame forwarded");
    // ...moved inside the kernel, not read and written by the extension.
    assert!(sandbox
        .extension
        .log_lines_containing("unsupported, reading and writing instead")
        .is_empty());

    // Assert: each line exported once, attributed to the invocation.
    let logs = sandbox.dash0.logs();
    for line in ["framed line", "stdout line", "stderr line"] {
        let matching: Vec<_> = logs
            .iter()
            .filter(|l| body_text(l).as_deref() == Some(line))
            .collect();
        assert_eq!(matching.len(), 1, "{line:?} exported once");
        assert_eq!(
            attribute(&matching[0].attributes, "faas.invocation_id").as_deref(),
            Some("req-1"),
            "{line:?} belongs to req-1"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&tl_original);
}

/// Asks the runtime of the tee test to write `count` lines named `name` to
/// stdout, and waits until it did.
async fn write_lines(
    stdin: &mut tokio::process::ChildStdin,
    written: &std::path::Path,
    name: &str,
    count: usize,
) {
    use tokio::io::AsyncWriteExt;
    let _ = std::fs::remove_file(written);
    stdin
        .write_all(format!("{name} {count}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !written.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the runtime did not write its lines");
}

#[tokio::test]
async fn with_the_log_tee_a_warm_invocation_ends_when_the_runtime_asks_for_its_next_event() {
    use tokio::io::AsyncReadExt;

    // Arrange: a runtime behind the tee that, on each command, writes that
    // many lines to stdout and then creates the `written` file.
    let dir = std::env::temp_dir().join(format!("dash0-tee-{}", free_port()));
    let dir_text = dir.display().to_string();
    let written = dir.with_extension("written");
    let sandbox = LambdaSandbox::start_with_env(
        Mode::Next,
        &[
            ("_DASH0_LOG_TEE_DIR", &dir_text),
            ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
        ],
    )
    .await;
    let script = r#"
        source "$SHARED_SH"
        setup_log_tee
        while read -r name count; do
            for i in $(seq -w "$count"); do echo "$name line $i"; done
            : > "$WRITTEN"
        done
    "#;
    let mut runtime = spawn_tee_runtime(script, &dir, &[("WRITTEN", &written)]);
    let mut stdin = runtime.stdin.take().unwrap();
    let mut original_stdout = runtime.stdout.take().unwrap();
    // The cold invocation ends through Telemetry, as before.
    let cold = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&cold);
    let event = sandbox.function.next().await;
    write_lines(&mut stdin, &written, "cold", 1).await;
    let mut cold_line = [0u8; 12];
    original_stdout.read_exact(&mut cold_line).await.unwrap();
    // Lambda keeps reading the function's stdout; so does this test.
    tokio::spawn(
        async move { tokio::io::copy(&mut original_stdout, &mut tokio::io::sink()).await },
    );
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_success("req-1", started.plus_ms(20), 20.0),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    let warm = Invocation::new("req-2").with_trace_header(TRACE_HEADER);

    // Act: the warm invocation writes 50 lines (fewer than the tee queues, so
    // none is dropped) and answers. No Telemetry
    // batch arrives; the runtime only asks for its next event.
    let before = LambdaTime::now();
    sandbox.lambda.invoke(&warm);
    let event = sandbox.function.next().await;
    write_lines(&mut stdin, &written, "warm", 50).await;
    sandbox.function.respond(&event.request_id, "{}").await;
    let after = LambdaTime::now();
    let runtime_api = FakeFunction::new(sandbox.extension.port);
    let _waiting_runtime = tokio::spawn(async move { runtime_api.next().await });
    sandbox.lambda.wait_for_extension_to_finish().await;

    // Assert: every line was exported with the invocation, before it ended.
    let warm_lines: Vec<_> = sandbox
        .dash0
        .logs()
        .into_iter()
        .filter(|l| body_text(l).is_some_and(|b| b.starts_with("warm line ")))
        .collect();
    assert_eq!(warm_lines.len(), 50, "all lines exported before the end");
    assert!(warm_lines
        .iter()
        .all(|l| attribute(&l.attributes, "faas.invocation_id").as_deref() == Some("req-2")));

    // Assert: the root span uses the proxy's times, as Telemetry's never came.
    let root = sandbox
        .dash0
        .spans_named(FUNCTION_NAME)
        .into_iter()
        .find(|s| attribute(&s.attributes, "faas.invocation_id").as_deref() == Some("req-2"))
        .expect("the warm invocation's root span was exported");
    assert!(before.unix_nanos() <= root.start_time_unix_nano);
    assert!(root.start_time_unix_nano <= root.end_time_unix_nano);
    assert!(root.end_time_unix_nano <= after.plus_ms(1).unix_nanos());

    drop(stdin);
    let _ = runtime.wait().await;
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&written);
}

#[tokio::test]
async fn with_the_log_tee_the_last_lines_before_an_error_are_exported_with_the_failed_invocation() {
    // Arrange: a runtime behind the tee that, on command, writes a burst of
    // stack lines and an error line to stderr, as a crashing handler does.
    let dir = std::env::temp_dir().join(format!("dash0-tee-{}", free_port()));
    let dir_text = dir.display().to_string();
    let written = dir.with_extension("written");
    let env = [
        ("_DASH0_LOG_TEE_DIR", dir_text.as_str()),
        ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
    ];
    let script = r#"
        source "$SHARED_SH"
        setup_log_tee
        read -r go
        seq -f "stack line %05g" 20000 >&2
        echo "Error: boom" >&2
        : > "$WRITTEN"
        read -r done
    "#;
    let runtime = async {
        while !dir.join("ready").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        spawn_tee_runtime(script, &dir, &[("WRITTEN", &written)])
    };
    let (sandbox, mut runtime) =
        tokio::join!(LambdaSandbox::start_with_env(Mode::Next, &env), runtime);
    let mut stdin = runtime.stdin.take().unwrap();
    let mut original_stderr = runtime.stderr.take().unwrap();
    // Lambda keeps reading the function's stderr; so does this test.
    tokio::spawn(
        async move { tokio::io::copy(&mut original_stderr, &mut tokio::io::sink()).await },
    );
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);

    // Act: the handler fails right after its last lines, and the runtime asks
    // for its next event; Lambda then reports the invocation done. The report
    // comes at once, as when the tee's parser lags behind a full Telemetry
    // batch.
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    let event = sandbox.function.next().await;
    write_lines_on(&mut stdin, &written).await;
    sandbox
        .function
        .report_error(&event.request_id, "Error", r#"{"errorType":"Error"}"#)
        .await;
    let runtime_api = FakeFunction::new(sandbox.extension.port);
    let _waiting_runtime = tokio::spawn(async move { runtime_api.next().await });
    sandbox.lambda.wait_for_runtime_next_calls(2).await;
    sandbox
        .lambda
        .send_telemetry_now(vec![
            platform_start("req-1", started),
            runtime_done_error("req-1", started.plus_ms(40), "Error"),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;

    // Assert: every line was exported with the failed invocation by its end.
    let logs = sandbox.dash0.logs();
    let of_req_1 = |text: &str| {
        logs.iter()
            .filter(|l| body_text(l).is_some_and(|b| b.starts_with(text)))
            .filter(|l| attribute(&l.attributes, "faas.invocation_id").as_deref() == Some("req-1"))
            .count()
    };
    assert_eq!(of_req_1("Error: boom"), 1, "the error line");
    assert_eq!(of_req_1("stack line "), 20000, "the stack lines");

    drop(stdin);
    let _ = runtime.wait().await;
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&written);
}

#[tokio::test]
async fn with_the_log_tee_an_error_reported_before_the_next_request_is_exported_with_its_last_lines(
) {
    // Arrange: a runtime behind the tee that, on command, writes a burst of
    // stack lines and an error line to stderr, as a crashing handler does.
    let dir = std::env::temp_dir().join(format!("dash0-tee-{}", free_port()));
    let dir_text = dir.display().to_string();
    let written = dir.with_extension("written");
    let env = [
        ("_DASH0_LOG_TEE_DIR", dir_text.as_str()),
        ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
    ];
    let script = r#"
        source "$SHARED_SH"
        setup_log_tee
        read -r go
        seq -f "stack line %05g" 20000 >&2
        echo "Error: boom" >&2
        : > "$WRITTEN"
        read -r done
    "#;
    let runtime = async {
        while !dir.join("ready").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        spawn_tee_runtime(script, &dir, &[("WRITTEN", &written)])
    };
    let (sandbox, mut runtime) =
        tokio::join!(LambdaSandbox::start_with_env(Mode::Next, &env), runtime);
    let mut stdin = runtime.stdin.take().unwrap();
    let mut original_stderr = runtime.stderr.take().unwrap();
    tokio::spawn(
        async move { tokio::io::copy(&mut original_stderr, &mut tokio::io::sink()).await },
    );
    let invocation = Invocation::new("req-1").with_trace_header(TRACE_HEADER);
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&invocation);
    let event = sandbox.function.next().await;
    write_lines_on(&mut stdin, &written).await;
    sandbox
        .function
        .report_error(&event.request_id, "Error", r#"{"errorType":"Error"}"#)
        .await;

    // Act: Lambda reports the failure before the runtime asks for its next
    // event. It answers Telemetry only after the error export, and may reset
    // the environment right after.
    sandbox
        .lambda
        .send_telemetry_now(vec![
            platform_start("req-1", started),
            runtime_done_error("req-1", started.plus_ms(40), "Error"),
        ])
        .await;

    // Assert: the error export already carried every line.
    let logs = sandbox.dash0.logs();
    let of_req_1 = |text: &str| {
        logs.iter()
            .filter(|l| body_text(l).is_some_and(|b| b.starts_with(text)))
            .filter(|l| attribute(&l.attributes, "faas.invocation_id").as_deref() == Some("req-1"))
            .count()
    };
    assert_eq!(of_req_1("Error: boom"), 1, "the error line");
    assert_eq!(of_req_1("stack line "), 20000, "the stack lines");

    drop(stdin);
    let _ = runtime.wait().await;
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&written);
}

/// Tells the runtime of a tee test to go on, and waits until it created `written`.
async fn write_lines_on(stdin: &mut tokio::process::ChildStdin, written: &std::path::Path) {
    use tokio::io::AsyncWriteExt;
    stdin.write_all(b"go\n").await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !written.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the runtime did not write its lines");
}
