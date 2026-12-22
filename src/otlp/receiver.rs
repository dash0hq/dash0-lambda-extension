use std::time::Instant;

use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message;

use crate::otlp::span_mutations::{drop_duplicate_java_instrumenations, process_trace_request};
use crate::route::{empty_body, ResBody};
use crate::state::invocation_data::StoredTrace;
use crate::state::invocation_entry;

pub async fn traces(req: Request<Incoming>) -> Result<Response<ResBody>, hyper::Error> {
    let start = Instant::now();
    let (parts, body) = req.into_parts();
    let body_bytes = body.collect().await?.to_bytes();

    // An SDK is running, even if its spans are dropped or unrecognized below.
    if let Some(current) = crate::state::invocation_data::get_current_invocation_id() {
        invocation_entry::update(&current, |entry| entry.spans_received = true);
    }

    // Try to decode and add event payload to server span from AWS Lambda instrumentation
    let mut encoded_body: Vec<u8> = body_bytes.to_vec();
    let mut invocation_ids: Vec<String> = Vec::new();
    let mut converted_from_json = false;
    let mut first_trace_id: Option<Vec<u8>> = None;

    // Sizes only: the body is unmasked until export.
    tracing::trace!(
        "[{}] /v1/traces body: {} bytes",
        crate::log_prefix(),
        encoded_body.len()
    );

    match ExportTraceServiceRequest::decode(body_bytes.as_ref()) {
        Ok(mut decoded) => {
            if drop_duplicate_java_instrumenations(&decoded) {
                return Ok(Response::builder().status(200).body(empty_body()).unwrap());
            }

            process_trace_request(&mut decoded, &mut invocation_ids, &mut encoded_body);
            first_trace_id = get_first_trace_id(&decoded);
        }
        Err(err) => {
            tracing::info!(
                "[{}] /v1/traces failed to decode as protobuf, trying JSON: {}",
                crate::log_prefix(),
                err
            );

            // Try to parse as JSON and convert to protobuf
            match serde_json::from_slice::<ExportTraceServiceRequest>(body_bytes.as_ref()) {
                Ok(mut decoded) => {
                    for resource_span in &mut decoded.resource_spans {
                        for scope_span in &mut resource_span.scope_spans {
                            for span in &mut scope_span.spans {
                                for attribute in &mut span.attributes {
                                    if attribute.key == "faas.execution" {
                                        attribute.key = "faas.invocation_id".to_string();
                                    } else if attribute.key == "faas.id" {
                                        attribute.key = "cloud.resource_id".to_string();
                                    }
                                }
                            }
                        }
                    }

                    // Convert to protobuf format for storage
                    // This ensures encoded_body contains protobuf bytes before calling process_trace_request
                    encoded_body = decoded.encode_to_vec();

                    process_trace_request(&mut decoded, &mut invocation_ids, &mut encoded_body);
                    first_trace_id = get_first_trace_id(&decoded);
                    converted_from_json = true;
                }
                Err(json_err) => {
                    tracing::error!(
                        "[{}] /v1/traces failed to parse as JSON: {}",
                        crate::log_prefix(),
                        json_err
                    );
                }
            }
        }
    }

    // process_trace_request only reports invocation IDs for handler spans.
    let contains_handler_span = !invocation_ids.is_empty();

    if invocation_ids.is_empty() {
        if let Some(current) = crate::state::invocation_data::get_current_invocation_id() {
            invocation_ids.push(current);
        }
    }

    // If we converted from JSON to protobuf, update the Content-Type header
    let mut headers = parts.headers;
    if converted_from_json {
        headers.insert(
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("application/x-protobuf"),
        );
    }

    if let (false, Some(id), Some(trace_id)) = (
        contains_handler_span,
        invocation_ids.first(),
        first_trace_id.as_deref(),
    ) {
        // Tells the trace of the invocation's logs before the handler span arrives.
        invocation_entry::record_child_trace_id(id, trace_id);
    }

    if invocation_ids.is_empty() {
        tracing::error!(
            "[{}] /v1/traces has no invocation IDs, discarding trace",
            crate::log_prefix(),
        );
    } else if !contains_handler_span && !crate::otlp::flusher::admit(encoded_body.len(), "traces") {
        // Buffer full: dropped. The handler span is always kept.
    } else {
        if invocation_ids.len() > 1 {
            tracing::error!(
                "[{}] /v1/traces has multiple invocation IDs: {:?}, using first",
                crate::log_prefix(),
                invocation_ids,
            );
        }
        let invocation_id = invocation_ids[0].clone();
        invocation_entry::store_trace_by_id(
            &invocation_id,
            StoredTrace {
                method: parts.method,
                path_and_query: parts
                    .uri
                    .path_and_query()
                    .map(|pq| pq.as_str().to_string())
                    .unwrap_or_else(|| "/".to_string()),
                headers,
                body: encoded_body,
                invocation_ids,
                contains_handler_span,
            },
        );
        crate::otlp::flusher::stored();
    }

    tracing::info!(
        "[{}] Total handle time for /v1/traces {} ms",
        crate::log_prefix(),
        start.elapsed().as_millis(),
    );
    Ok(Response::builder().status(200).body(empty_body()).unwrap())
}

fn get_first_trace_id(request: &ExportTraceServiceRequest) -> Option<Vec<u8>> {
    request
        .resource_spans
        .iter()
        .flat_map(|rs| &rs.scope_spans)
        .flat_map(|ss| &ss.spans)
        .map(|span| span.trace_id.clone())
        .next()
}
