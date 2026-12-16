use crate::state::invocation_data::StoredTrace;
use crate::state::invocation_entry;
use crate::util::parsers::{
    extract_invocation_id, get_span_id_from_invocation_id, get_span_scope_name,
    get_trace_id_from_invocation_id,
};
use hyper::header;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::span::{Event, Link, SpanKind};
use opentelemetry_proto::tonic::trace::v1::status::StatusCode;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span, Status};
use prost::Message;
use std::time::{SystemTime, UNIX_EPOCH};

/// Builds the synthetic handler span for an invocation during which no span
/// arrived at all, although `AWS_LAMBDA_EXEC_WRAPPER` promised
/// auto-instrumentation: for example a Go or Rust binary started through a
/// bootstrap shim, which has no OpenTelemetry SDK. Any span, recognized as the
/// handler or not, means an SDK runs, and a second handler span would
/// duplicate its own. Call at `platform.runtimeDone`: the runtime has asked for
/// its next event by then, so an SDK has already flushed its spans.
pub fn build_missing_handler_span(invocation_id: &str) {
    if crate::config::user::is_web_adapter()
        || crate::config::is_auto_instrumented_disabled()
        || invocation_entry::spans_received(invocation_id)
    {
        return;
    }
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "[{}] AWS_LAMBDA_EXEC_WRAPPER is set, but no spans arrived for invocation {}; \
             building the handler span. Check that an OpenTelemetry SDK runs in the function.",
            crate::log_prefix(),
            invocation_id,
        );
    });
    let return_value = invocation_entry::get_return_value(invocation_id);
    // DASH0_NEXT builds this span later, possibly at the next INVOKE, so it
    // ends at runtimeDone. The default mode builds it on arrival of runtimeDone.
    let end_time_nanos = if crate::config::is_next() {
        invocation_entry::get_end_time(invocation_id).map(|t| (t * 1_000_000.0) as u64)
    } else {
        None
    };
    if let Some(trace) = build_synthetic_trace(
        invocation_id,
        None,
        return_value.as_deref(),
        &[],
        end_time_nanos,
    ) {
        invocation_entry::store_trace_by_id(invocation_id, trace);
    }
}

pub fn drop_duplicate_java_instrumenations(decoded: &ExportTraceServiceRequest) -> bool {
    let scope_name = get_span_scope_name(decoded);
    scope_name.as_deref() == Some("io.opentelemetry.aws-lambda-core-1.0")
}

/// Builds the handler span the extension creates itself. It ends at
/// `end_time_nanos` when given, else now; an exception event gets the same time.
pub fn build_synthetic_trace(
    invocation_id: &str,
    error_type: Option<&str>,
    return_value: Option<&str>,
    existing_traces: &[StoredTrace],
    end_time_nanos: Option<u64>,
) -> Option<StoredTrace> {
    if crate::config::user::is_telemetry_traces_disabled() {
        return None;
    }
    let (trace_id, span_id) = get_trace_span_ids(invocation_id, existing_traces);
    let parent_span_id = invocation_entry::get_root_span_id(invocation_id)
        .and_then(|id| hex::decode(&id).ok())
        .unwrap_or_default();

    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let start_nanos = invocation_entry::get_start_time(invocation_id)
        .map(|t| (t * 1_000_000.0) as u64)
        .unwrap_or(now_nanos);
    let end_nanos = end_time_nanos.unwrap_or(now_nanos);

    let mut attributes = crate::otlp::span_creation::get_span_attributes(invocation_id);

    let mut sqs_links = Vec::new();
    let mut span_name = "handler".to_string();
    if let Some(event_payload) = invocation_entry::get_event_payload(invocation_id) {
        // Extract span links before consuming event_payload
        sqs_links = extract_span_links(&event_payload);

        attributes.extend(extract_span_attributes_from_event(&event_payload));
    } else {
        tracing::warn!(
            "[{}] No stored event payload found for invocation id {}",
            crate::log_prefix(),
            invocation_id
        );
    }

    let (raw_event_attributes, http_span_name) =
        invocation_entry::get_raw_event_data(invocation_id);
    attributes.extend(raw_event_attributes);
    if let Some(name) = http_span_name {
        span_name = name;
    }

    let is_http = is_http_invocation(invocation_id);
    if let Some(return_value) = return_value {
        if is_http {
            attributes.extend(extract_http_response_attributes(return_value));
        }
    }

    let exception_result = create_exception_event(error_type, return_value, end_nanos);
    let (events, status) = match exception_result {
        Some((event, err_type)) => (
            vec![event],
            Status {
                code: StatusCode::Error as i32,
                message: err_type,
                ..Default::default()
            },
        ),
        None => (vec![], Default::default()),
    };

    let mut span = Span {
        trace_id,
        span_id,
        parent_span_id,
        name: span_name,
        kind: SpanKind::Internal as i32,
        start_time_unix_nano: start_nanos,
        end_time_unix_nano: end_nanos,
        attributes,
        events,
        links: sqs_links,
        status: Some(status),
        ..Default::default()
    };

    // An unhandled error takes precedence; otherwise an HTTP-triggered
    // invocation's response status decides, as on the SDK's handler span.
    if span.events.is_empty() && is_http {
        if let Some(json_val) =
            return_value.and_then(|ret| serde_json::from_str::<serde_json::Value>(ret).ok())
        {
            if let Some(status_code) = http_error_status_code(&json_val) {
                apply_status_code_error(&mut span, &json_val, status_code);
            }
        }
    }

    store_handler_span_data(&span, invocation_id);

    let scope_spans = ScopeSpans {
        scope: Some(InstrumentationScope {
            name: "opentelemetry.instrumentation.aws_lambda".to_string(),
            version: "unknown".to_string(),
            ..Default::default()
        }),
        spans: vec![span],
        schema_url: crate::otlp::OTEL_SCHEMA_URL.to_string(),
    };

    let resource = Resource {
        attributes: crate::otlp::resources::get_resources_attributes(),
        ..Default::default()
    };

    let export = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(resource),
            scope_spans: vec![scope_spans],
            ..Default::default()
        }],
    };

    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-protobuf"),
    );

    Some(StoredTrace {
        method: hyper::Method::POST,
        path_and_query: "/v1/traces".to_string(),
        headers,
        body: export.encode_to_vec(),
        invocation_ids: vec![invocation_id.to_string()],
        contains_handler_span: true,
    })
}

fn create_exception_event(
    error_type: Option<&str>,
    return_value: Option<&str>,
    time_nanos: u64,
) -> Option<(Event, String)> {
    if let Some(err) = error_type {
        return Some((
            Event {
                time_unix_nano: time_nanos,
                name: "exception".to_string(),
                attributes: vec![
                    KeyValue {
                        key: crate::otlp::attributes::EXCEPTION_TYPE.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue(err.to_string())),
                        }),
                    },
                    KeyValue {
                        key: crate::otlp::attributes::EXCEPTION_MESSAGE.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue(err.to_string())),
                        }),
                    },
                    KeyValue {
                        key: crate::otlp::attributes::EXCEPTION_ESCAPED.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("False".to_string())),
                        }),
                    },
                ],
                ..Default::default()
            },
            err.to_string(),
        ));
    }

    if let Some(ret) = return_value {
        if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(ret) {
            let error_message = json_val.get("errorMessage").and_then(|v| v.as_str());
            let error_type = json_val.get("errorType").and_then(|v| v.as_str());

            if let (Some(msg), Some(typ)) = (error_message, error_type) {
                let mut attributes = vec![
                    KeyValue {
                        key: crate::otlp::attributes::EXCEPTION_TYPE.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue(typ.to_string())),
                        }),
                    },
                    KeyValue {
                        key: crate::otlp::attributes::EXCEPTION_MESSAGE.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue(msg.to_string())),
                        }),
                    },
                    KeyValue {
                        key: crate::otlp::attributes::EXCEPTION_ESCAPED.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("False".to_string())),
                        }),
                    },
                ];

                if let Some(stack_trace) = json_val.get("stackTrace").and_then(|v| v.as_array()) {
                    let stack_trace_str = stack_trace
                        .iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<&str>>()
                        .join("");
                    attributes.push(KeyValue {
                        key: crate::otlp::attributes::EXCEPTION_STACKTRACE.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue(stack_trace_str)),
                        }),
                    });
                }

                return Some((
                    Event {
                        time_unix_nano: time_nanos,
                        name: "exception".to_string(),
                        attributes: attributes,
                        ..Default::default()
                    },
                    typ.to_string(),
                ));
            }
        }
    }

    None
}

/// Scopes of the Lambda instrumentations whose handler span is recognized by
/// scope alone. Outside these scopes, `process_trace_request` recognizes the
/// handler span as a SERVER span carrying `faas.invocation_id`, which covers
/// in-code instrumentations with no fixed scope name, such as Go's
/// `otellambda` and handler spans created by hand in Rust.
fn is_lambda_instrumentation_scope(scope_name: &str) -> bool {
    scope_name == "opentelemetry.instrumentation.aws_lambda"
        || scope_name == "@opentelemetry/instrumentation-aws-lambda"
        || scope_name == "io.opentelemetry.aws-lambda-core-1.0"
        || scope_name == "io.opentelemetry.aws-lambda-events-2.2"
        || scope_name == "OpenTelemetry.Instrumentation.AWSLambda"
        || scope_name
            == "go.opentelemetry.io/contrib/instrumentation/github.com/aws/aws-lambda-go/otellambda"
}

fn extract_span_links(event_payload: &str) -> Vec<Link> {
    crate::otlp::span_link_extractor::extract_span_links(event_payload)
}

fn add_function_resource_attributes(resource_span: &mut ResourceSpans) {
    use crate::otlp::attributes::*;
    let resource = resource_span.resource.get_or_insert_with(Resource::default);
    for (key, value) in [
        (CLOUD_ACCOUNT_ID, crate::state::global::get_account_id()),
        (CLOUD_RESOURCE_ID, crate::state::global::get_function_arn()),
    ] {
        let Some(value) = value else { continue };
        if resource.attributes.iter().any(|kv| kv.key == key) {
            continue;
        }
        resource.attributes.push(KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value)),
            }),
        });
    }
}

fn extract_http_body_logs(span: &mut Span) {
    let invocation_id = match crate::state::invocation_data::get_current_invocation_id() {
        Some(id) => id,
        None => return,
    };

    const ONE_MS_NANOS: u64 = 1_000_000;
    let trace_id_hex = hex::encode(&span.trace_id);
    let span_id_hex = hex::encode(&span.span_id);

    use crate::otlp::attributes::*;
    let body_attr_keys: &[(&str, &str, u64)] = &[
        (
            HTTP_REQUEST_BODY,
            "http_request_body",
            span.start_time_unix_nano.saturating_add(ONE_MS_NANOS),
        ),
        (
            HTTP_RESPONSE_BODY,
            "http_response_body",
            span.end_time_unix_nano.saturating_sub(ONE_MS_NANOS),
        ),
    ];

    for &(attr_key, payload_type, timestamp_nanos) in body_attr_keys {
        if let Some(value) = span.attributes.iter().find_map(|attr| {
            if attr.key == attr_key {
                if let Some(AnyValue {
                    value: Some(Value::StringValue(val)),
                }) = &attr.value
                {
                    return Some(val.clone());
                }
            }
            None
        }) {
            if let Some(log) = crate::otlp::log_mutations::build_payload_log(
                &value,
                payload_type,
                &invocation_id,
                Some(timestamp_nanos),
                Some(trace_id_hex.clone()),
                Some(span_id_hex.clone()),
            ) {
                invocation_entry::update(&invocation_id, |entry| {
                    entry.push_log(log);
                });
            }
        }
    }

    span.attributes
        .retain(|attr| attr.key != HTTP_REQUEST_BODY && attr.key != HTTP_RESPONSE_BODY);
}

fn extract_span_attributes_from_event(event_payload: &str) -> Vec<KeyValue> {
    use crate::otlp::attributes::*;
    let mut attributes = Vec::new();

    if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(event_payload) {
        if let Some(records) = json_val.get("Records").and_then(|v| v.as_array()) {
            attributes.push(KeyValue {
                key: DASH0_FAAS_RECORD_COUNT.to_string(),
                value: Some(AnyValue {
                    value: Some(Value::IntValue(records.len() as i64)),
                }),
            });

            if let Some(first) = records.first() {
                if let Some(trigger) = first
                    .get("eventSource")
                    .or_else(|| first.get("EventSource"))
                    .and_then(|v| v.as_str())
                {
                    attributes.push(KeyValue {
                        key: FAAS_TRIGGER.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue(trigger.to_string())),
                        }),
                    });
                }

                if let Some(arn) = first
                    .get("eventSourceARN")
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        first
                            .get("Sns")
                            .and_then(|sns| sns.get("TopicArn"))
                            .and_then(|v| v.as_str())
                    })
                {
                    attributes.push(KeyValue {
                        key: DASH0_FAAS_TRIGGER_ARN.to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue(arn.to_string())),
                        }),
                    });
                }
            }
        } else if json_val.get("source").and_then(|v| v.as_str()).is_some()
            && json_val
                .get("detail-type")
                .and_then(|v| v.as_str())
                .is_some()
        {
            attributes.push(KeyValue {
                key: FAAS_TRIGGER.to_string(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue("aws:event_bridge".to_string())),
                }),
            });
            if let Some(source) = json_val.get("source").and_then(|v| v.as_str()) {
                attributes.push(KeyValue {
                    key: DASH0_FAAS_EVENT_BRIDGE_SOURCE.to_string(),
                    value: Some(AnyValue {
                        value: Some(Value::StringValue(source.to_string())),
                    }),
                });
            }
            if let Some(detail_type) = json_val.get("detail-type").and_then(|v| v.as_str()) {
                attributes.push(KeyValue {
                    key: DASH0_FAAS_EVENT_BRIDGE_DETAIL_TYPE.to_string(),
                    value: Some(AnyValue {
                        value: Some(Value::StringValue(detail_type.to_string())),
                    }),
                });
            }
        }

        // Trigger chain enrichment (reuses already-parsed JSON)
        let chain_result = crate::otlp::trigger_chain::extract_trigger_chain_from_json(&json_val);
        attributes.extend(crate::otlp::trigger_chain::trigger_chain_to_attributes(
            &chain_result,
        ));

        // Note: HTTP semconv attributes (http.route, etc.) for API Gateway-
        // and ALB-triggered invocations are NOT extracted here.
        // `event_payload` has already been through
        // process_payload's secret masking by this point, which corrupts
        // structural fields like HTTP API v2's `routeKey` (case-insensitive
        // match on the default `.*key.*` rule). Those attributes are
        // extracted from the raw event bytes in runtime_proxy.rs before
        // masking runs, and stored on InvocationEntry — see
        // add_event_payload_to_span / build_synthetic_trace below.
    }

    attributes
}

/// HTTP semconv attributes for API Gateway v1/v2 proxy integration events and
/// ALB target-group events. Request attributes are populated unconditionally
/// (no PII risk); headers and the query string are opt-in via
/// `DASH0_API_GATEWAY_*` env vars, which cover both trigger types.
/// Must be called on the raw, unmasked event — see
/// `extract_raw_event_data`.
fn extract_http_attributes(json_val: &serde_json::Value) -> Vec<KeyValue> {
    use crate::otlp::attributes::http_request_header;
    use crate::otlp::http_attributes::*;

    let kind = match detect_http_event(json_val) {
        Some(kind) => kind,
        None => return Vec::new(),
    };

    let mut attrs = extract_request_attributes(json_val, &kind);

    if crate::config::user::is_api_gateway_query_string_capture_enabled() {
        if let Some(kv) = extract_query_string_attribute(json_val, &kind) {
            attrs.push(kv);
        }
    }

    attrs.extend(extract_header_attributes(
        resolve_headers(json_val),
        &crate::config::user::api_gateway_request_headers_to_capture(),
        http_request_header,
    ));

    attrs
}

/// OTel messaging attributes for MSK (`aws:kafka`) and self-managed Kafka
/// events. Unlike other batch triggers, these have no `Records` array: records
/// sit in a `records` map from `<topic>-<partition>` to record arrays.
/// Must be called on the raw, unmasked event — see `extract_raw_event_data`.
fn extract_kafka_attributes(json_val: &serde_json::Value) -> Vec<KeyValue> {
    use crate::otlp::attributes::*;
    use crate::otlp::http_attributes::{int_kv, string_kv};

    let event_source = match json_val.get("eventSource").and_then(|v| v.as_str()) {
        Some(source @ ("aws:kafka" | "SelfManagedKafka")) => source,
        _ => return Vec::new(),
    };

    let mut attrs = vec![
        string_kv(FAAS_TRIGGER, event_source.to_string()),
        string_kv(MESSAGING_SYSTEM, "kafka".to_string()),
        string_kv(MESSAGING_OPERATION_TYPE, "process".to_string()),
        string_kv(MESSAGING_OPERATION_NAME, "process".to_string()),
    ];
    if let Some(arn) = json_val.get("eventSourceArn").and_then(|v| v.as_str()) {
        attrs.push(string_kv(DASH0_FAAS_TRIGGER_ARN, arn.to_string()));
    }

    let Some(partitions) = json_val.get("records").and_then(|v| v.as_object()) else {
        return attrs;
    };
    let records: Vec<&serde_json::Value> = partitions
        .values()
        .filter_map(|v| v.as_array())
        .flatten()
        .collect();
    let count = records.len() as i64;
    // Set even for one record: the event source mapping always delivers a
    // batch, unlike the single-message spans semconv exempts.
    attrs.push(int_kv(MESSAGING_BATCH_MESSAGE_COUNT, count));
    attrs.push(int_kv(DASH0_FAAS_RECORD_COUNT, count));

    let topic = same_for_all(records.iter().map(|r| r.get("topic")?.as_str()));
    if let Some(topic) = topic {
        attrs.push(string_kv(MESSAGING_DESTINATION_NAME, topic.to_string()));
        // A partition ID only identifies a partition within one topic.
        if let Some(partition) = same_for_all(records.iter().map(|r| r.get("partition")?.as_i64()))
        {
            attrs.push(string_kv(
                MESSAGING_DESTINATION_PARTITION_ID,
                partition.to_string(),
            ));
        }
    }

    attrs
}

/// OTel messaging attributes for SQS, SNS and Kinesis events, which carry
/// their messages in a `Records` array. `faas.trigger` and the record count
/// come from `extract_span_attributes_from_event` for these triggers.
/// Must be called on the raw, unmasked event — see `extract_raw_event_data`.
fn extract_records_messaging_attributes(json_val: &serde_json::Value) -> Vec<KeyValue> {
    use crate::otlp::attributes::*;
    use crate::otlp::http_attributes::{int_kv, string_kv};
    use crate::otlp::trigger_chain::extract_name_from_arn;

    let Some(records) = json_val.get("Records").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let first = records.first();
    let source = first
        .and_then(|r| r.get("eventSource").or_else(|| r.get("EventSource")))
        .and_then(|v| v.as_str());
    type ArnOf = fn(&serde_json::Value) -> Option<&str>;
    let source_arn: ArnOf = |r| r.get("eventSourceARN")?.as_str();
    let topic_arn: ArnOf = |r| r.get("Sns")?.get("TopicArn")?.as_str();
    let (source, system, arn_of) = match source {
        Some(s @ "aws:sqs") => (s, "aws_sqs", source_arn),
        Some(s @ "aws:kinesis") => (s, "aws.kinesis", source_arn),
        Some(s @ "aws:sns") => (s, "aws.sns", topic_arn),
        _ => return Vec::new(),
    };

    let mut attrs = vec![
        string_kv(MESSAGING_SYSTEM, system.to_string()),
        string_kv(MESSAGING_OPERATION_TYPE, "process".to_string()),
        string_kv(MESSAGING_OPERATION_NAME, "process".to_string()),
    ];
    // SNS invokes the function with one message; SQS and Kinesis event source
    // mappings always deliver a batch, even of one record.
    if source != "aws:sns" {
        attrs.push(int_kv(MESSAGING_BATCH_MESSAGE_COUNT, records.len() as i64));
    }
    if let Some(name) = same_for_all(records.iter().map(arn_of)).and_then(extract_name_from_arn) {
        attrs.push(string_kv(MESSAGING_DESTINATION_NAME, name));
    }
    if source == "aws:kinesis" {
        // eventID is "<shardId>:<sequenceNumber>".
        let shard = same_for_all(records.iter().map(|r| {
            r.get("eventID")?
                .as_str()?
                .split_once(':')
                .map(|(shard, _)| shard)
        }));
        if let Some(shard) = shard {
            attrs.push(string_kv(
                MESSAGING_DESTINATION_PARTITION_ID,
                shard.to_string(),
            ));
        }
    }

    attrs
}

/// The value every item shares, or `None` when there are no items, one is
/// `None`, or two differ.
fn same_for_all<T: PartialEq>(mut values: impl Iterator<Item = Option<T>>) -> Option<T> {
    let first = values.next()??;
    values.all(|v| v.as_ref() == Some(&first)).then_some(first)
}

/// Whether the invocation's original event was an API Gateway v1/v2 proxy
/// integration event or an ALB target-group event. Used to gate response-side
/// HTTP attributes, since a `statusCode` field in the return value alone
/// doesn't imply an HTTP response — other trigger types can happen to return
/// one too.
fn is_http_invocation(invocation_id: &str) -> bool {
    let event_payload = match invocation_entry::get_event_payload(invocation_id) {
        Some(payload) => payload,
        None => return false,
    };
    let json_val: serde_json::Value = match serde_json::from_str(&event_payload) {
        Ok(v) => v,
        Err(_) => return false,
    };
    crate::otlp::http_attributes::detect_http_event(&json_val).is_some()
}

/// HTTP semconv attributes extracted from a Lambda return payload:
/// `http.response.status_code` unconditionally when present, response
/// headers only when `DASH0_API_GATEWAY_RESPONSE_HEADERS_TO_CAPTURE` is set.
/// Shared by API Gateway proxy integrations and ALB, whose response shapes
/// agree on `statusCode`/`headers` (ALB adds an optional `statusDescription`,
/// which has no semconv attribute).
fn extract_http_response_attributes(return_value: &str) -> Vec<KeyValue> {
    use crate::otlp::attributes::http_response_header;
    use crate::otlp::http_attributes::*;

    let json_val: serde_json::Value = match serde_json::from_str(return_value) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    let mut attrs: Vec<KeyValue> = extract_response_status_code_attribute(&json_val)
        .into_iter()
        .collect();

    attrs.extend(extract_header_attributes(
        resolve_headers(&json_val),
        &crate::config::user::api_gateway_response_headers_to_capture(),
        http_response_header,
    ));

    attrs
}

/// Extracts HTTP semconv request attributes, Kafka messaging attributes and
/// (when `DASH0_ENABLE_API_GATEWAY_SPAN_NAME` is set) the derived
/// `<METHOD> <route>` span name, directly from the raw invoke event bytes.
///
/// This must run before `process_payload` masks the event: masking
/// (default rule `.*key.*`, case-insensitive) corrupts structural fields
/// like HTTP API v2's `routeKey`, which is otherwise indistinguishable from
/// a real secret once replaced with the mask placeholder. ALB events have no
/// such field, but query-string and header names are equally exposed to the
/// mask rules, so they take the same path, and so do Kafka `records` entries,
/// which are keyed by topic name. Called once from
/// `runtime_proxy.rs::validate_and_mangle_next_event`, before masking, and
/// the result is stored on `InvocationEntry` for later use by
/// `add_event_payload_to_span` / `build_synthetic_trace`.
pub(crate) fn extract_raw_event_data(raw_event_bytes: &[u8]) -> (Vec<KeyValue>, Option<String>) {
    let json_val: serde_json::Value = match serde_json::from_slice(raw_event_bytes) {
        Ok(v) => v,
        Err(_) => return (Vec::new(), None),
    };

    let mut attributes = extract_http_attributes(&json_val);
    attributes.extend(extract_kafka_attributes(&json_val));
    attributes.extend(extract_records_messaging_attributes(&json_val));

    let span_name = if crate::config::user::is_api_gateway_span_name_enabled() {
        crate::otlp::http_attributes::detect_http_event(&json_val)
            .and_then(|kind| crate::otlp::http_attributes::extract_span_name(&json_val, &kind))
    } else {
        None
    };

    (attributes, span_name)
}

fn add_event_payload_to_span(span: &mut Span, invocation_id: &str) {
    if let Some(event_payload) = invocation_entry::get_event_payload(invocation_id) {
        let sqs_links = extract_span_links(&event_payload);
        if !sqs_links.is_empty() {
            tracing::trace!(
                "[{}] Adding {} SQS span links to lambda span for invocation_id={}",
                crate::log_prefix(),
                sqs_links.len(),
                invocation_id
            );
            span.links.extend(sqs_links);
        }

        span.attributes
            .extend(extract_span_attributes_from_event(&event_payload));
    } else {
        tracing::warn!(
            "[{}] No stored event payload found for invocation id {}",
            crate::log_prefix(),
            invocation_id
        );
    }

    let (raw_event_attributes, http_span_name) =
        invocation_entry::get_raw_event_data(invocation_id);
    span.attributes.extend(raw_event_attributes);
    if let Some(name) = http_span_name {
        span.name = name;
    }
}

fn reparent_to_root_span(span: &mut Span, invocation_id: &str) {
    if crate::config::user::is_xray_traces_enabled() {
        return;
    }
    tracing::info!(
        "[{}] reparenting span for invocation_id={}: original parent_span_id={}",
        crate::log_prefix(),
        invocation_id,
        hex::encode(&span.parent_span_id),
    );
    let root_span_id = invocation_entry::get_or_create_root_span_id(invocation_id);
    if let Ok(bytes) = hex::decode(&root_span_id) {
        span.parent_span_id = bytes;
    }
}

/// For traced HTTP-triggered invocations: adds `http.response.status_code`
/// (and, if configured, response headers) to the handler span, and marks the
/// span as an error when `http_error_status_code` says the status is one.
/// Called from the response proxy after the return value is captured.
pub fn apply_return_value_error_to_stored_traces(invocation_id: &str, return_value: &str) {
    let json_val = match serde_json::from_str::<serde_json::Value>(return_value) {
        Ok(v) => v,
        Err(_) => return,
    };

    if json_val
        .get("statusCode")
        .and_then(|v| v.as_i64())
        .is_none()
    {
        return;
    }
    // A `statusCode` field in the return value alone doesn't mean this was an
    // HTTP response: SQS or EventBridge consumers can return one too, and
    // Lambda ignores it. Those invocations get neither the response
    // attributes nor a status derived from it.
    if !is_http_invocation(invocation_id) {
        return;
    }
    let response_attributes = extract_http_response_attributes(return_value);
    let error_status_code = http_error_status_code(&json_val);

    let mut handler_span_data: Option<(Vec<KeyValue>, Option<Status>)> = None;
    // Identifies the handler span outside the Lambda instrumentation scopes;
    // `store_span_ids` recorded it when the span went through `process_trace_request`.
    let handler_span_id = invocation_entry::get_span_id(invocation_id);

    invocation_entry::update_traces(invocation_id, |traces| {
        for trace in traces {
            if let Ok(mut decoded) = ExportTraceServiceRequest::decode(trace.body.as_slice()) {
                let mut modified = false;
                for resource_span in &mut decoded.resource_spans {
                    for scope_span in &mut resource_span.scope_spans {
                        let is_lambda = scope_span
                            .scope
                            .as_ref()
                            .map_or(false, |s| is_lambda_instrumentation_scope(&s.name));
                        for span in &mut scope_span.spans {
                            if !is_lambda
                                && handler_span_id.as_deref()
                                    != Some(hex::encode(&span.span_id).as_str())
                            {
                                continue;
                            }
                            span.attributes.extend(response_attributes.clone());
                            if let Some(status_code) = error_status_code {
                                apply_status_code_error(span, &json_val, status_code);
                            }
                            handler_span_data =
                                Some((span.attributes.clone(), span.status.clone()));
                            modified = true;
                        }
                    }
                }
                if modified {
                    trace.body = decoded.encode_to_vec();
                }
            }
        }
    });

    // Update handler span data outside the traces lock to avoid deadlock
    if let Some((attributes, status)) = handler_span_data {
        invocation_entry::update(invocation_id, |entry| {
            entry.handler_attributes = attributes;
            entry.handler_status = status;
        });
    }
}

/// The `statusCode` of an HTTP-triggered invocation's return value, if it
/// marks the handler span as an error. The HTTP semantic conventions set
/// SERVER spans to `ERROR` only for 5xx and for codes outside the valid
/// range, and leave 4xx `UNSET`, since the server handled the request as
/// designed. `DASH0_HTTP_4XX_AS_ERROR` adds 4xx. Callers check that the
/// invocation is HTTP-triggered first.
fn http_error_status_code(json_val: &serde_json::Value) -> Option<i64> {
    let status_code = json_val.get("statusCode")?.as_i64()?;
    let is_error = !(100..500).contains(&status_code)
        || (status_code >= 400 && crate::config::user::is_http_4xx_as_error_enabled());
    is_error.then_some(status_code)
}

/// Extracts the error message from a Lambda return value JSON whose `statusCode` marks an error.
/// Tries to parse the `body` field as JSON and look for `error`, `message`, or `errorMessage`;
/// falls back to the raw body string, or `"HTTP {status_code}"` if body is empty.
fn extract_error_message_from_status_code(
    json_val: &serde_json::Value,
    status_code: i64,
) -> String {
    let body = json_val.get("body").and_then(|v| v.as_str()).unwrap_or("");

    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|body_json| {
            body_json
                .get("error")
                .or_else(|| body_json.get("message"))
                .or_else(|| body_json.get("errorMessage"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| {
            if body.is_empty() {
                format!("HTTP {status_code}")
            } else {
                body.to_string()
            }
        })
}

/// Marks the handler span as an error from its response status code: sets
/// the status and `error.type` (the status code as a string, per the HTTP
/// semantic conventions), and adds an exception event.
fn apply_status_code_error(span: &mut Span, json_val: &serde_json::Value, status_code: i64) {
    let message = extract_error_message_from_status_code(json_val, status_code);

    span.status = Some(Status {
        code: StatusCode::Error as i32,
        message: status_code.to_string(),
        ..Default::default()
    });

    if !span
        .attributes
        .iter()
        .any(|kv| kv.key == crate::otlp::attributes::ERROR_TYPE)
    {
        span.attributes.push(KeyValue {
            key: crate::otlp::attributes::ERROR_TYPE.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(status_code.to_string())),
            }),
        });
    }

    span.events.push(Event {
        time_unix_nano: span.end_time_unix_nano,
        name: "exception".to_string(),
        attributes: vec![
            KeyValue {
                key: crate::otlp::attributes::EXCEPTION_TYPE.to_string(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(status_code.to_string())),
                }),
            },
            KeyValue {
                key: crate::otlp::attributes::EXCEPTION_MESSAGE.to_string(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(message)),
                }),
            },
            KeyValue {
                key: crate::otlp::attributes::EXCEPTION_ESCAPED.to_string(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue("False".to_string())),
                }),
            },
        ],
        ..Default::default()
    });
}

fn store_handler_span_data(span: &Span, invocation_id: &str) {
    let attributes = span.attributes.clone();
    let status = span.status.clone();
    invocation_entry::update(invocation_id, |entry| {
        entry.handler_attributes = attributes;
        entry.handler_status = status;
    });
}

fn store_span_ids(span: &Span, invocation_id: &str) {
    let trace_id_hex = span
        .trace_id
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>();
    let span_id_hex = span
        .span_id
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>();
    invocation_entry::update(invocation_id, |entry| {
        let is_same_trace = entry
            .trace_id
            .as_ref()
            .map_or(false, |existing| existing == &trace_id_hex);
        if let Some(child_trace_id) = entry
            .child_trace_id
            .as_ref()
            .filter(|t| **t != trace_id_hex)
        {
            tracing::warn!(
                "[{}] Handler span is in trace {}, but an earlier span of invocation {} was in trace {}; logs flushed before the handler span may link to the latter",
                crate::log_prefix(),
                trace_id_hex,
                invocation_id,
                child_trace_id
            );
        }
        entry.handler_seen = true;
        entry.trace_id = Some(trace_id_hex);
        entry.span_id = Some(span_id_hex);
        // we update parent span only if the lambda instrumentation extracted the context not from _X_AMZN_TRACE_ID
        if !span.parent_span_id.is_empty() && !is_same_trace {
            entry.parent_span_id = Some(hex::encode(&span.parent_span_id));
        }
    });
}

/// Process a decoded trace request by adding event payloads, return payloads, and storing invocation span IDs.
pub fn process_trace_request(
    decoded: &mut ExportTraceServiceRequest,
    invocation_ids: &mut Vec<String>,
    encoded_body: &mut Vec<u8>,
) {
    for resource_span in &mut decoded.resource_spans {
        add_function_resource_attributes(resource_span);
        for scope_span in &mut resource_span.scope_spans {
            let is_lambda = scope_span
                .scope
                .as_ref()
                .map_or(false, |s| is_lambda_instrumentation_scope(&s.name));

            for span in &mut scope_span.spans {
                let invocation_id = match extract_invocation_id(span) {
                    Some(id) if is_lambda || span.kind == SpanKind::Server as i32 => id,
                    _ => {
                        if !is_lambda {
                            extract_http_body_logs(span);
                        }
                        continue;
                    }
                };

                invocation_ids.push(invocation_id.clone());
                span.name = "handler".to_string();
                span.kind = SpanKind::Internal as i32;
                add_event_payload_to_span(span, &invocation_id);
                store_span_ids(span, &invocation_id);
                reparent_to_root_span(span, &invocation_id);
                store_handler_span_data(span, &invocation_id);
            }
        }
    }
    *encoded_body = decoded.encode_to_vec();
}

#[cfg(test)]
mod tests {
    use super::{build_synthetic_trace, SpanKind, StatusCode};
    use crate::state::invocation_data::StoredTrace;
    use crate::state::invocation_entry;
    use hyper::{header, Method};
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue};
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
    use prost::Message;
    use serial_test::serial;

    fn find_attribute<'a>(span: &'a Span, key: &'a str) -> Option<&'a AnyValue> {
        span.attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref())
    }

    /// A minimal API Gateway REST API (v1) proxy integration event.
    const API_GATEWAY_EVENT: &str = r#"{"httpMethod":"GET","path":"/","requestContext":{}}"#;

    fn status_code_of(span: &Span) -> i32 {
        span.status
            .as_ref()
            .map_or(StatusCode::Unset as i32, |s| s.code)
    }

    fn string_attribute(span: &Span, key: &str) -> Option<String> {
        find_attribute(span, key).and_then(|v| match &v.value {
            Some(Value::StringValue(s)) => Some(s.clone()),
            _ => None,
        })
    }

    fn store_event_payload(invocation_id: &str, payload: &str) {
        let payload = payload.to_string();
        invocation_entry::update(invocation_id, |entry| {
            entry.event_payload = Some(payload);
        });
    }

    fn store_trace(invocation_id: &str, trace: StoredTrace) {
        invocation_entry::store_trace_by_id(invocation_id, trace);
    }

    fn take_traces() -> Vec<StoredTrace> {
        invocation_entry::take_all_traces()
    }

    fn snapshot_traces() -> Vec<StoredTrace> {
        invocation_entry::snapshot_all_traces()
    }

    #[test]
    #[serial]
    fn builds_trace_with_event_payload_and_invocation_id() {
        let invocation_id = "inv-test-1";
        store_event_payload(invocation_id, r#"{"foo":"bar"}"#);

        let trace = build_synthetic_trace(invocation_id, Some("CustomError"), None, &[], None)
            .expect("trace should build");

        assert_eq!(trace.method, Method::POST);
        assert_eq!(trace.path_and_query, "/v1/traces");
        assert_eq!(trace.invocation_ids, vec![invocation_id.to_string()]);
        assert_eq!(
            trace
                .headers
                .get(header::CONTENT_TYPE)
                .map(|v| v.to_str().unwrap()),
            Some("application/x-protobuf")
        );

        let decoded = ExportTraceServiceRequest::decode(trace.body.as_slice())
            .expect("should decode otlp payload");
        let span = decoded.resource_spans[0].scope_spans[0].spans[0].clone();

        let invocation_attr = find_attribute(&span, "faas.invocation_id");
        assert_eq!(
            invocation_attr
                .and_then(|v| v.value.as_ref())
                .and_then(|v| match v {
                    Value::StringValue(s) => Some(s),
                    _ => None,
                }),
            Some(&invocation_id.to_string())
        );

        let exception = span
            .events
            .iter()
            .find(|e| e.name == "exception")
            .cloned()
            .expect("exception event exists");
        assert_eq!(exception.attributes.len(), 3);
        let ex_type = exception
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.type")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(ex_type, Some("CustomError".to_string()));
        assert!(
            matches!(span.status.as_ref().map(|s| s.code), Some(c) if c == StatusCode::Error as i32)
        );
    }

    #[test]
    #[serial]
    fn builds_trace_without_event_payload() {
        let invocation_id = "inv-test-2";

        let trace = build_synthetic_trace(invocation_id, Some("error"), None, &[], None)
            .expect("trace should build");

        let decoded = ExportTraceServiceRequest::decode(trace.body.as_slice())
            .expect("should decode otlp payload");
        let span = decoded.resource_spans[0].scope_spans[0].spans[0].clone();

        let exception = span
            .events
            .iter()
            .find(|e| e.name == "exception")
            .cloned()
            .expect("exception event exists");
        let ex_type = exception
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.type")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(ex_type, Some("error".to_string()));
    }

    #[test]
    #[serial]
    fn build_synthetic_trace_does_not_add_status_code_for_non_http_triggers() {
        let invocation_id = "inv-synthetic-sqs-non-http";
        store_event_payload(
            invocation_id,
            r#"{"Records":[{"eventSource":"aws:sqs","body":"hello"}]}"#,
        );

        let trace = build_synthetic_trace(
            invocation_id,
            None,
            Some(r#"{"statusCode": 200, "body": "{\"records_processed\":1}"}"#),
            &[],
            None,
        )
        .expect("trace should build");

        let decoded = ExportTraceServiceRequest::decode(trace.body.as_slice())
            .expect("should decode otlp payload");
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

        assert!(
            !span
                .attributes
                .iter()
                .any(|kv| kv.key == "http.response.status_code"),
            "non-HTTP triggers must not get http.response.status_code in the synthetic trace"
        );
    }

    #[test]
    #[serial]
    fn build_synthetic_trace_adds_status_code_for_api_gateway_trigger() {
        let invocation_id = "inv-synthetic-apigw-http";
        store_event_payload(
            invocation_id,
            r#"{"httpMethod":"GET","path":"/","requestContext":{}}"#,
        );

        let trace = build_synthetic_trace(
            invocation_id,
            None,
            Some(r#"{"statusCode": 200, "body": "ok"}"#),
            &[],
            None,
        )
        .expect("trace should build");

        let decoded = ExportTraceServiceRequest::decode(trace.body.as_slice())
            .expect("should decode otlp payload");
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

        let status_code = span
            .attributes
            .iter()
            .find(|kv| kv.key == "http.response.status_code")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::IntValue(i)) => Some(*i),
                _ => None,
            });
        assert_eq!(status_code, Some(200));
    }

    /// Root cause, now fixed: http.route/dash0.operation.name used to come
    /// back as the literal string "****" for HTTP API v2 events (never for
    /// REST API v1), because the extension's default secret-masking rules
    /// include `.*key.*` (case-insensitive), and only v2's proxy-integration
    /// event has a top-level `routeKey` field — v1 has no key containing
    /// "key" at all. `process_payload` masked `routeKey` before the event
    /// was ever stored as `entry.event_payload`, and HTTP attribute
    /// extraction used to read that already-masked payload. The fix:
    /// extraction now runs on the raw event bytes in
    /// runtime_proxy.rs::validate_and_mangle_next_event, before masking.
    /// This helper reproduces the same event shape as the real bug report.
    fn v2_event_with_masking_prone_route_key() -> &'static str {
        r#"{
            "version": "2.0",
            "routeKey": "POST /",
            "rawPath": "/",
            "rawQueryString": "",
            "requestContext": {
                "domainName": "4dalsvuzw1.execute-api.eu-central-1.amazonaws.com",
                "http": {
                    "method": "POST",
                    "path": "/",
                    "protocol": "HTTP/1.1",
                    "sourceIp": "3.121.127.207"
                },
                "routeKey": "POST /",
                "stage": "$default"
            },
            "body": "{}"
        }"#
    }

    #[test]
    fn masking_the_stored_event_payload_does_corrupt_route_key() {
        // Confirms the precondition the bug depended on: process_payload
        // really does mask routeKey (case-insensitive `.*key.*` match).
        let masked =
            crate::util::truncate::process_payload(v2_event_with_masking_prone_route_key());
        assert!(
            masked.contains("\"****\""),
            "expected routeKey to be masked in the stored payload, got: {masked}"
        );
    }

    #[test]
    fn extracting_from_the_masked_event_payload_no_longer_yields_http_route() {
        // extract_span_attributes_from_event operates on the (masked)
        // entry.event_payload and must no longer derive http.route from it —
        // that responsibility moved to raw-event extraction.
        let masked =
            crate::util::truncate::process_payload(v2_event_with_masking_prone_route_key());
        let attrs = super::extract_span_attributes_from_event(&masked);
        assert!(
            !attrs.iter().any(|kv| kv.key == "http.route"),
            "extract_span_attributes_from_event must not derive http.route from the masked payload"
        );
    }

    #[test]
    fn extracting_from_the_raw_event_yields_the_real_unmasked_route() {
        let (attrs, _span_name) =
            super::extract_raw_event_data(v2_event_with_masking_prone_route_key().as_bytes());

        let route = attrs
            .iter()
            .find(|kv| kv.key == "http.route")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(
            route,
            Some("/".to_string()),
            "extraction from raw event bytes must yield the real route, unaffected by masking"
        );
    }

    /// End-to-end through the raw-event path the runtime proxy uses, so ALB
    /// coverage is wired up and not just present in `http_attributes`.
    #[test]
    fn alb_event_yields_http_attributes_through_the_raw_event_path() {
        let event = r#"{
            "requestContext": {"elb": {"targetGroupArn": "arn:aws:elasticloadbalancing:us-east-1:123456789012:targetgroup/tg/49e9d65c45c6791a"}},
            "httpMethod": "POST",
            "path": "/orders",
            "headers": {
                "host": "lambda-alb-123578498.us-east-1.elb.amazonaws.com",
                "x-forwarded-for": "72.12.164.125",
                "x-forwarded-port": "443",
                "x-forwarded-proto": "https"
            },
            "body": "",
            "isBase64Encoded": false
        }"#;

        let (attrs, _span_name) = super::extract_raw_event_data(event.as_bytes());

        let string_attr = |key: &str| {
            attrs
                .iter()
                .find(|kv| kv.key == key)
                .and_then(|kv| kv.value.as_ref())
                .and_then(|v| match &v.value {
                    Some(Value::StringValue(s)) => Some(s.clone()),
                    _ => None,
                })
        };

        assert_eq!(string_attr("http.request.method"), Some("POST".to_string()));
        assert_eq!(string_attr("url.path"), Some("/orders".to_string()));
        assert_eq!(string_attr("url.scheme"), Some("https".to_string()));
        assert_eq!(
            string_attr("server.address"),
            Some("lambda-alb-123578498.us-east-1.elb.amazonaws.com".to_string())
        );
        assert_eq!(
            string_attr("client.address"),
            Some("72.12.164.125".to_string())
        );
        assert_eq!(string_attr("http.route"), None);
    }

    /// The response-side attributes are gated on the *event* being HTTP, so a
    /// non-HTTP trigger that happens to return a `statusCode` stays untouched.
    #[test]
    fn non_http_events_yield_no_http_attributes() {
        let (attrs, span_name) =
            super::extract_raw_event_data(br#"{"Records": [{"eventSource": "aws:sqs"}]}"#);
        assert!(attrs
            .iter()
            .all(|kv| !kv.key.starts_with("http.") && !kv.key.starts_with("url.")));
        assert!(span_name.is_none());
    }

    fn kafka_record(topic: &str, partition: i64) -> serde_json::Value {
        serde_json::json!({
            "topic": topic, "partition": partition, "offset": 15,
            "timestamp": 1545084650987_i64, "timestampType": "CREATE_TIME",
            "key": "abcDEFghiJKLmnoPQRstuVWXyz1234==", "value": "SGVsbG8=", "headers": []
        })
    }

    fn raw_event_attrs(event: serde_json::Value) -> Vec<KeyValue> {
        super::extract_raw_event_data(event.to_string().as_bytes()).0
    }

    fn attr<'a>(attrs: &'a [KeyValue], key: &str) -> Option<&'a Value> {
        attrs
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| v.value.as_ref())
    }

    fn str_value(s: &str) -> Value {
        Value::StringValue(s.to_string())
    }

    #[test]
    fn msk_event_counts_records_across_partitions() {
        let attrs = raw_event_attrs(serde_json::json!({
            "eventSource": "aws:kafka",
            "eventSourceArn": "arn:aws:kafka:eu-central-1:123456789012:cluster/orders/751d2973-2",
            "bootstrapServers": "b-1.orders.kafka.eu-central-1.amazonaws.com:9092",
            "records": {
                "order-events-0": [kafka_record("order-events", 0), kafka_record("order-events", 0), kafka_record("order-events", 0)],
                "order-events-1": [kafka_record("order-events", 1), kafka_record("order-events", 1)]
            }
        }));

        assert_eq!(attr(&attrs, "faas.trigger"), Some(&str_value("aws:kafka")));
        assert_eq!(attr(&attrs, "messaging.system"), Some(&str_value("kafka")));
        assert_eq!(
            attr(&attrs, "messaging.operation.type"),
            Some(&str_value("process"))
        );
        assert_eq!(
            attr(&attrs, "messaging.destination.name"),
            Some(&str_value("order-events"))
        );
        assert_eq!(
            attr(&attrs, "messaging.batch.message_count"),
            Some(&Value::IntValue(5))
        );
        assert_eq!(
            attr(&attrs, "dash0.faas.record_count"),
            Some(&Value::IntValue(5))
        );
        assert_eq!(
            attr(&attrs, "dash0.faas.trigger_arn"),
            Some(&str_value(
                "arn:aws:kafka:eu-central-1:123456789012:cluster/orders/751d2973-2"
            ))
        );
        assert_eq!(attr(&attrs, "messaging.destination.partition.id"), None);
    }

    #[test]
    fn self_managed_kafka_event_from_one_partition_sets_the_partition_id() {
        let attrs = raw_event_attrs(serde_json::json!({
            "eventSource": "SelfManagedKafka",
            "bootstrapServers": "broker-1:9092,broker-2:9092",
            "records": { "dealer-updates-2": [kafka_record("dealer-updates", 2), kafka_record("dealer-updates", 2)] }
        }));

        assert_eq!(
            attr(&attrs, "faas.trigger"),
            Some(&str_value("SelfManagedKafka"))
        );
        assert_eq!(
            attr(&attrs, "messaging.destination.name"),
            Some(&str_value("dealer-updates"))
        );
        assert_eq!(
            attr(&attrs, "messaging.destination.partition.id"),
            Some(&str_value("2"))
        );
        assert_eq!(
            attr(&attrs, "messaging.batch.message_count"),
            Some(&Value::IntValue(2))
        );
        assert_eq!(attr(&attrs, "dash0.faas.trigger_arn"), None);
    }

    #[test]
    fn kafka_event_with_several_topics_names_no_destination() {
        let attrs = raw_event_attrs(serde_json::json!({
            "eventSource": "SelfManagedKafka",
            "records": { "orders-0": [kafka_record("orders", 0)], "refunds-0": [kafka_record("refunds", 0)] }
        }));

        assert_eq!(
            attr(&attrs, "messaging.batch.message_count"),
            Some(&Value::IntValue(2))
        );
        assert_eq!(attr(&attrs, "messaging.destination.name"), None);
        assert_eq!(attr(&attrs, "messaging.destination.partition.id"), None);
    }

    #[test]
    fn kafka_event_with_one_record_is_still_a_batch() {
        let attrs = raw_event_attrs(serde_json::json!({
            "eventSource": "aws:kafka",
            "records": { "orders-0": [kafka_record("orders", 0)] }
        }));

        assert_eq!(
            attr(&attrs, "messaging.batch.message_count"),
            Some(&Value::IntValue(1))
        );
        assert_eq!(
            attr(&attrs, "dash0.faas.record_count"),
            Some(&Value::IntValue(1))
        );
        assert_eq!(
            attr(&attrs, "messaging.destination.name"),
            Some(&str_value("orders"))
        );
    }

    #[test]
    fn kafka_event_with_incomplete_records_omits_what_it_cannot_derive() {
        let attrs = raw_event_attrs(serde_json::json!({
            "eventSource": "SelfManagedKafka",
            "records": {
                "orders-0": [kafka_record("orders", 0), {"partition": 0, "offset": 1}],
                "broken": "not an array"
            }
        }));
        assert_eq!(
            attr(&attrs, "dash0.faas.record_count"),
            Some(&Value::IntValue(2))
        );
        assert_eq!(attr(&attrs, "messaging.destination.name"), None);

        let attrs =
            raw_event_attrs(serde_json::json!({ "eventSource": "aws:kafka", "records": {} }));
        assert_eq!(
            attr(&attrs, "dash0.faas.record_count"),
            Some(&Value::IntValue(0))
        );
        assert_eq!(
            attr(&attrs, "messaging.batch.message_count"),
            Some(&Value::IntValue(0))
        );
        assert_eq!(attr(&attrs, "messaging.destination.name"), None);

        let attrs = raw_event_attrs(serde_json::json!({ "eventSource": "aws:kafka" }));
        assert_eq!(attr(&attrs, "messaging.system"), Some(&str_value("kafka")));
        assert_eq!(attr(&attrs, "dash0.faas.record_count"), None);
    }

    #[test]
    fn sqs_event_gets_messaging_attributes() {
        let record = serde_json::json!({
            "messageId": "059f36b4", "body": "hello", "eventSource": "aws:sqs",
            "eventSourceARN": "arn:aws:sqs:eu-central-1:123456789012:dealer-orders"
        });
        let attrs = raw_event_attrs(serde_json::json!({ "Records": [record] }));

        assert_eq!(
            attr(&attrs, "messaging.system"),
            Some(&str_value("aws_sqs"))
        );
        assert_eq!(
            attr(&attrs, "messaging.operation.type"),
            Some(&str_value("process"))
        );
        assert_eq!(
            attr(&attrs, "messaging.destination.name"),
            Some(&str_value("dealer-orders"))
        );
        assert_eq!(
            attr(&attrs, "messaging.batch.message_count"),
            Some(&Value::IntValue(1))
        );
        assert_eq!(attr(&attrs, "messaging.destination.partition.id"), None);
        assert_eq!(
            attr(&attrs, "messaging.operation.name"),
            Some(&str_value("process"))
        );
        assert_eq!(
            attr(&attrs, "faas.trigger"),
            None,
            "set by the masked-payload path"
        );

        let other = serde_json::json!({
            "messageId": "2", "body": "x", "eventSource": "aws:sqs",
            "eventSourceARN": "arn:aws:sqs:eu-central-1:123456789012:other-queue"
        });
        let mixed = raw_event_attrs(serde_json::json!({ "Records": [record, other] }));
        assert_eq!(attr(&mixed, "messaging.destination.name"), None);
        assert_eq!(
            attr(&mixed, "messaging.batch.message_count"),
            Some(&Value::IntValue(2))
        );
    }

    #[test]
    fn sns_event_is_not_a_batch() {
        let attrs = raw_event_attrs(serde_json::json!({ "Records": [{
            "EventSource": "aws:sns",
            "Sns": { "TopicArn": "arn:aws:sns:us-east-1:123456789012:order-events", "Message": "hi" }
        }]}));

        assert_eq!(
            attr(&attrs, "messaging.system"),
            Some(&str_value("aws.sns"))
        );
        assert_eq!(
            attr(&attrs, "messaging.destination.name"),
            Some(&str_value("order-events"))
        );
        assert_eq!(attr(&attrs, "messaging.batch.message_count"), None);
    }

    #[test]
    fn kinesis_event_names_stream_and_shard_only_when_shared() {
        let record = |shard: &str| {
            serde_json::json!({
                "eventSource": "aws:kinesis",
                "eventID": format!("{shard}:49590338271490256608559692538361571095921575989136588898"),
                "eventSourceARN": "arn:aws:kinesis:us-east-2:123456789012:stream/lambda-stream",
                "kinesis": { "data": "SGVsbG8=" }
            })
        };
        let attrs = raw_event_attrs(serde_json::json!({ "Records": [
            record("shardId-000000000006"), record("shardId-000000000006")
        ]}));
        assert_eq!(
            attr(&attrs, "messaging.system"),
            Some(&str_value("aws.kinesis"))
        );
        assert_eq!(
            attr(&attrs, "messaging.destination.name"),
            Some(&str_value("lambda-stream"))
        );
        assert_eq!(
            attr(&attrs, "messaging.destination.partition.id"),
            Some(&str_value("shardId-000000000006"))
        );
        assert_eq!(
            attr(&attrs, "messaging.batch.message_count"),
            Some(&Value::IntValue(2))
        );

        let attrs = raw_event_attrs(serde_json::json!({ "Records": [
            record("shardId-000000000006"), record("shardId-000000000007")
        ]}));
        assert_eq!(attr(&attrs, "messaging.destination.partition.id"), None);
    }

    #[test]
    fn non_messaging_records_get_no_messaging_attributes() {
        let attrs = raw_event_attrs(serde_json::json!({ "Records": [
            { "eventSource": "aws:dynamodb", "eventSourceARN": "arn:aws:dynamodb:us-east-1:1:table/t/stream/x" }
        ]}));
        assert!(attrs.iter().all(|kv| !kv.key.starts_with("messaging.")));
    }

    fn make_span_with_invocation(invocation_id: &str) -> Span {
        Span {
            attributes: vec![KeyValue {
                key: "faas.invocation_id".to_string(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(invocation_id.to_string())),
                }),
            }],
            ..Default::default()
        }
    }

    fn make_request_with_scope(name: &str, span: Span) -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource::default()),
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: name.to_string(),
                        ..Default::default()
                    }),
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    #[test]
    #[serial]
    fn build_synthetic_trace_uses_existing_trace_and_parent_ids() {
        take_traces();
        let invocation_id = "inv-trace-copy";
        let trace_id = vec![1u8; 16];
        let parent_span_id = vec![2u8; 8];
        let mut span = make_span_with_invocation(invocation_id);
        span.trace_id = trace_id.clone();
        span.span_id = vec![3u8; 8];
        span.parent_span_id = parent_span_id.clone();

        let request = make_request_with_scope("opentelemetry.instrumentation.aws_lambda", span);
        let trace = StoredTrace {
            method: Method::POST,
            path_and_query: "/v1/traces".to_string(),
            headers: hyper::HeaderMap::new(),
            body: request.encode_to_vec(),
            invocation_ids: vec![invocation_id.to_string()],
            contains_handler_span: false,
        };
        store_trace(invocation_id, trace);

        let traces = snapshot_traces();
        let synthetic =
            build_synthetic_trace(invocation_id, Some("CopiedError"), None, &traces, None)
                .expect("trace should build");

        let decoded = ExportTraceServiceRequest::decode(synthetic.body.as_slice())
            .expect("decode synthetic trace");
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(span.trace_id, trace_id);
        assert_eq!(span.span_id, parent_span_id);
    }

    #[test]
    #[serial]
    fn process_trace_request_adds_event_payload() {
        let invocation_id = "inv-process-1";
        store_event_payload(invocation_id, r#"{"test":"data"}"#);

        let span = make_span_with_invocation(invocation_id);
        let mut request = make_request_with_scope("opentelemetry.instrumentation.aws_lambda", span);
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        assert_eq!(invocation_ids, vec![invocation_id.to_string()]);
        assert!(!encoded_body.is_empty(), "encoded_body should be updated");
    }

    #[test]
    #[serial]
    fn process_trace_request_recognizes_go_otellambda_handler_span() {
        let invocation_id = "inv-process-go";
        store_event_payload(invocation_id, r#"{"test":"data"}"#);

        let span = make_span_with_invocation(invocation_id);
        let mut request = make_request_with_scope(
            "go.opentelemetry.io/contrib/instrumentation/github.com/aws/aws-lambda-go/otellambda",
            span,
        );
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        assert_eq!(invocation_ids, vec![invocation_id.to_string()]);
        let span = &request.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(span.name, "handler");
    }

    #[test]
    #[serial]
    fn process_trace_request_reparents_even_without_preexisting_root_span_id() {
        let invocation_id = "inv-process-parent-env";
        store_event_payload(invocation_id, r#"{"test":"data"}"#);

        let mut span = make_span_with_invocation(invocation_id);
        span.parent_span_id = vec![0xBB; 8];

        let mut request = make_request_with_scope("opentelemetry.instrumentation.aws_lambda", span);
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        let span = &request.resource_spans[0].scope_spans[0].spans[0];
        assert_ne!(
            span.parent_span_id,
            vec![0xBB; 8],
            "parent_span_id should be reparented to root_span_id"
        );

        // root_span_id should have been lazily created and stored
        let root_span_id = invocation_entry::get_root_span_id(invocation_id)
            .expect("root_span_id should be set after reparenting");
        let expected_parent = hex::decode(&root_span_id).unwrap();
        assert_eq!(span.parent_span_id, expected_parent);
    }

    #[test]
    #[serial]
    fn reparent_to_root_span_skipped_when_xray_enabled() {
        let invocation_id = "inv-xray-reparent";
        store_event_payload(invocation_id, r#"{"test":"data"}"#);

        let original_parent = vec![0xBB; 8];
        let mut span = make_span_with_invocation(invocation_id);
        span.parent_span_id = original_parent.clone();

        std::env::set_var("DASH0_XRAY_TRACES_ENABLED", "true");

        let mut request = make_request_with_scope("opentelemetry.instrumentation.aws_lambda", span);
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        let span = &request.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(
            span.parent_span_id, original_parent,
            "parent_span_id should not be reparented when xray traces are enabled"
        );

        std::env::remove_var("DASH0_XRAY_TRACES_ENABLED");
    }

    #[test]
    #[serial]
    fn process_trace_request_stores_invocation_span_ids() {
        let invocation_id = "inv-process-3";
        let trace_id = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let span_id = vec![1u8, 2, 3, 4, 5, 6, 7, 8];

        let mut span = make_span_with_invocation(invocation_id);
        span.trace_id = trace_id.clone();
        span.span_id = span_id.clone();

        let mut request = make_request_with_scope("opentelemetry.instrumentation.aws_lambda", span);
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        // Verify the span IDs were stored
        let stored = invocation_entry::get(invocation_id);
        assert!(stored.is_some(), "invocation span IDs should be stored");

        let stored = stored.unwrap();
        let expected_trace_id = trace_id
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();
        let expected_span_id = span_id
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();

        assert_eq!(stored.trace_id.unwrap(), expected_trace_id);
        assert_eq!(stored.span_id.unwrap(), expected_span_id);
    }

    /// The receiver marks a request as carrying the handler span (and keeps it
    /// buffered until the invocation ends) only when this returns invocation
    /// IDs. A child span that also has faas.invocation_id must not count.
    #[test]
    #[serial]
    fn process_trace_request_reports_ids_only_for_handler_scope() {
        let invocation_id = "inv-child-scope";
        let mut request = make_request_with_scope(
            "io.opentelemetry.aws-sdk-2.2",
            make_span_with_invocation(invocation_id),
        );
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();
        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);
        assert!(invocation_ids.is_empty());

        let mut request = make_request_with_scope(
            "io.opentelemetry.aws-lambda-events-2.2",
            make_span_with_invocation(invocation_id),
        );
        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);
        assert_eq!(invocation_ids, vec![invocation_id.to_string()]);
        invocation_entry::remove(invocation_id);
    }

    #[test]
    #[serial]
    fn process_trace_request_no_modifications_still_encodes() {
        let invocation_id = "inv-process-5";

        // Don't store any event payload or return payload
        let span = make_span_with_invocation(invocation_id);
        let mut request = make_request_with_scope("opentelemetry.instrumentation.aws_lambda", span);
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        assert_eq!(invocation_ids, vec![invocation_id.to_string()]);
        assert!(
            !encoded_body.is_empty(),
            "encoded_body should always be set"
        );
    }

    #[test]
    #[serial]
    fn process_trace_request_ignores_non_lambda_scopes() {
        let invocation_id = "inv-process-6";
        store_event_payload(invocation_id, r#"{"test":"data"}"#);

        let span = make_span_with_invocation(invocation_id);
        let mut request = make_request_with_scope("other.instrumentation.scope", span);
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        assert!(
            invocation_ids.is_empty(),
            "invocation_ids should remain empty for non-lambda scopes"
        );
    }

    /// In-code instrumentations have no fixed scope: Go's otellambda uses its
    /// module path, and a Rust function's tracer is usually named after its crate.
    #[test]
    #[serial]
    fn process_trace_request_recognizes_server_handler_span_in_any_scope() {
        for (invocation_id, scope) in [
            (
                "inv-any-scope-go",
                "go.opentelemetry.io/contrib/instrumentation/github.com/aws/aws-lambda-go/otellambda",
            ),
            ("inv-any-scope-rust", "checkout"),
        ] {
            store_event_payload(invocation_id, r#"{"test":"data"}"#);
            let mut span = make_span_with_invocation(invocation_id);
            span.kind = SpanKind::Server as i32;
            span.span_id = vec![0xCC; 8];
            let mut request = make_request_with_scope(scope, span);
            let mut invocation_ids = Vec::new();
            let mut encoded_body = Vec::new();

            super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

            assert_eq!(invocation_ids, vec![invocation_id.to_string()], "{scope}");
            let span = &request.resource_spans[0].scope_spans[0].spans[0];
            assert_eq!(span.name, "handler", "{scope}");
            assert_eq!(span.kind, SpanKind::Internal as i32, "{scope}");
            assert_eq!(
                invocation_entry::get_span_id(invocation_id),
                Some("cc".repeat(8)),
                "{scope}"
            );
            invocation_entry::remove(invocation_id);
        }
    }

    /// Outside the Lambda instrumentation scopes, only a SERVER span is the
    /// handler span: a CLIENT child span carrying faas.invocation_id is not.
    #[test]
    #[serial]
    fn process_trace_request_ignores_non_server_spans_in_other_scopes() {
        let invocation_id = "inv-any-scope-client";
        let mut span = make_span_with_invocation(invocation_id);
        span.kind = SpanKind::Client as i32;
        let mut request = make_request_with_scope("checkout", span);
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        assert!(invocation_ids.is_empty());
        assert_ne!(
            request.resource_spans[0].scope_spans[0].spans[0].name,
            "handler"
        );
        invocation_entry::remove(invocation_id);
    }

    fn string_key_value(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.to_string())),
            }),
        }
    }

    fn values_of<'a>(attributes: &'a [KeyValue], key: &str) -> Vec<&'a Value> {
        attributes
            .iter()
            .filter(|kv| kv.key == key)
            .filter_map(|kv| kv.value.as_ref().and_then(|v| v.value.as_ref()))
            .collect()
    }

    #[test]
    #[serial]
    fn function_resource_attributes_keep_existing_resource_values() {
        use crate::otlp::attributes::{CLOUD_ACCOUNT_ID, CLOUD_RESOURCE_ID};

        crate::state::global::reset_for_tests();
        crate::state::global::store_account_id("999988887777");
        crate::state::global::store_function_arn(
            "arn:aws:lambda:us-east-1:999988887777:function:from-global",
        );

        let mut request = make_request_with_scope("checkout", Span::default());
        request.resource_spans[0].resource = Some(Resource {
            attributes: vec![
                string_key_value(CLOUD_ACCOUNT_ID, "preexisting-account"),
                string_key_value(CLOUD_RESOURCE_ID, "preexisting-arn"),
            ],
            ..Default::default()
        });

        super::process_trace_request(&mut request, &mut Vec::new(), &mut Vec::new());

        let resource = request.resource_spans[0].resource.as_ref().unwrap();
        assert_eq!(
            values_of(&resource.attributes, CLOUD_ACCOUNT_ID),
            vec![&Value::StringValue("preexisting-account".to_string())]
        );
        assert_eq!(
            values_of(&resource.attributes, CLOUD_RESOURCE_ID),
            vec![&Value::StringValue("preexisting-arn".to_string())]
        );

        crate::state::global::reset_for_tests();
    }

    #[test]
    #[serial]
    fn function_resource_attributes_go_on_the_resource_not_the_spans() {
        use crate::otlp::attributes::{CLOUD_ACCOUNT_ID, CLOUD_RESOURCE_ID};

        crate::state::global::reset_for_tests();
        crate::state::global::store_account_id("111122223333");
        crate::state::global::store_function_arn(
            "arn:aws:lambda:us-east-1:111122223333:function:added",
        );

        let mut request = make_request_with_scope("checkout", Span::default());
        let mut without_resource = make_request_with_scope("checkout", Span::default());
        without_resource.resource_spans[0].resource = None;
        request
            .resource_spans
            .extend(without_resource.resource_spans);

        super::process_trace_request(&mut request, &mut Vec::new(), &mut Vec::new());

        for resource_span in &request.resource_spans {
            let resource = resource_span.resource.as_ref().unwrap();
            assert_eq!(
                values_of(&resource.attributes, CLOUD_ACCOUNT_ID),
                vec![&Value::StringValue("111122223333".to_string())]
            );
            assert_eq!(
                values_of(&resource.attributes, CLOUD_RESOURCE_ID),
                vec![&Value::StringValue(
                    "arn:aws:lambda:us-east-1:111122223333:function:added".to_string()
                )]
            );
            let span = &resource_span.scope_spans[0].spans[0];
            assert!(find_attribute(span, CLOUD_ACCOUNT_ID).is_none());
            assert!(find_attribute(span, CLOUD_RESOURCE_ID).is_none());
        }

        crate::state::global::reset_for_tests();
    }

    #[test]
    #[serial]
    fn process_trace_request_updates_encoded_body_correctly() {
        let invocation_id = "inv-process-7";
        store_event_payload(invocation_id, r#"{"test":"data"}"#);

        let span = make_span_with_invocation(invocation_id);
        let mut request = make_request_with_scope("opentelemetry.instrumentation.aws_lambda", span);
        let mut invocation_ids = Vec::new();
        let mut encoded_body = Vec::new();

        super::process_trace_request(&mut request, &mut invocation_ids, &mut encoded_body);

        // Verify the encoded body can be decoded and matches the request
        let decoded = ExportTraceServiceRequest::decode(encoded_body.as_slice())
            .expect("encoded_body should be valid OTLP");

        assert_eq!(decoded.resource_spans.len(), request.resource_spans.len());
        let decoded_span = &decoded.resource_spans[0].scope_spans[0].spans[0];
        let request_span = &request.resource_spans[0].scope_spans[0].spans[0];

        assert_eq!(decoded_span.attributes.len(), request_span.attributes.len());
    }

    #[test]
    #[serial]
    fn builds_trace_with_error_from_return_value() {
        let invocation_id = "inv-error-json";
        let error_json = r#"{"errorMessage": "Something went wrong", "errorType": "ValueError", "requestId": "123", "stackTrace": ["line1\n", "line2\n"]}"#;

        let trace = build_synthetic_trace(invocation_id, None, Some(error_json), &[], None)
            .expect("trace should build");

        let decoded = ExportTraceServiceRequest::decode(trace.body.as_slice())
            .expect("should decode otlp payload");
        let span = decoded.resource_spans[0].scope_spans[0].spans[0].clone();

        let exception = span
            .events
            .iter()
            .find(|e| e.name == "exception")
            .cloned()
            .expect("exception event exists");

        let ex_type = exception
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.type")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(ex_type, Some("ValueError".to_string()));

        let ex_message = exception
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.message")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(ex_message, Some("Something went wrong".to_string()));

        let ex_stack = exception
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.stacktrace")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(ex_stack, Some("line1\nline2\n".to_string()));
    }

    #[test]
    fn create_exception_event_with_error_type() {
        let error_type = Some("MyError");
        let return_value = None;
        let now = 123456789;

        let (event, err_type) = super::create_exception_event(error_type, return_value, now)
            .expect("should create event");

        assert_eq!(err_type, "MyError");

        assert_eq!(event.name, "exception");
        assert_eq!(event.time_unix_nano, now);

        let type_attr = event
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.type")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(type_attr, Some("MyError".to_string()));
    }

    #[test]
    fn create_exception_event_from_return_value() {
        let error_type = None;
        let return_value = Some(
            r#"{"errorMessage": "ReturnError", "errorType": "ReturnType", "stackTrace": ["stack1", "stack2"]}"#,
        );
        let now = 987654321;

        let (event, err_type) = super::create_exception_event(error_type, return_value, now)
            .expect("should create event");

        assert_eq!(err_type, "ReturnType");

        assert_eq!(event.name, "exception");
        assert_eq!(event.time_unix_nano, now);

        let type_attr = event
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.type")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(type_attr, Some("ReturnType".to_string()));

        let msg_attr = event
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.message")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(msg_attr, Some("ReturnError".to_string()));

        let stack_attr = event
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.stacktrace")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(stack_attr, Some("stack1stack2".to_string()));
    }

    /// The SERVER span the extension builds copies the handler span's status
    /// and attributes, so it follows the same rule.
    #[test]
    #[serial]
    fn server_span_follows_handler_status() {
        for (status_code, expect_error) in [(404, false), (500, true)] {
            let invocation_id = format!("inv-server-span-{status_code}");
            store_event_payload(&invocation_id, API_GATEWAY_EVENT);
            let mut span = make_span_with_invocation(&invocation_id);
            span.trace_id = vec![0xCD; 16];
            span.span_id = vec![0xAB; 8];
            store_lambda_trace(&invocation_id, span);
            invocation_entry::update(&invocation_id, |entry| {
                entry.trace_id = Some("cd".repeat(16));
                entry.root_span_id = Some("ef".repeat(8));
                entry.start_time = 1.0;
            });

            let return_value = format!(r#"{{"statusCode": {status_code}}}"#);
            super::apply_return_value_error_to_stored_traces(&invocation_id, &return_value);

            let trace = crate::otlp::span_creation::create_spans(&invocation_id, true, false)
                .expect("should build the SERVER span");
            let decoded = ExportTraceServiceRequest::decode(trace.body.as_slice()).unwrap();
            let server = decoded.resource_spans[0].scope_spans[0]
                .spans
                .iter()
                .find(|s| s.kind == SpanKind::Server as i32)
                .expect("SERVER span");
            if expect_error {
                assert_eq!(status_code_of(server), StatusCode::Error as i32);
                assert_eq!(
                    string_attribute(server, "error.type"),
                    Some("500".to_string())
                );
            } else {
                assert_eq!(status_code_of(server), StatusCode::Unset as i32);
                assert_eq!(string_attribute(server, "error.type"), None);
            }
            assert!(find_attribute(server, "http.response.status_code").is_some());
            invocation_entry::remove(&invocation_id);
        }
    }

    /// The synthetic handler span follows the same status rule as the SDK's.
    #[test]
    #[serial]
    fn build_synthetic_trace_derives_status_from_http_status_code() {
        let sqs_event = r#"{"Records":[{"eventSource":"aws:sqs","body":"hello"}]}"#;
        for (event, status_code, expect_error) in [
            (API_GATEWAY_EVENT, 500, true),
            (API_GATEWAY_EVENT, 404, false),
            (sqs_event, 500, false),
        ] {
            let invocation_id = format!("inv-synthetic-{status_code}-{expect_error}");
            store_event_payload(&invocation_id, event);
            let return_value =
                format!(r#"{{"statusCode": {status_code}, "body": "Internal Server Error"}}"#);

            let trace = build_synthetic_trace(&invocation_id, None, Some(&return_value), &[], None)
                .expect("should build synthetic trace");
            let decoded = ExportTraceServiceRequest::decode(trace.body.as_slice()).unwrap();
            let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

            if expect_error {
                let status = span.status.as_ref().expect("status should be set");
                assert_eq!(status.code, StatusCode::Error as i32, "{invocation_id}");
                assert_eq!(status.message, status_code.to_string());
                assert_eq!(
                    string_attribute(span, "error.type"),
                    Some(status_code.to_string())
                );
                let exception = &span.events[0];
                assert_eq!(exception.name, "exception");
                assert_eq!(exception.time_unix_nano, span.end_time_unix_nano);
                let attr = |key: &str| {
                    exception
                        .attributes
                        .iter()
                        .find(|kv| kv.key == key)
                        .and_then(|kv| kv.value.as_ref())
                        .and_then(|v| match &v.value {
                            Some(Value::StringValue(s)) => Some(s.clone()),
                            _ => None,
                        })
                };
                assert_eq!(attr("exception.type"), Some(status_code.to_string()));
                assert_eq!(
                    attr("exception.message"),
                    Some("Internal Server Error".to_string())
                );
                assert_eq!(attr("exception.escaped"), Some("False".to_string()));
            } else {
                assert_eq!(
                    status_code_of(span),
                    StatusCode::Unset as i32,
                    "{invocation_id}"
                );
                assert!(span.events.is_empty(), "{invocation_id}");
                assert_eq!(
                    string_attribute(span, "error.type"),
                    None,
                    "{invocation_id}"
                );
            }
            invocation_entry::remove(&invocation_id);
        }
    }

    /// An unhandled error wins over the response status code.
    #[test]
    #[serial]
    fn build_synthetic_trace_prefers_unhandled_error_over_status_code() {
        let invocation_id = "inv-synthetic-timeout-with-500";
        store_event_payload(invocation_id, API_GATEWAY_EVENT);
        let trace = build_synthetic_trace(
            invocation_id,
            Some("timeout"),
            Some(r#"{"statusCode": 500}"#),
            &[],
            None,
        )
        .expect("should build synthetic trace");
        let decoded = ExportTraceServiceRequest::decode(trace.body.as_slice()).unwrap();
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(span.status.as_ref().unwrap().message, "timeout");
        assert_eq!(span.events.len(), 1);
        assert_eq!(string_attribute(span, "error.type"), None);
        invocation_entry::remove(invocation_id);
    }

    // --- get_trace_span_ids tests ---

    fn build_stored_trace_with_ids(
        invocation_id: &str,
        trace_id: Vec<u8>,
        span_id: Vec<u8>,
        parent_span_id: Vec<u8>,
    ) -> StoredTrace {
        let span = Span {
            trace_id,
            span_id,
            parent_span_id,
            ..Default::default()
        };
        let request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        StoredTrace {
            method: Method::POST,
            path_and_query: "/v1/traces".to_string(),
            headers: hyper::HeaderMap::new(),
            body: request.encode_to_vec(),
            invocation_ids: vec![invocation_id.to_string()],
            contains_handler_span: false,
        }
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_from_existing_trace() {
        let invocation_id = "inv-ids-from-trace";
        let trace_id = vec![0xAA; 16];
        let span_id = vec![0xBB; 8];
        let parent_span_id = vec![0xCC; 8];

        let stored_trace = build_stored_trace_with_ids(
            invocation_id,
            trace_id.clone(),
            span_id.clone(),
            parent_span_id.clone(),
        );

        let (got_trace, got_span) = super::get_trace_span_ids(invocation_id, &[stored_trace]);

        assert_eq!(got_trace, trace_id);
        // span_id is taken from the existing span's parent_span_id
        assert_eq!(got_span, parent_span_id);
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_from_stored_entry() {
        let invocation_id = "inv-ids-from-entry";
        let trace_id_hex = "aa".repeat(16);
        let span_id_hex = "bb".repeat(8);

        invocation_entry::update(invocation_id, |entry| {
            entry.trace_id = Some(trace_id_hex.clone());
            entry.span_id = Some(span_id_hex.clone());
        });

        let (got_trace, got_span) = super::get_trace_span_ids(invocation_id, &[]);

        assert_eq!(hex::encode(&got_trace), trace_id_hex);
        assert_eq!(hex::encode(&got_span), span_id_hex);
    }

    /// Timeout path: the child spans were flushed early, so they are no longer
    /// buffered when the synthetic handler span is built. It must still use the
    /// trace ID and parent span ID they point to, not the X-Ray/hash fallback.
    #[test]
    #[serial]
    fn synthetic_handler_span_parents_child_spans_flushed_early() {
        let invocation_id = "inv-flushed-early";
        invocation_entry::remove(invocation_id);
        // X-Ray header handling already stored a different span id.
        invocation_entry::update(invocation_id, |entry| {
            entry.trace_id = Some("dd".repeat(16));
            entry.span_id = Some("ee".repeat(8));
        });
        let trace_id = vec![0xAA; 16];
        let handler_span_id = vec![0xCC; 8];
        invocation_entry::store_trace_by_id(
            invocation_id,
            build_stored_trace_with_ids(
                invocation_id,
                trace_id.clone(),
                vec![0xBB; 8],
                handler_span_id.clone(),
            ),
        );

        // Early flush while the invocation runs.
        let flushed = invocation_entry::take_flushable_traces();
        super::remember_flushed_span_ids(invocation_id, &flushed);

        let synthetic = build_synthetic_trace(invocation_id, Some("timeout"), None, &[], None)
            .expect("synthetic trace");
        invocation_entry::remove(invocation_id);
        let span = ExportTraceServiceRequest::decode(synthetic.body.as_slice())
            .unwrap()
            .resource_spans[0]
            .scope_spans[0]
            .spans[0]
            .clone();
        assert_eq!(span.trace_id, trace_id);
        assert_eq!(span.span_id, handler_span_id);
    }

    #[test]
    #[serial]
    fn synthetic_trace_ends_at_the_given_end_time() {
        // Arrange
        let invocation_id = "inv-synthetic-end-time";
        invocation_entry::update(invocation_id, |entry| entry.start_time = 1_000.0);

        // Act
        let trace = build_synthetic_trace(
            invocation_id,
            Some("timeout"),
            None,
            &[],
            Some(1_020_000_000),
        )
        .expect("synthetic trace");
        invocation_entry::remove(invocation_id);

        // Assert
        let span = ExportTraceServiceRequest::decode(trace.body.as_slice())
            .unwrap()
            .resource_spans[0]
            .scope_spans[0]
            .spans[0]
            .clone();
        assert_eq!(span.start_time_unix_nano, 1_000_000_000);
        assert_eq!(span.end_time_unix_nano, 1_020_000_000);
        assert_eq!(span.events[0].time_unix_nano, 1_020_000_000);
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_falls_back_to_hash() {
        let invocation_id = "inv-ids-hash-fallback";
        // No traces, no stored entry → should generate from hash
        let (got_trace, got_span) = super::get_trace_span_ids(invocation_id, &[]);

        let expected_trace = crate::util::parsers::get_trace_id_from_invocation_id(invocation_id);
        let expected_span = crate::util::parsers::get_span_id_from_invocation_id(invocation_id);

        assert_eq!(got_trace, expected_trace);
        assert_eq!(got_span, expected_span);
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_trace_overrides_stored_entry() {
        let invocation_id = "inv-ids-trace-wins";
        let trace_trace_id = vec![0x11; 16];
        let trace_parent_span_id = vec![0x22; 8];

        // Store different IDs in the invocation entry
        invocation_entry::update(invocation_id, |entry| {
            entry.trace_id = Some("ff".repeat(16));
            entry.span_id = Some("ee".repeat(8));
            entry.parent_span_id = Some("dd".repeat(8));
        });

        let stored_trace = build_stored_trace_with_ids(
            invocation_id,
            trace_trace_id.clone(),
            vec![0x33; 8], // span's own span_id (not used directly)
            trace_parent_span_id.clone(),
        );

        let (got_trace, got_span) = super::get_trace_span_ids(invocation_id, &[stored_trace]);

        // trace_id and span_id should come from the existing trace, not the stored entry
        assert_eq!(got_trace, trace_trace_id);
        assert_eq!(got_span, trace_parent_span_id);
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_skips_non_matching_traces() {
        let invocation_id = "inv-ids-no-match";
        let other_trace = build_stored_trace_with_ids(
            "other-invocation",
            vec![0xAA; 16],
            vec![0xBB; 8],
            vec![0xCC; 8],
        );

        let (got_trace, got_span) = super::get_trace_span_ids(invocation_id, &[other_trace]);

        // Should fall through to hash-based generation
        let expected_trace = crate::util::parsers::get_trace_id_from_invocation_id(invocation_id);
        let expected_span = crate::util::parsers::get_span_id_from_invocation_id(invocation_id);

        assert_eq!(got_trace, expected_trace);
        assert_eq!(got_span, expected_span);
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_updates_invocation_entry() {
        let invocation_id = "inv-ids-updates-entry";
        let trace_id = vec![0xDE; 16];
        let parent_span_id = vec![0xAD; 8];

        let stored_trace = build_stored_trace_with_ids(
            invocation_id,
            trace_id.clone(),
            vec![0xFF; 8],
            parent_span_id.clone(),
        );

        super::get_trace_span_ids(invocation_id, &[stored_trace]);

        let entry = invocation_entry::get(invocation_id).expect("entry should exist after call");
        assert_eq!(entry.trace_id.unwrap(), hex::encode(&trace_id));
        assert_eq!(entry.span_id.unwrap(), hex::encode(&parent_span_id));
    }

    fn build_stored_trace_with_multiple_spans(
        invocation_id: &str,
        spans: Vec<Span>,
    ) -> StoredTrace {
        let request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        StoredTrace {
            method: Method::POST,
            path_and_query: "/v1/traces".to_string(),
            headers: hyper::HeaderMap::new(),
            body: request.encode_to_vec(),
            invocation_ids: vec![invocation_id.to_string()],
            contains_handler_span: false,
        }
    }

    #[test]
    #[serial]
    fn get_trace_span_ids_finds_root_span_with_two_levels() {
        let invocation_id = "inv-ids-two-levels";
        let trace_id = vec![0xAA; 16];
        let root_parent_span_id = vec![0x11; 8]; // the missing span we want to find
        let root_span_id = vec![0x22; 8];
        let child_span_id = vec![0x33; 8];

        // Root span: parent is the missing synthetic span
        let root_span = Span {
            trace_id: trace_id.clone(),
            span_id: root_span_id.clone(),
            parent_span_id: root_parent_span_id.clone(),
            ..Default::default()
        };
        // Child span: parent is the root span
        let child_span = Span {
            trace_id: trace_id.clone(),
            span_id: child_span_id.clone(),
            parent_span_id: root_span_id.clone(),
            ..Default::default()
        };

        // Put child first to ensure we don't just pick the first span
        let stored_trace =
            build_stored_trace_with_multiple_spans(invocation_id, vec![child_span, root_span]);

        let (got_trace, got_span) = super::get_trace_span_ids(invocation_id, &[stored_trace]);

        assert_eq!(got_trace, trace_id);
        assert_eq!(
            got_span, root_parent_span_id,
            "should return the parent_span_id of the root span (the missing one)"
        );
    }

    // --- extract_span_attributes_from_event tests ---

    fn find_extracted_attr<'a>(attrs: &'a [KeyValue], key: &str) -> Option<&'a AnyValue> {
        attrs
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref())
    }

    fn get_string_attr(attrs: &[KeyValue], key: &str) -> Option<String> {
        find_extracted_attr(attrs, key).and_then(|v| match &v.value {
            Some(Value::StringValue(s)) => Some(s.clone()),
            _ => None,
        })
    }

    fn get_int_attr(attrs: &[KeyValue], key: &str) -> Option<i64> {
        find_extracted_attr(attrs, key).and_then(|v| match &v.value {
            Some(Value::IntValue(i)) => Some(*i),
            _ => None,
        })
    }

    #[test]
    fn extract_span_attributes_json_without_records() {
        let attrs = super::extract_span_attributes_from_event(r#"{"key":"value"}"#);
        assert!(attrs.is_empty());
        assert!(find_extracted_attr(&attrs, "dash0.faas.record_count").is_none());
    }

    #[test]
    fn extract_span_attributes_empty_records() {
        let attrs = super::extract_span_attributes_from_event(r#"{"Records":[]}"#);
        assert_eq!(get_int_attr(&attrs, "dash0.faas.record_count"), Some(0));
        assert!(find_extracted_attr(&attrs, "faas.trigger").is_none());
        assert!(find_extracted_attr(&attrs, "dash0.faas.trigger_arn").is_none());
    }

    #[test]
    fn extract_span_attributes_sqs_event() {
        let payload = r#"{"Records":[{"eventSource":"aws:sqs","eventSourceARN":"arn:aws:sqs:us-east-1:123:my-queue","body":"hello"},{"eventSource":"aws:sqs","body":"world"}]}"#;
        let attrs = super::extract_span_attributes_from_event(payload);
        assert_eq!(get_int_attr(&attrs, "dash0.faas.record_count"), Some(2));
        assert_eq!(
            get_string_attr(&attrs, "faas.trigger"),
            Some("aws:sqs".to_string())
        );
        assert_eq!(
            get_string_attr(&attrs, "dash0.faas.trigger_arn"),
            Some("arn:aws:sqs:us-east-1:123:my-queue".to_string())
        );
    }

    #[test]
    fn extract_span_attributes_sns_event() {
        let payload = r#"{"Records":[{"EventSource":"aws:sns","Sns":{"TopicArn":"arn:aws:sns:us-east-1:123:my-topic","Message":"hello"}}]}"#;
        let attrs = super::extract_span_attributes_from_event(payload);
        assert_eq!(get_int_attr(&attrs, "dash0.faas.record_count"), Some(1));
        assert_eq!(
            get_string_attr(&attrs, "faas.trigger"),
            Some("aws:sns".to_string())
        );
        assert_eq!(
            get_string_attr(&attrs, "dash0.faas.trigger_arn"),
            Some("arn:aws:sns:us-east-1:123:my-topic".to_string())
        );
    }

    #[test]
    fn extract_span_attributes_record_without_source_or_arn() {
        let payload = r#"{"Records":[{"body":"data"}]}"#;
        let attrs = super::extract_span_attributes_from_event(payload);
        assert_eq!(get_int_attr(&attrs, "dash0.faas.record_count"), Some(1));
        assert!(find_extracted_attr(&attrs, "faas.trigger").is_none());
        assert!(find_extracted_attr(&attrs, "dash0.faas.trigger_arn").is_none());
    }

    #[test]
    fn extract_span_attributes_eventbridge_event() {
        let payload = r#"{"version":"0","source":"aws.ec2","detail-type":"EC2 Instance State-change Notification","account":"123456789012","region":"us-east-1","detail":{}}"#;
        let attrs = super::extract_span_attributes_from_event(payload);
        assert_eq!(
            get_string_attr(&attrs, "faas.trigger"),
            Some("aws:event_bridge".to_string())
        );
        assert_eq!(
            get_string_attr(&attrs, "dash0.faas.event_bridge_source"),
            Some("aws.ec2".to_string())
        );
        assert_eq!(
            get_string_attr(&attrs, "dash0.faas.event_bridge_detail_type"),
            Some("EC2 Instance State-change Notification".to_string())
        );
        assert!(find_extracted_attr(&attrs, "dash0.faas.record_count").is_none());
    }

    #[test]
    fn extract_span_attributes_eventbridge_not_detected_with_records() {
        // If Records is present, it should be treated as a Records-based event, not EventBridge
        let payload = r#"{"Records":[{"eventSource":"aws:sqs"}],"source":"aws.ec2","detail-type":"something"}"#;
        let attrs = super::extract_span_attributes_from_event(payload);
        assert_eq!(
            get_string_attr(&attrs, "faas.trigger"),
            Some("aws:sqs".to_string())
        );
        assert!(find_extracted_attr(&attrs, "dash0.faas.event_bridge_source").is_none());
    }

    #[test]
    fn extract_span_attributes_eventbridge_requires_both_fields() {
        // Only "source" without "detail-type" should not match EventBridge
        let payload = r#"{"source":"aws.ec2","account":"123"}"#;
        let attrs = super::extract_span_attributes_from_event(payload);
        assert!(find_extracted_attr(&attrs, "faas.trigger").is_none());
        assert!(find_extracted_attr(&attrs, "dash0.faas.event_bridge_source").is_none());
    }

    // --- extract_http_body_logs tests ---

    use crate::state::invocation_data::TelemetryLog;

    fn enable_payload_log_records() {
        std::env::set_var("DASH0_CREATE_PAYLOAD_LOG_RECORDS", "true");
    }

    fn disable_payload_log_records() {
        std::env::set_var("DASH0_CREATE_PAYLOAD_LOG_RECORDS", "false");
    }

    fn set_current_invocation(id: &str) {
        crate::state::invocation_data::store_current_invocation_id(id);
    }

    fn take_logs_for(invocation_id: &str) -> Vec<TelemetryLog> {
        invocation_entry::remove(invocation_id)
            .map(|e| e.logs)
            .unwrap_or_default()
    }

    fn make_http_span(
        request_body: Option<&str>,
        response_body: Option<&str>,
        start_nanos: u64,
        end_nanos: u64,
    ) -> Span {
        let mut attributes = Vec::new();
        if let Some(body) = request_body {
            attributes.push(KeyValue {
                key: "http.request.body".to_string(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(body.to_string())),
                }),
            });
        }
        if let Some(body) = response_body {
            attributes.push(KeyValue {
                key: "http.response.body".to_string(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(body.to_string())),
                }),
            });
        }
        Span {
            trace_id: hex::decode("5b8eff129842a1b9c9283745a23f54b1").unwrap(),
            span_id: hex::decode("023f54b19283745a").unwrap(),
            start_time_unix_nano: start_nanos,
            end_time_unix_nano: end_nanos,
            attributes,
            ..Default::default()
        }
    }

    fn parse_payload_log(log: &TelemetryLog) -> serde_json::Value {
        match &log.record {
            serde_json::Value::String(s) => serde_json::from_str(s).unwrap(),
            other => other.clone(),
        }
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_creates_request_and_response_logs() {
        enable_payload_log_records();
        let inv_id = "inv-http-body-1";
        set_current_invocation(inv_id);

        let start = 1_700_000_000_000_000_000u64; // some timestamp in nanos
        let end = 1_700_000_001_000_000_000u64; // 1 second later
        let mut span = make_http_span(
            Some(r#"{"key":"value"}"#),
            Some(r#"{"status":"ok"}"#),
            start,
            end,
        );

        super::extract_http_body_logs(&mut span);

        // Both body attributes should be removed from span
        assert!(
            span.attributes.is_empty(),
            "http body attributes should be removed from span"
        );

        let logs = take_logs_for(inv_id);
        assert_eq!(logs.len(), 2, "should create 2 logs (request + response)");

        // Request log
        let req_log = &logs[0];
        let req_parsed = parse_payload_log(req_log);
        assert_eq!(req_parsed["name"], "dash0_payload");
        assert_eq!(req_parsed["type"], "http_request_body");
        assert_eq!(req_parsed["message"], serde_json::json!({"key":"value"}));
        assert_eq!(
            req_log.trace_id.as_deref(),
            Some("5b8eff129842a1b9c9283745a23f54b1")
        );
        assert_eq!(req_log.span_id.as_deref(), Some("023f54b19283745a"));

        // Response log
        let resp_log = &logs[1];
        let resp_parsed = parse_payload_log(resp_log);
        assert_eq!(resp_parsed["name"], "dash0_payload");
        assert_eq!(resp_parsed["type"], "http_response_body");
        assert_eq!(resp_parsed["message"], serde_json::json!({"status":"ok"}));
        assert_eq!(
            resp_log.trace_id.as_deref(),
            Some("5b8eff129842a1b9c9283745a23f54b1")
        );
        assert_eq!(resp_log.span_id.as_deref(), Some("023f54b19283745a"));

        disable_payload_log_records();
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_uses_correct_timestamps() {
        enable_payload_log_records();
        let inv_id = "inv-http-body-ts";
        set_current_invocation(inv_id);

        let start = 1_700_000_000_000_000_000u64;
        let end = 1_700_000_001_000_000_000u64;
        let mut span = make_http_span(Some("req"), Some("resp"), start, end);

        super::extract_http_body_logs(&mut span);

        let logs = take_logs_for(inv_id);
        assert_eq!(logs.len(), 2);

        // Request timestamp should be start + 1ms
        let req_time = chrono::DateTime::parse_from_rfc3339(&logs[0].time).unwrap();
        let expected_req_nanos = start + 1_000_000;
        assert_eq!(
            req_time.timestamp_nanos_opt().unwrap() as u64,
            expected_req_nanos,
            "request log timestamp should be span start + 1ms"
        );

        // Response timestamp should be end - 1ms
        let resp_time = chrono::DateTime::parse_from_rfc3339(&logs[1].time).unwrap();
        let expected_resp_nanos = end - 1_000_000;
        assert_eq!(
            resp_time.timestamp_nanos_opt().unwrap() as u64,
            expected_resp_nanos,
            "response log timestamp should be span end - 1ms"
        );

        disable_payload_log_records();
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_only_request_body() {
        enable_payload_log_records();
        let inv_id = "inv-http-body-req-only";
        set_current_invocation(inv_id);

        let mut span = make_http_span(Some("request data"), None, 100, 200);

        super::extract_http_body_logs(&mut span);

        assert!(span.attributes.is_empty());

        let logs = take_logs_for(inv_id);
        assert_eq!(logs.len(), 1);
        let parsed = parse_payload_log(&logs[0]);
        assert_eq!(parsed["type"], "http_request_body");

        disable_payload_log_records();
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_only_response_body() {
        enable_payload_log_records();
        let inv_id = "inv-http-body-resp-only";
        set_current_invocation(inv_id);

        let mut span = make_http_span(None, Some("response data"), 100, 200);

        super::extract_http_body_logs(&mut span);

        assert!(span.attributes.is_empty());

        let logs = take_logs_for(inv_id);
        assert_eq!(logs.len(), 1);
        let parsed = parse_payload_log(&logs[0]);
        assert_eq!(parsed["type"], "http_response_body");

        disable_payload_log_records();
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_no_body_attributes() {
        enable_payload_log_records();
        let inv_id = "inv-http-body-none";
        set_current_invocation(inv_id);

        let mut span = make_http_span(None, None, 100, 200);
        // Add some other attribute to verify it's preserved
        span.attributes.push(KeyValue {
            key: "http.method".to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue("GET".to_string())),
            }),
        });

        super::extract_http_body_logs(&mut span);

        assert_eq!(
            span.attributes.len(),
            1,
            "non-body attributes should be preserved"
        );
        assert_eq!(span.attributes[0].key, "http.method");

        let logs = take_logs_for(inv_id);
        assert!(
            logs.is_empty(),
            "no logs should be created when no body attributes"
        );

        disable_payload_log_records();
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_preserves_other_attributes() {
        enable_payload_log_records();
        let inv_id = "inv-http-body-preserve";
        set_current_invocation(inv_id);

        let mut span = make_http_span(Some("req"), Some("resp"), 100, 200);
        span.attributes.push(KeyValue {
            key: "http.status_code".to_string(),
            value: Some(AnyValue {
                value: Some(Value::IntValue(200)),
            }),
        });
        span.attributes.push(KeyValue {
            key: "http.url".to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue("https://example.com".to_string())),
            }),
        });
        // Semantic-convention and other outgoing payload attributes stay on the span.
        for (key, value) in [
            ("db.query.text", "SELECT * FROM users WHERE id = $1"),
            ("messaging.publish.body", r#"{"MessageBody":"order 42"}"#),
        ] {
            span.attributes.push(KeyValue {
                key: key.to_string(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(value.to_string())),
                }),
            });
        }

        super::extract_http_body_logs(&mut span);

        let keys: Vec<&str> = span.attributes.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "http.status_code",
                "http.url",
                "db.query.text",
                "messaging.publish.body"
            ],
            "only HTTP body attributes should be removed"
        );

        let logs = take_logs_for(inv_id);
        assert_eq!(logs.len(), 2);

        disable_payload_log_records();
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_disabled_creates_no_logs() {
        disable_payload_log_records();
        let inv_id = "inv-http-body-disabled";
        set_current_invocation(inv_id);

        let mut span = make_http_span(Some("req"), Some("resp"), 100, 200);

        super::extract_http_body_logs(&mut span);

        // Attributes should still be removed even when log creation is disabled
        assert!(span.attributes.is_empty());

        let logs = take_logs_for(inv_id);
        assert!(
            logs.is_empty(),
            "no logs when DASH0_CREATE_PAYLOAD_LOG_RECORDS is not set"
        );
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_handles_non_json_body() {
        enable_payload_log_records();
        let inv_id = "inv-http-body-nonjson";
        set_current_invocation(inv_id);

        let mut span = make_http_span(Some("plain text body"), None, 100, 200);

        super::extract_http_body_logs(&mut span);

        let logs = take_logs_for(inv_id);
        assert_eq!(logs.len(), 1);
        let parsed = parse_payload_log(&logs[0]);
        // Non-JSON should be wrapped as a JSON string
        assert_eq!(parsed["message"], "plain text body");

        disable_payload_log_records();
    }

    #[test]
    #[serial]
    fn extract_http_body_logs_invocation_id_set_on_log() {
        enable_payload_log_records();
        let inv_id = "inv-http-body-invid";
        set_current_invocation(inv_id);

        let mut span = make_http_span(Some("req"), None, 100, 200);

        super::extract_http_body_logs(&mut span);

        let logs = take_logs_for(inv_id);
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].invocation_id.as_deref(), Some(inv_id));

        disable_payload_log_records();
    }

    /// Helper: store a trace for an invocation (simulating what receiver.rs does)
    fn store_lambda_trace(invocation_id: &str, span: Span) {
        let request = make_request_with_scope("opentelemetry.instrumentation.aws_lambda", span);
        let body = request.encode_to_vec();
        invocation_entry::store_trace_by_id(
            invocation_id,
            StoredTrace {
                method: hyper::Method::POST,
                path_and_query: "/v1/traces".to_string(),
                headers: hyper::HeaderMap::new(),
                body,
                invocation_ids: vec![invocation_id.to_string()],
                contains_handler_span: false,
            },
        );
    }

    /// Helper: decode the stored trace back to inspect spans
    fn decode_stored_traces(invocation_id: &str) -> ExportTraceServiceRequest {
        let traces = invocation_entry::take_traces_by_id(invocation_id);
        assert_eq!(traces.len(), 1, "expected exactly one stored trace");
        ExportTraceServiceRequest::decode(traces[0].body.as_slice())
            .expect("should decode stored trace")
    }

    #[test]
    #[serial]
    fn apply_return_value_error_marks_500_on_stored_trace() {
        let invocation_id = "inv-return-500";
        store_event_payload(invocation_id, API_GATEWAY_EVENT);
        let mut span = make_span_with_invocation(invocation_id);
        span.end_time_unix_nano = 999;
        store_lambda_trace(invocation_id, span);

        let return_value =
            r#"{"statusCode": 500, "body": "{\"error\": \"Internal Server Error\"}"}"#;
        super::apply_return_value_error_to_stored_traces(invocation_id, return_value);

        let decoded = decode_stored_traces(invocation_id);
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

        // status should be Error
        let status = span.status.as_ref().expect("status should be set");
        assert_eq!(status.code, StatusCode::Error as i32);
        assert_eq!(status.message, "500");
        assert_eq!(
            string_attribute(span, "error.type"),
            Some("500".to_string())
        );

        // exception event should be present
        let exception = span
            .events
            .iter()
            .find(|e| e.name == "exception")
            .expect("exception event should exist");
        assert_eq!(exception.time_unix_nano, 999);

        let ex_type = exception
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.type")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(ex_type, Some("500".to_string()));

        let ex_msg = exception
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.message")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(ex_msg, Some("Internal Server Error".to_string()));
    }

    /// A handler span from a scope outside the Lambda instrumentation scopes is
    /// found by the span ID `process_trace_request` stored; its sibling spans
    /// in the same scope keep their status.
    #[test]
    #[serial]
    fn apply_return_value_error_marks_handler_span_in_any_scope() {
        let invocation_id = "inv-return-any-scope";
        store_event_payload(invocation_id, API_GATEWAY_EVENT);
        let mut handler = make_span_with_invocation(invocation_id);
        handler.kind = SpanKind::Server as i32;
        handler.span_id = vec![0xDD; 8];
        let client = Span {
            kind: SpanKind::Client as i32,
            span_id: vec![0xEE; 8],
            ..Default::default()
        };
        let mut request = make_request_with_scope("checkout", handler);
        request.resource_spans[0].scope_spans[0].spans.push(client);
        let mut invocation_ids = Vec::new();
        let mut body = Vec::new();
        super::process_trace_request(&mut request, &mut invocation_ids, &mut body);
        invocation_entry::store_trace_by_id(
            invocation_id,
            StoredTrace {
                method: hyper::Method::POST,
                path_and_query: "/v1/traces".to_string(),
                headers: hyper::HeaderMap::new(),
                body,
                invocation_ids,
                contains_handler_span: true,
            },
        );

        super::apply_return_value_error_to_stored_traces(
            invocation_id,
            r#"{"statusCode": 500, "body": "boom"}"#,
        );

        let decoded = decode_stored_traces(invocation_id);
        let spans = &decoded.resource_spans[0].scope_spans[0].spans;
        let status = spans[0]
            .status
            .as_ref()
            .expect("handler status should be set");
        assert_eq!(status.code, StatusCode::Error as i32);
        assert!(
            spans[1].status.is_none(),
            "client span must keep its status"
        );
        invocation_entry::remove(invocation_id);
    }

    /// The HTTP semantic conventions leave SERVER spans UNSET for 4xx: the
    /// server handled the request as designed.
    #[test]
    #[serial]
    fn apply_return_value_error_leaves_4xx_unset_on_stored_trace() {
        for status_code in [400, 401, 404, 499] {
            let invocation_id = format!("inv-return-{status_code}");
            store_event_payload(&invocation_id, API_GATEWAY_EVENT);
            store_lambda_trace(&invocation_id, make_span_with_invocation(&invocation_id));

            let return_value = format!(r#"{{"statusCode": {status_code}, "body": "Bad Request"}}"#);
            super::apply_return_value_error_to_stored_traces(&invocation_id, &return_value);

            let decoded = decode_stored_traces(&invocation_id);
            let span = &decoded.resource_spans[0].scope_spans[0].spans[0];
            assert_eq!(
                status_code_of(span),
                StatusCode::Unset as i32,
                "{status_code}"
            );
            assert!(span.events.is_empty(), "{status_code}: no exception event");
            assert_eq!(string_attribute(span, "error.type"), None, "{status_code}");
            assert!(
                find_attribute(span, "http.response.status_code").is_some(),
                "{status_code}: the status code itself is still recorded"
            );
            invocation_entry::remove(&invocation_id);
        }
    }

    #[test]
    #[serial]
    fn apply_return_value_error_marks_4xx_when_opted_in() {
        std::env::set_var("DASH0_HTTP_4XX_AS_ERROR", "true");
        let invocation_id = "inv-return-404-opt-in";
        store_event_payload(invocation_id, API_GATEWAY_EVENT);
        store_lambda_trace(invocation_id, make_span_with_invocation(invocation_id));

        super::apply_return_value_error_to_stored_traces(
            invocation_id,
            r#"{"statusCode": 404, "body": "{\"message\": \"Not Found\"}"}"#,
        );
        std::env::remove_var("DASH0_HTTP_4XX_AS_ERROR");

        let decoded = decode_stored_traces(invocation_id);
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];
        let status = span.status.as_ref().expect("status should be set");
        assert_eq!(status.code, StatusCode::Error as i32);
        assert_eq!(status.message, "404");
        assert_eq!(
            string_attribute(span, "error.type"),
            Some("404".to_string())
        );
        let exception = span
            .events
            .iter()
            .find(|e| e.name == "exception")
            .expect("exception event should exist");
        let message = exception
            .attributes
            .iter()
            .find(|kv| kv.key == "exception.message")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| match &v.value {
                Some(Value::StringValue(s)) => Some(s.clone()),
                _ => None,
            });
        assert_eq!(message, Some("Not Found".to_string()));
        invocation_entry::remove(invocation_id);
    }

    /// 5xx and codes outside the valid range (100-599) are errors; the
    /// opt-in setting adds 4xx and nothing else.
    #[test]
    #[serial]
    fn http_error_status_code_boundaries() {
        let is_error = |status_code: i64| {
            super::http_error_status_code(&serde_json::json!({ "statusCode": status_code }))
                .is_some()
        };
        for (status_code, default, opted_in) in [
            (99, true, true),
            (100, false, false),
            (200, false, false),
            (399, false, false),
            (400, false, true),
            (499, false, true),
            (500, true, true),
            (599, true, true),
            (600, true, true),
        ] {
            assert_eq!(is_error(status_code), default, "{status_code}");
            std::env::set_var("DASH0_HTTP_4XX_AS_ERROR", "true");
            assert_eq!(is_error(status_code), opted_in, "{status_code} opted in");
            std::env::remove_var("DASH0_HTTP_4XX_AS_ERROR");
        }
        assert!(super::http_error_status_code(&serde_json::json!({})).is_none());
        assert!(
            super::http_error_status_code(&serde_json::json!({ "statusCode": "500" })).is_none(),
            "a non-numeric statusCode is not an HTTP status, as for http.response.status_code"
        );
    }

    /// Lambda ignores a `statusCode` returned by a non-HTTP trigger, so it
    /// must not mark the span as an error, with or without the opt-in.
    #[test]
    #[serial]
    fn apply_return_value_error_ignores_status_code_for_non_http_triggers() {
        for opted_in in [false, true] {
            if opted_in {
                std::env::set_var("DASH0_HTTP_4XX_AS_ERROR", "true");
            }
            for status_code in [404, 500] {
                let invocation_id = format!("inv-return-sqs-{status_code}-{opted_in}");
                store_event_payload(
                    &invocation_id,
                    r#"{"Records":[{"eventSource":"aws:sqs","body":"hello"}]}"#,
                );
                store_lambda_trace(&invocation_id, make_span_with_invocation(&invocation_id));

                let return_value = format!(r#"{{"statusCode": {status_code}, "body": "failed"}}"#);
                super::apply_return_value_error_to_stored_traces(&invocation_id, &return_value);

                let decoded = decode_stored_traces(&invocation_id);
                let span = &decoded.resource_spans[0].scope_spans[0].spans[0];
                assert_eq!(
                    status_code_of(span),
                    StatusCode::Unset as i32,
                    "{invocation_id}"
                );
                assert!(span.events.is_empty(), "{invocation_id}");
                assert_eq!(
                    string_attribute(span, "error.type"),
                    None,
                    "{invocation_id}"
                );
                invocation_entry::remove(&invocation_id);
            }
            std::env::remove_var("DASH0_HTTP_4XX_AS_ERROR");
        }
    }

    #[test]
    #[serial]
    fn apply_return_value_error_no_error_on_200() {
        let invocation_id = "inv-return-200";
        let span = make_span_with_invocation(invocation_id);
        store_lambda_trace(invocation_id, span);

        let return_value = r#"{"statusCode": 200, "body": "OK"}"#;
        super::apply_return_value_error_to_stored_traces(invocation_id, return_value);

        let decoded = decode_stored_traces(invocation_id);
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

        assert!(
            span.events.iter().all(|e| e.name != "exception"),
            "no exception event for 200 status"
        );
    }

    #[test]
    #[serial]
    fn apply_return_value_error_does_not_add_status_code_for_non_http_triggers() {
        // A SQS-triggered consumer that happens to return {statusCode: 200, ...}
        // (a common pattern copied from HTTP handlers) must not get
        // http.response.status_code — that field only makes sense for actual
        // HTTP responses.
        let invocation_id = "inv-return-sqs-non-http";
        store_event_payload(
            invocation_id,
            r#"{"Records":[{"eventSource":"aws:sqs","body":"hello"}]}"#,
        );
        let span = make_span_with_invocation(invocation_id);
        store_lambda_trace(invocation_id, span);

        let return_value = r#"{"statusCode": 200, "body": "{\"records_processed\":1}"}"#;
        super::apply_return_value_error_to_stored_traces(invocation_id, return_value);

        let decoded = decode_stored_traces(invocation_id);
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

        assert!(
            find_attribute(span, "http.response.status_code").is_none(),
            "non-HTTP triggers must not get http.response.status_code"
        );
    }

    #[test]
    #[serial]
    fn apply_return_value_error_adds_status_code_for_api_gateway_trigger() {
        let invocation_id = "inv-return-apigw-http";
        store_event_payload(
            invocation_id,
            r#"{"httpMethod":"GET","path":"/","requestContext":{}}"#,
        );
        let span = make_span_with_invocation(invocation_id);
        store_lambda_trace(invocation_id, span);

        let return_value = r#"{"statusCode": 200, "body": "ok"}"#;
        super::apply_return_value_error_to_stored_traces(invocation_id, return_value);

        let decoded = decode_stored_traces(invocation_id);
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

        let status_code = find_attribute(span, "http.response.status_code")
            .and_then(|v| v.value.as_ref())
            .and_then(|v| match v {
                Value::IntValue(i) => Some(*i),
                _ => None,
            });
        assert_eq!(status_code, Some(200));
    }

    #[test]
    #[serial]
    fn apply_return_value_error_with_no_body() {
        let invocation_id = "inv-return-502-nobody";
        store_event_payload(invocation_id, API_GATEWAY_EVENT);
        let span = make_span_with_invocation(invocation_id);
        store_lambda_trace(invocation_id, span);

        let return_value = r#"{"statusCode": 502}"#;
        super::apply_return_value_error_to_stored_traces(invocation_id, return_value);

        let decoded = decode_stored_traces(invocation_id);
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

        let status = span.status.as_ref().expect("status should be set");
        assert_eq!(status.code, StatusCode::Error as i32);
        assert_eq!(status.message, "502");
    }

    #[test]
    #[serial]
    fn apply_return_value_error_skips_non_lambda_scopes() {
        let invocation_id = "inv-return-500-nonlambda";
        store_event_payload(invocation_id, API_GATEWAY_EVENT);

        // Store a trace with a non-lambda scope
        let span = make_span_with_invocation(invocation_id);
        let request = make_request_with_scope("other.instrumentation.scope", span);
        let body = request.encode_to_vec();
        invocation_entry::store_trace_by_id(
            invocation_id,
            StoredTrace {
                method: hyper::Method::POST,
                path_and_query: "/v1/traces".to_string(),
                headers: hyper::HeaderMap::new(),
                body,
                invocation_ids: vec![invocation_id.to_string()],
                contains_handler_span: false,
            },
        );

        let return_value = r#"{"statusCode": 500, "body": "error"}"#;
        super::apply_return_value_error_to_stored_traces(invocation_id, return_value);

        let traces = invocation_entry::take_traces_by_id(invocation_id);
        let decoded = ExportTraceServiceRequest::decode(traces[0].body.as_slice()).unwrap();
        let span = &decoded.resource_spans[0].scope_spans[0].spans[0];

        assert!(
            span.events.iter().all(|e| e.name != "exception"),
            "non-lambda scope should not be modified"
        );
    }
}

/// Trace ID and handler span ID that the invocation's buffered spans point
/// to: the trace ID and parent span ID of a span whose parent is not among them.
fn ids_from_traces(
    invocation_id: &str,
    existing_traces: &[StoredTrace],
) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut trace_id: Option<Vec<u8>> = None;
    let mut span_id: Option<Vec<u8>> = None;

    for trace in existing_traces {
        if !trace.invocation_ids.contains(&invocation_id.to_string()) {
            continue;
        }
        if let Ok(decoded) = ExportTraceServiceRequest::decode(trace.body.as_slice()) {
            tracing::info!(
                "[{}] found stored trace for invocation id {}",
                crate::log_prefix(),
                invocation_id,
            );
            let spans: Vec<_> = decoded
                .resource_spans
                .into_iter()
                .flat_map(|rs| rs.scope_spans)
                .flat_map(|ss| ss.spans)
                .collect();

            // Build a set of all span IDs in this trace
            let span_id_set: std::collections::HashSet<Vec<u8>> =
                spans.iter().map(|s| s.span_id.clone()).collect();

            // Find the root span: the one whose parent_span_id is not in our span set
            let root_span = spans
                .iter()
                .find(|s| !s.parent_span_id.is_empty() && !span_id_set.contains(&s.parent_span_id))
                .or_else(|| spans.first());

            if let Some(span) = root_span {
                if span.trace_id.len() == 16 {
                    trace_id = Some(span.trace_id.clone());
                }
                if !span.parent_span_id.is_empty() {
                    span_id = Some(span.parent_span_id.clone());
                }
            }
        }
    }
    (trace_id, span_id)
}

/// Called before child spans are flushed while the invocation still runs.
/// Keeps the IDs they point to, so a synthetic handler span built later (on
/// timeout or crash) still becomes their parent.
pub fn remember_flushed_span_ids(invocation_id: &str, traces: &[StoredTrace]) {
    if invocation_entry::has_flushed_span_ids(invocation_id) {
        return;
    }
    // Decode one request at a time and stop at the first hit: decoding every
    // flushed request cost ~8% of the extension's CPU on large invocations.
    for trace in traces {
        if let (Some(trace_id), Some(span_id)) =
            ids_from_traces(invocation_id, std::slice::from_ref(trace))
        {
            invocation_entry::update(invocation_id, |entry| {
                entry.flushed_span_ids.get_or_insert((trace_id, span_id));
            });
            return;
        }
    }
}

fn get_trace_span_ids(invocation_id: &str, existing_traces: &[StoredTrace]) -> (Vec<u8>, Vec<u8>) {
    let (mut trace_id, mut span_id) = ids_from_traces(invocation_id, existing_traces);
    if trace_id.is_none() || span_id.is_none() {
        if let Some((t, s)) = invocation_entry::get_flushed_span_ids(invocation_id) {
            trace_id = trace_id.or(Some(t));
            span_id = span_id.or(Some(s));
        }
    }

    let stored_ids = invocation_entry::get_trace_span_ids(invocation_id);

    let trace_id = trace_id.unwrap_or_else(|| {
        stored_ids
            .as_ref()
            .and_then(|(t, _, _)| t.as_deref())
            .filter(|t| !t.is_empty())
            .and_then(|t| hex::decode(t).ok())
            .filter(|t| t.len() == 16)
            .unwrap_or_else(|| get_trace_id_from_invocation_id(invocation_id))
    });

    let span_id = span_id.unwrap_or_else(|| {
        stored_ids
            .as_ref()
            .and_then(|(_, s, _)| s.as_deref())
            .filter(|s| !s.is_empty())
            .and_then(|s| hex::decode(s).ok())
            .filter(|p| p.len() == 8)
            .unwrap_or_else(|| get_span_id_from_invocation_id(invocation_id))
    });

    invocation_entry::update(invocation_id, |entry| {
        entry.trace_id = Some(hex::encode(&trace_id));
        entry.span_id = Some(hex::encode(&span_id));
    });

    (trace_id, span_id)
}
