use crate::otlp::attributes::{
    KAFKA_OFFSET, MESSAGING_DESTINATION_PARTITION_ID, MESSAGING_MESSAGE_ID,
};
use crate::otlp::http_attributes::{int_kv, string_kv};
use base64::Engine;
use opentelemetry_proto::tonic::trace::v1::span::Link;
use serde_json::Value;

const DEFAULT_SPAN_LINK_COUNT_LIMIT: usize = 128;

/// A propagator from `OTEL_PROPAGATORS` whose header carries a span context.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Propagator {
    TraceContext,
    XRay,
}

impl Propagator {
    fn header(self) -> &'static str {
        match self {
            Propagator::TraceContext => "traceparent",
            Propagator::XRay => "x-amzn-trace-id",
        }
    }

    fn parse(self, value: &str) -> Option<(Vec<u8>, Vec<u8>)> {
        match self {
            Propagator::TraceContext => parse_traceparent(value),
            Propagator::XRay => {
                parse_amzn_trace_id(value).map(|(trace_id, span_id, _)| (trace_id, span_id))
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SpanLinks {
    pub links: Vec<Link>,
    pub dropped_count: u32,
}

/// Builds one link per message of an SQS, SNS, SNS→SQS, Kinesis or Kafka
/// event, pointing to the span context its producer propagated. Reads the
/// propagators from `OTEL_PROPAGATORS` and the limit from
/// `OTEL_SPAN_LINK_COUNT_LIMIT`. Must be called on the raw, unmasked event:
/// masking and truncation of the stored payload drop Kafka headers and records.
pub fn extract_span_links(event: &Value) -> SpanLinks {
    if crate::config::user::is_xray_traces_enabled() {
        return SpanLinks::default();
    }
    let propagators = parse_propagators(
        std::env::var("OTEL_PROPAGATORS").ok().as_deref(),
        crate::config::user::is_web_adapter(),
    );
    let limit =
        parse_span_link_count_limit(std::env::var("OTEL_SPAN_LINK_COUNT_LIMIT").ok().as_deref());
    extract_links_with(event, &propagators, limit)
}

fn parse_propagators(configured: Option<&str>, web_adapter: bool) -> Vec<Propagator> {
    // The runtime gets its default from opt/shared.sh in another process, so
    // the extension sees OTEL_PROPAGATORS only when the user sets it.
    let names = match configured.map(str::trim) {
        Some(names) if !names.is_empty() => names,
        _ if web_adapter => "tracecontext,baggage",
        _ => "tracecontext,baggage,xray-lambda",
    };
    names
        .split(',')
        .filter_map(|name| match name.trim() {
            "tracecontext" => Some(Propagator::TraceContext),
            "xray" | "xray-lambda" => Some(Propagator::XRay),
            _ => None,
        })
        .collect()
}

fn parse_span_link_count_limit(configured: Option<&str>) -> usize {
    configured
        .and_then(|limit| limit.trim().parse().ok())
        .unwrap_or(DEFAULT_SPAN_LINK_COUNT_LIMIT)
}

fn extract_links_with(event: &Value, propagators: &[Propagator], limit: usize) -> SpanLinks {
    let mut result = SpanLinks::default();
    if propagators.is_empty() {
        return result;
    }
    let mut push = |link: Option<Link>| match link {
        Some(link) if result.links.len() < limit => result.links.push(link),
        Some(_) => result.dropped_count += 1,
        None => {}
    };
    if let Some(records) = event.get("Records").and_then(Value::as_array) {
        for record in records {
            push(record_link(record, propagators));
        }
    } else if matches!(
        event.get("eventSource").and_then(Value::as_str),
        Some("aws:kafka" | "SelfManagedKafka")
    ) {
        let records = event
            .get("records")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|partitions| partitions.values())
            .filter_map(Value::as_array)
            .flatten();
        for record in records {
            push(kafka_link(record, propagators));
        }
    }
    result
}

/// Like a composite propagator, the last propagator with a valid context wins.
fn context_link(
    propagators: &[Propagator],
    header: impl Fn(&str) -> Option<String>,
) -> Option<Link> {
    let (trace_id, span_id) = propagators
        .iter()
        .filter_map(|propagator| propagator.parse(&header(propagator.header())?))
        .next_back()?;
    Some(Link {
        trace_id,
        span_id,
        ..Default::default()
    })
}

fn field<'a>(object: &'a Value, name: &str) -> Option<&'a Value> {
    object
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn record_link(record: &Value, propagators: &[Propagator]) -> Option<Link> {
    let event_source = record.get("eventSource").and_then(Value::as_str);
    if event_source == Some("aws:sqs") {
        sqs_link(record, propagators)
    } else if record.get("EventSource").and_then(Value::as_str) == Some("aws:sns") {
        let attributes = record.get("Sns")?.get("MessageAttributes")?;
        sns_attributes_link(attributes, propagators)
    } else if event_source == Some("aws:kinesis") {
        kinesis_link(record, propagators)
    } else {
        None
    }
}

/// Falls back to the SNS message in the body for SNS → SQS subscriptions
/// without raw message delivery, then, like the Java AWS SDK instrumentation,
/// to the `AWSTraceHeader` system attribute. It survives producers whose
/// message attributes were too full for a `traceparent`.
fn sqs_link(record: &Value, propagators: &[Propagator]) -> Option<Link> {
    let mut link = record
        .get("messageAttributes")
        .and_then(|attributes| {
            context_link(propagators, |name| {
                text(field(attributes, name)?.get("stringValue")?)
            })
        })
        .or_else(|| {
            let body: Value = serde_json::from_str(record.get("body")?.as_str()?).ok()?;
            sns_attributes_link(body.get("MessageAttributes")?, propagators)
        })
        .or_else(|| {
            if !propagators.contains(&Propagator::XRay) {
                return None;
            }
            let header = record.get("attributes")?.get("AWSTraceHeader")?.as_str()?;
            context_link(&[Propagator::XRay], |_| Some(header.to_owned()))
        })?;
    if let Some(id) = record.get("messageId").and_then(Value::as_str) {
        link.attributes
            .push(string_kv(MESSAGING_MESSAGE_ID, id.to_string()));
    }
    Some(link)
}

fn sns_attributes_link(attributes: &Value, propagators: &[Propagator]) -> Option<Link> {
    context_link(propagators, |name| {
        text(field(attributes, name)?.get("Value")?)
    })
}

fn kinesis_link(record: &Value, propagators: &[Propagator]) -> Option<Link> {
    let data = record.get("kinesis")?.get("data")?.as_str()?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    let data: Value = serde_json::from_slice(&decoded).ok()?;
    context_link(propagators, |name| text(field(&data, name)?))
}

/// The partition and offset differ per record, so semconv puts them on the link.
fn kafka_link(record: &Value, propagators: &[Propagator]) -> Option<Link> {
    let headers = record.get("headers")?.as_array()?;
    let mut link = context_link(propagators, |name| kafka_header(headers, name))?;
    if let Some(partition) = record.get("partition").and_then(Value::as_i64) {
        link.attributes.push(string_kv(
            MESSAGING_DESTINATION_PARTITION_ID,
            partition.to_string(),
        ));
    }
    if let Some(offset) = record.get("offset").and_then(Value::as_i64) {
        link.attributes.push(int_kv(KAFKA_OFFSET, offset));
    }
    Some(link)
}

/// Lambda delivers Kafka headers as `[{"<name>": [<byte>, ...]}, ...]`. The
/// last duplicate wins, as with Kafka's `Headers.lastHeader`.
fn kafka_header(headers: &[Value], name: &str) -> Option<String> {
    headers
        .iter()
        .filter_map(Value::as_object)
        .flatten()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .filter_map(|(_, bytes)| {
            let bytes = bytes
                .as_array()?
                .iter()
                .map(|byte| u8::try_from(byte.as_u64()?).ok())
                .collect::<Option<Vec<u8>>>()?;
            String::from_utf8(bytes).ok()
        })
        .next_back()
}

/// Parses a W3C traceparent header and returns (trace_id, span_id) as byte vectors.
/// Format: {version}-{trace_id}-{span_id}-{flags}
/// Example: 00-026d2b5d090c15f6423df90800000000-157c058e59db86fb-01
pub(crate) fn parse_traceparent(traceparent: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let parts: Vec<&str> = traceparent.split('-').collect();
    if parts.len() != 4 {
        return None;
    }

    let trace_id = hex::decode(parts[1]).ok()?;
    let span_id = hex::decode(parts[2]).ok()?;

    if trace_id.len() != 16 || span_id.len() != 8 {
        return None;
    }

    Some((trace_id, span_id))
}

/// Parses an X-Ray trace ID (x-amzn-trace-id) and returns (trace_id, span_id) as byte vectors.
/// Format: Root=1-{8hex}-{24hex};Parent={16hex};Sampled={0|1}
/// Example: Root=1-698f814c-7708a2b018bc2cc4726a6288;Parent=f21a582b8b8134b9;Sampled=1
/// The 16-byte trace_id is the concatenation of the two hex parts after "Root=1-".
/// The 8-byte span_id is the hex part after "Parent=".
pub fn parse_amzn_trace_id(value: &str) -> Option<(Vec<u8>, Vec<u8>, bool)> {
    let mut root_hex: Option<String> = None;
    let mut parent_hex: Option<&str> = None;
    let mut sampled = false;

    for part in value.split(';') {
        let part = part.trim();
        if let Some(root_val) = part.strip_prefix("Root=") {
            // Expected: 1-{8hex}-{24hex}
            let root_parts: Vec<&str> = root_val.splitn(3, '-').collect();
            if root_parts.len() == 3 && root_parts[0] == "1" {
                // Concatenate the two hex segments to form 32 hex chars = 16 bytes
                root_hex = Some(format!("{}{}", root_parts[1], root_parts[2]));
            }
        } else if let Some(parent_val) = part.strip_prefix("Parent=") {
            parent_hex = Some(parent_val);
        } else if let Some(sampled_val) = part.strip_prefix("Sampled=") {
            sampled = sampled_val == "1";
        }
    }

    let trace_id = hex::decode(root_hex.as_deref()?).ok()?;
    let span_id = hex::decode(parent_hex?).ok()?;

    if trace_id.len() != 16 || span_id.len() != 8 {
        return None;
    }

    Some((trace_id, span_id, sampled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    const DEFAULT_PROPAGATORS: [Propagator; 2] = [Propagator::TraceContext, Propagator::XRay];
    const XRAY_TRACE_ID: &str = "698f814c7708a2b018bc2cc4726a6288";
    const XRAY_HEADER: &str =
        "Root=1-698f814c-7708a2b018bc2cc4726a6288;Parent=f21a582b8b8134b9;Sampled=1";
    const W3C_TRACE_ID: &str = "aaaabbbbccccddddeeeeffffaaaabbbb";
    const W3C_HEADER: &str = "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01";

    fn extract_span_links(payload: &str) -> Vec<Link> {
        let event: Value = serde_json::from_str(payload).unwrap();
        extract_links_with(&event, &DEFAULT_PROPAGATORS, DEFAULT_SPAN_LINK_COUNT_LIMIT).links
    }

    fn bytes(value: &str) -> Value {
        serde_json::json!(value.as_bytes())
    }

    fn kafka_event(records: Value) -> Value {
        serde_json::json!({ "eventSource": "aws:kafka", "records": records })
    }

    fn trace_ids(links: &[Link]) -> Vec<String> {
        links
            .iter()
            .map(|link| hex::encode(&link.trace_id))
            .collect()
    }

    // ── propagator configuration ────────────────────────────────────

    #[test]
    fn propagators_default_to_the_layer_default() {
        let default = vec![Propagator::TraceContext, Propagator::XRay];
        assert_eq!(parse_propagators(None, false), default);
        assert_eq!(parse_propagators(Some(" "), false), default);
        assert_eq!(
            parse_propagators(None, true),
            vec![Propagator::TraceContext]
        );
    }

    #[test]
    fn propagators_keep_the_configured_order_and_skip_others() {
        assert_eq!(
            parse_propagators(Some("xray, b3,tracecontext"), false),
            vec![Propagator::XRay, Propagator::TraceContext]
        );
        assert_eq!(
            parse_propagators(Some("tracecontext"), true),
            vec![Propagator::TraceContext]
        );
        assert!(parse_propagators(Some("none"), false).is_empty());
    }

    #[test]
    fn span_link_count_limit_falls_back_to_128() {
        assert_eq!(parse_span_link_count_limit(None), 128);
        assert_eq!(parse_span_link_count_limit(Some("abc")), 128);
        assert_eq!(parse_span_link_count_limit(Some(" 5 ")), 5);
        assert_eq!(parse_span_link_count_limit(Some("0")), 0);
    }

    // ── propagator order ────────────────────────────────────────────

    fn sqs_event_with_both_headers(xray_header: &str) -> Value {
        serde_json::json!({ "Records": [{
            "eventSource": "aws:sqs",
            "messageAttributes": {
                "traceparent": { "stringValue": W3C_HEADER },
                "X-Amzn-Trace-Id": { "stringValue": xray_header }
            }
        }]})
    }

    #[test]
    fn last_configured_propagator_wins() {
        let event = sqs_event_with_both_headers(XRAY_HEADER);
        let links = |propagators: &[Propagator]| {
            trace_ids(&extract_links_with(&event, propagators, 128).links)
        };

        assert_eq!(
            links(&[Propagator::TraceContext, Propagator::XRay]),
            [XRAY_TRACE_ID]
        );
        assert_eq!(
            links(&[Propagator::XRay, Propagator::TraceContext]),
            [W3C_TRACE_ID]
        );
        assert_eq!(links(&[Propagator::TraceContext]), [W3C_TRACE_ID]);
        assert!(links(&[]).is_empty());
    }

    #[test]
    fn invalid_context_of_the_last_propagator_falls_back_to_an_earlier_one() {
        let event = sqs_event_with_both_headers("Root=garbage");
        let result = extract_links_with(&event, &DEFAULT_PROPAGATORS, 128);
        assert_eq!(trace_ids(&result.links), [W3C_TRACE_ID]);
    }

    // ── link count limit ────────────────────────────────────────────

    #[test]
    fn links_beyond_the_limit_are_counted_as_dropped() {
        let record = |header: &str| {
            serde_json::json!({
                "eventSource": "aws:sqs",
                "messageAttributes": { "traceparent": { "stringValue": header } }
            })
        };
        let event = serde_json::json!({ "Records": [
            record(W3C_HEADER),
            record("invalid"),
            record("00-11112222333344445555666677778888-5555666677778888-01"),
            record("00-99998888777766665555444433332222-5555666677778888-01"),
        ]});

        let result = extract_links_with(&event, &DEFAULT_PROPAGATORS, 2);

        assert_eq!(
            trace_ids(&result.links),
            [W3C_TRACE_ID, "11112222333344445555666677778888"]
        );
        assert_eq!(
            result.dropped_count, 1,
            "a record without a context is no dropped link"
        );
    }

    // ── SQS AWSTraceHeader and message ID ───────────────────────────

    #[test]
    fn sqs_falls_back_to_aws_trace_header_after_message_attributes_and_body() {
        let event = serde_json::json!({ "Records": [
            { "eventSource": "aws:sqs", "messageId": "m1", "messageAttributes": {},
              "body": "not json", "attributes": { "AWSTraceHeader": XRAY_HEADER } },
            { "eventSource": "aws:sqs", "messageId": "m2",
              "messageAttributes": { "traceparent": { "stringValue": W3C_HEADER } },
              "attributes": { "AWSTraceHeader": XRAY_HEADER } }
        ]});

        let result = extract_links_with(&event, &DEFAULT_PROPAGATORS, 128);

        assert_eq!(trace_ids(&result.links), [XRAY_TRACE_ID, W3C_TRACE_ID]);
        let ids: Vec<_> = result
            .links
            .iter()
            .map(|link| {
                (
                    link.attributes[0].key.clone(),
                    format!("{:?}", link.attributes[0].value),
                )
            })
            .collect();
        assert_eq!(ids[0].0, "messaging.message.id");
        assert!(ids[0].1.contains("\"m1\"") && ids[1].1.contains("\"m2\""));
    }

    #[test]
    fn sqs_ignores_aws_trace_header_without_an_xray_propagator() {
        let event = serde_json::json!({ "Records": [{
            "eventSource": "aws:sqs", "messageAttributes": {},
            "attributes": { "AWSTraceHeader": XRAY_HEADER }
        }]});
        let result = extract_links_with(&event, &[Propagator::TraceContext], 128);
        assert!(result.links.is_empty());
    }

    // ── Kafka ───────────────────────────────────────────────────────

    #[test]
    fn kafka_links_cover_every_partition_with_partition_and_offset() {
        let event = kafka_event(serde_json::json!({
            "orders-0": [
                { "topic": "orders", "partition": 0, "offset": 15,
                  "headers": [{ "traceparent": bytes(W3C_HEADER) }] },
                { "topic": "orders", "partition": 0, "offset": 16, "headers": [] }
            ],
            "orders-1": [
                { "topic": "orders", "partition": 1, "offset": 7,
                  "headers": [{ "X-Amzn-Trace-Id": bytes(XRAY_HEADER) }] }
            ]
        }));

        let result = extract_links_with(&event, &DEFAULT_PROPAGATORS, 128);

        assert_eq!(trace_ids(&result.links), [W3C_TRACE_ID, XRAY_TRACE_ID]);
        let attributes: Vec<(String, String)> = result.links[1]
            .attributes
            .iter()
            .map(|kv| {
                (
                    kv.key.clone(),
                    format!("{:?}", kv.value.as_ref().unwrap().value),
                )
            })
            .collect();
        assert_eq!(
            attributes,
            [
                (
                    "messaging.destination.partition.id".to_string(),
                    "Some(StringValue(\"1\"))".to_string()
                ),
                ("kafka.offset".to_string(), "Some(IntValue(7))".to_string()),
            ]
        );
    }

    #[test]
    fn kafka_headers_match_case_insensitively_and_the_last_duplicate_wins() {
        let event = kafka_event(serde_json::json!({ "t-0": [{ "headers": [
            { "TraceParent": bytes("00-11112222333344445555666677778888-5555666677778888-01") },
            { "other": bytes("x") },
            { "traceparent": bytes(W3C_HEADER) }
        ]}]}));

        let result = extract_links_with(&event, &[Propagator::TraceContext], 128);

        assert_eq!(trace_ids(&result.links), [W3C_TRACE_ID]);
    }

    #[test]
    fn kafka_follows_the_propagator_order() {
        let event = kafka_event(serde_json::json!({ "t-0": [{ "headers": [
            { "traceparent": bytes(W3C_HEADER) },
            { "x-amzn-trace-id": bytes(XRAY_HEADER) }
        ]}]}));

        let links = |propagators: &[Propagator]| {
            trace_ids(&extract_links_with(&event, propagators, 128).links)
        };

        assert_eq!(links(&DEFAULT_PROPAGATORS), [XRAY_TRACE_ID]);
        assert_eq!(links(&[Propagator::TraceContext]), [W3C_TRACE_ID]);
    }

    #[test]
    fn kafka_skips_headers_that_are_not_utf8_bytes() {
        let event = kafka_event(serde_json::json!({ "t-0": [
            { "headers": [{ "traceparent": [255, 254] }] },
            { "headers": [{ "traceparent": [300] }] },
            { "headers": [{ "traceparent": W3C_HEADER }] },
            { "headers": "invalid" },
            {}
        ]}));

        let result = extract_links_with(&event, &DEFAULT_PROPAGATORS, 128);

        assert!(result.links.is_empty());
        assert_eq!(result.dropped_count, 0);
    }

    #[test]
    fn kafka_links_need_a_kafka_event_source() {
        let mut event = kafka_event(serde_json::json!({ "t-0": [
            { "headers": [{ "traceparent": bytes(W3C_HEADER) }] }
        ]}));
        event["eventSource"] = serde_json::json!("SelfManagedKafka");
        assert_eq!(
            extract_links_with(&event, &DEFAULT_PROPAGATORS, 128)
                .links
                .len(),
            1
        );

        event["eventSource"] = serde_json::json!("aws:other");
        assert!(extract_links_with(&event, &DEFAULT_PROPAGATORS, 128)
            .links
            .is_empty());
    }

    // ── parse_traceparent ───────────────────────────────────────────

    #[test]
    fn parse_traceparent_valid() {
        let traceparent = "00-026d2b5d090c15f6423df90800000000-157c058e59db86fb-01";
        let (trace_id, span_id) = parse_traceparent(traceparent).expect("should parse");

        assert_eq!(trace_id.len(), 16);
        assert_eq!(span_id.len(), 8);
        assert_eq!(hex::encode(&trace_id), "026d2b5d090c15f6423df90800000000");
        assert_eq!(hex::encode(&span_id), "157c058e59db86fb");
    }

    #[test]
    fn parse_traceparent_invalid_format() {
        assert!(parse_traceparent("invalid").is_none());
        assert!(parse_traceparent("00-abc-def-01").is_none());
        assert!(parse_traceparent("").is_none());
    }

    // ── parse_amzn_trace_id ─────────────────────────────────────────

    #[test]
    fn parse_amzn_trace_id_valid() {
        let val = "Root=1-698f814c-7708a2b018bc2cc4726a6288;Parent=f21a582b8b8134b9;Sampled=1";
        let (trace_id, span_id, sampled) = parse_amzn_trace_id(val).expect("should parse");

        assert_eq!(trace_id.len(), 16);
        assert_eq!(span_id.len(), 8);
        assert_eq!(hex::encode(&trace_id), "698f814c7708a2b018bc2cc4726a6288");
        assert_eq!(hex::encode(&span_id), "f21a582b8b8134b9");
        assert!(sampled);
    }

    #[test]
    fn parse_amzn_trace_id_missing_parent() {
        let val = "Root=1-698f814c-7708a2b018bc2cc4726a6288;Sampled=1";
        assert!(parse_amzn_trace_id(val).is_none());
    }

    #[test]
    fn parse_amzn_trace_id_missing_root() {
        let val = "Parent=f21a582b8b8134b9;Sampled=1";
        assert!(parse_amzn_trace_id(val).is_none());
    }

    #[test]
    fn parse_amzn_trace_id_invalid_hex() {
        let val = "Root=1-zzzzzzzz-zzzzzzzzzzzzzzzzzzzzzzzz;Parent=f21a582b8b8134b9;Sampled=1";
        assert!(parse_amzn_trace_id(val).is_none());
    }

    #[test]
    fn parse_amzn_trace_id_empty() {
        assert!(parse_amzn_trace_id("").is_none());
    }

    // ── extract_span_links: SQS with x-amzn-trace-id ───────────────

    #[test]
    #[serial]
    fn extract_sqs_link_from_amzn_trace_id() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {
                    "x-amzn-trace-id": {
                        "stringValue": "Root=1-698f814c-7708a2b018bc2cc4726a6288;Parent=f21a582b8b8134b9;Sampled=1",
                        "dataType": "String"
                    }
                }
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "698f814c7708a2b018bc2cc4726a6288"
        );
        assert_eq!(hex::encode(&links[0].span_id), "f21a582b8b8134b9");
    }

    #[test]
    #[serial]
    fn extract_sqs_link_prefers_amzn_trace_id_over_traceparent() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {
                    "x-amzn-trace-id": {
                        "stringValue": "Root=1-698f814c-7708a2b018bc2cc4726a6288;Parent=f21a582b8b8134b9;Sampled=1",
                        "dataType": "String"
                    },
                    "traceparent": {
                        "stringValue": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
                    }
                }
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        // Should use x-amzn-trace-id, NOT traceparent
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "698f814c7708a2b018bc2cc4726a6288"
        );
        assert_eq!(hex::encode(&links[0].span_id), "f21a582b8b8134b9");
    }

    #[test]
    #[serial]
    fn extract_sqs_link_falls_back_to_traceparent() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {
                    "traceparent": {
                        "stringValue": "00-026d2b5d090c15f6423df90800000000-157c058e59db86fb-01"
                    }
                }
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "026d2b5d090c15f6423df90800000000"
        );
        assert_eq!(hex::encode(&links[0].span_id), "157c058e59db86fb");
    }

    // ── extract_span_links: SQS with multiple records ───────────────

    #[test]
    #[serial]
    fn extract_sqs_links_with_multiple_records() {
        let payload = r#"{
            "Records": [
                {
                    "eventSource": "aws:sqs",
                    "messageAttributes": {
                        "traceparent": {
                            "stringValue": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
                        }
                    }
                },
                {
                    "eventSource": "aws:sqs",
                    "messageAttributes": {
                        "traceparent": {
                            "stringValue": "00-11112222333344445555666677778888-5555666677778888-01"
                        }
                    }
                }
            ]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 2);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "aaaabbbbccccddddeeeeffffaaaabbbb"
        );
        assert_eq!(
            hex::encode(&links[1].trace_id),
            "11112222333344445555666677778888"
        );
    }

    // ── extract_span_links: SQS edge cases ──────────────────────────

    #[test]
    #[serial]
    fn extract_sqs_links_handles_missing_traceparent() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {}
            }]
        }"#;

        let links = extract_span_links(payload);
        assert!(links.is_empty());
    }

    // ── extract_span_links: SNS ─────────────────────────────────────

    #[test]
    #[serial]
    fn extract_sns_links_with_valid_event() {
        let payload = r#"{
            "Records": [{
                "EventSource": "aws:sns",
                "Sns": {
                    "MessageAttributes": {
                        "traceparent": {
                            "Type": "String",
                            "Value": "00-0e9448e94692132e3aa97f4300000000-e17b75c674b168ae-01"
                        }
                    }
                }
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "0e9448e94692132e3aa97f4300000000"
        );
        assert_eq!(hex::encode(&links[0].span_id), "e17b75c674b168ae");
    }

    #[test]
    #[serial]
    fn extract_sns_links_prefers_amzn_trace_id_over_traceparent() {
        let payload = r#"{
            "Records": [{
                "EventSource": "aws:sns",
                "Sns": {
                    "MessageAttributes": {
                        "x-amzn-trace-id": {
                            "Type": "String",
                            "Value": "Root=1-698f814c-7708a2b018bc2cc4726a6288;Parent=f21a582b8b8134b9;Sampled=1"
                        },
                        "traceparent": {
                            "Type": "String",
                            "Value": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
                        }
                    }
                }
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "698f814c7708a2b018bc2cc4726a6288"
        );
        assert_eq!(hex::encode(&links[0].span_id), "f21a582b8b8134b9");
    }

    #[test]
    #[serial]
    fn extract_sns_link_from_pascal_case_amzn_trace_id() {
        let payload = r#"{
            "Records": [{
                "EventSource": "aws:sns",
                "Sns": {
                    "MessageAttributes": {
                        "X-Amzn-Trace-Id": {
                            "Type": "String",
                            "Value": "Root=1-6996a6f9-08f32e7c20ec74d82d37db76;Parent=15f532e60157ff64;Sampled=1;Lineage=1:0f5e8d6a:0"
                        },
                        "traceparent": {
                            "Type": "String",
                            "Value": "00-6996a6f908f32e7c20ec74d82d37db76-15f532e60157ff64-01"
                        }
                    }
                }
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "6996a6f908f32e7c20ec74d82d37db76"
        );
        assert_eq!(hex::encode(&links[0].span_id), "15f532e60157ff64");
    }

    #[test]
    #[serial]
    fn extract_sns_links_with_multiple_records() {
        let payload = r#"{
            "Records": [
                {
                    "EventSource": "aws:sns",
                    "Sns": {
                        "MessageAttributes": {
                            "traceparent": {
                                "Type": "String",
                                "Value": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
                            }
                        }
                    }
                },
                {
                    "EventSource": "aws:sns",
                    "Sns": {
                        "MessageAttributes": {
                            "traceparent": {
                                "Type": "String",
                                "Value": "00-11112222333344445555666677778888-5555666677778888-01"
                            }
                        }
                    }
                }
            ]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 2);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "aaaabbbbccccddddeeeeffffaaaabbbb"
        );
        assert_eq!(
            hex::encode(&links[1].trace_id),
            "11112222333344445555666677778888"
        );
    }

    #[test]
    #[serial]
    fn extract_sns_links_handles_missing_traceparent() {
        let payload = r#"{
            "Records": [{
                "EventSource": "aws:sns",
                "Sns": {
                    "MessageAttributes": {}
                }
            }]
        }"#;

        let links = extract_span_links(payload);
        assert!(links.is_empty());
    }

    #[test]
    #[serial]
    fn extract_sns_links_handles_missing_sns_object() {
        let payload = r#"{
            "Records": [{
                "EventSource": "aws:sns"
            }]
        }"#;

        let links = extract_span_links(payload);
        assert!(links.is_empty());
    }

    // ── extract_span_links: SNS via SQS ─────────────────────────────

    #[test]
    #[serial]
    fn extract_links_from_sns_via_sqs() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {},
                "body": "{\"Type\":\"Notification\",\"MessageId\":\"a5bc81a6\",\"MessageAttributes\":{\"traceparent\":{\"Type\":\"String\",\"Value\":\"00-547e30d6367841ef2fb1000600000000-d24fe80e627d602e-01\"}}}"
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "547e30d6367841ef2fb1000600000000"
        );
        assert_eq!(hex::encode(&links[0].span_id), "d24fe80e627d602e");
    }

    #[test]
    #[serial]
    fn extract_links_from_sns_via_sqs_prefers_direct_message_attributes() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {
                    "traceparent": {
                        "stringValue": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
                    }
                },
                "body": "{\"MessageAttributes\":{\"traceparent\":{\"Type\":\"String\",\"Value\":\"00-11112222333344445555666677778888-5555666677778888-01\"}}}"
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "aaaabbbbccccddddeeeeffffaaaabbbb"
        );
    }

    #[test]
    #[serial]
    fn extract_links_from_sns_via_sqs_with_amzn_trace_id_in_body() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {},
                "body": "{\"Type\":\"Notification\",\"MessageAttributes\":{\"x-amzn-trace-id\":{\"Type\":\"String\",\"Value\":\"Root=1-698f814c-7708a2b018bc2cc4726a6288;Parent=f21a582b8b8134b9;Sampled=1\"}}}"
            }]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "698f814c7708a2b018bc2cc4726a6288"
        );
        assert_eq!(hex::encode(&links[0].span_id), "f21a582b8b8134b9");
    }

    #[test]
    #[serial]
    fn extract_links_from_sns_via_sqs_handles_invalid_body_json() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {},
                "body": "not valid json"
            }]
        }"#;

        let links = extract_span_links(payload);
        assert!(links.is_empty());
    }

    #[test]
    #[serial]
    fn extract_links_from_sns_via_sqs_handles_body_without_traceparent() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:sqs",
                "messageAttributes": {},
                "body": "{\"Type\":\"Notification\",\"Message\":\"test\",\"MessageAttributes\":{}}"
            }]
        }"#;

        let links = extract_span_links(payload);
        assert!(links.is_empty());
    }

    // ── extract_span_links: Kinesis ─────────────────────────────────

    #[test]
    #[serial]
    fn extract_kinesis_link_from_amzn_trace_id() {
        // Decoded data: {"message":"hello","X-Amzn-Trace-Id":"Root=1-69930da5-56f73ce00e736a0e6081eba8;Parent=462fcf08cfbb8353;Sampled=1","traceparent":"00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"}
        let data_json = serde_json::json!({
            "message": "hello",
            "X-Amzn-Trace-Id": "Root=1-69930da5-56f73ce00e736a0e6081eba8;Parent=462fcf08cfbb8353;Sampled=1",
            "traceparent": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
        });
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(data_json.to_string());
        let payload = serde_json::json!({
            "Records": [{
                "eventSource": "aws:kinesis",
                "kinesis": {
                    "data": data_b64
                }
            }]
        });

        let links = extract_span_links(&payload.to_string());

        assert_eq!(links.len(), 1);
        // Should use X-Amzn-Trace-Id, NOT traceparent
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "69930da556f73ce00e736a0e6081eba8"
        );
        assert_eq!(hex::encode(&links[0].span_id), "462fcf08cfbb8353");
    }

    #[test]
    #[serial]
    fn extract_kinesis_link_falls_back_to_traceparent() {
        let data_json = serde_json::json!({
            "message": "hello",
            "traceparent": "00-026d2b5d090c15f6423df90800000000-157c058e59db86fb-01"
        });
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(data_json.to_string());
        let payload = serde_json::json!({
            "Records": [{
                "eventSource": "aws:kinesis",
                "kinesis": {
                    "data": data_b64
                }
            }]
        });

        let links = extract_span_links(&payload.to_string());

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "026d2b5d090c15f6423df90800000000"
        );
        assert_eq!(hex::encode(&links[0].span_id), "157c058e59db86fb");
    }

    #[test]
    #[serial]
    fn extract_kinesis_links_with_multiple_records() {
        let data1 = serde_json::json!({
            "traceparent": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
        });
        let data2 = serde_json::json!({
            "traceparent": "00-11112222333344445555666677778888-5555666677778888-01"
        });
        let b64_1 = base64::engine::general_purpose::STANDARD.encode(data1.to_string());
        let b64_2 = base64::engine::general_purpose::STANDARD.encode(data2.to_string());
        let payload = serde_json::json!({
            "Records": [
                {
                    "eventSource": "aws:kinesis",
                    "kinesis": { "data": b64_1 }
                },
                {
                    "eventSource": "aws:kinesis",
                    "kinesis": { "data": b64_2 }
                }
            ]
        });

        let links = extract_span_links(&payload.to_string());

        assert_eq!(links.len(), 2);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "aaaabbbbccccddddeeeeffffaaaabbbb"
        );
        assert_eq!(
            hex::encode(&links[1].trace_id),
            "11112222333344445555666677778888"
        );
    }

    #[test]
    #[serial]
    fn extract_kinesis_link_from_lowercase_amzn_trace_id() {
        let data_json = serde_json::json!({
            "message": "hello",
            "x-amzn-trace-id": "Root=1-69930da5-56f73ce00e736a0e6081eba8;Parent=462fcf08cfbb8353;Sampled=1",
            "traceparent": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
        });
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(data_json.to_string());
        let payload = serde_json::json!({
            "Records": [{
                "eventSource": "aws:kinesis",
                "kinesis": {
                    "data": data_b64
                }
            }]
        });

        let links = extract_span_links(&payload.to_string());

        assert_eq!(links.len(), 1);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "69930da556f73ce00e736a0e6081eba8"
        );
        assert_eq!(hex::encode(&links[0].span_id), "462fcf08cfbb8353");
    }

    #[test]
    #[serial]
    fn extract_kinesis_links_handles_invalid_base64() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:kinesis",
                "kinesis": {
                    "data": "!!!not-valid-base64!!!"
                }
            }]
        }"#;

        let links = extract_span_links(payload);
        assert!(links.is_empty());
    }

    #[test]
    #[serial]
    fn extract_kinesis_links_handles_non_json_data() {
        let data_b64 = base64::engine::general_purpose::STANDARD.encode("not json");
        let payload = serde_json::json!({
            "Records": [{
                "eventSource": "aws:kinesis",
                "kinesis": { "data": data_b64 }
            }]
        });

        let links = extract_span_links(&payload.to_string());
        assert!(links.is_empty());
    }

    #[test]
    #[serial]
    fn extract_kinesis_links_handles_missing_trace_context() {
        let data_json = serde_json::json!({"message": "hello"});
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(data_json.to_string());
        let payload = serde_json::json!({
            "Records": [{
                "eventSource": "aws:kinesis",
                "kinesis": { "data": data_b64 }
            }]
        });

        let links = extract_span_links(&payload.to_string());
        assert!(links.is_empty());
    }

    // ── extract_span_links: mixed / general ─────────────────────────

    #[test]
    #[serial]
    fn extract_links_with_mixed_sqs_and_sns() {
        let payload = r#"{
            "Records": [
                {
                    "eventSource": "aws:sqs",
                    "messageAttributes": {
                        "traceparent": {
                            "stringValue": "00-aaaabbbbccccddddeeeeffffaaaabbbb-1111222233334444-01"
                        }
                    }
                },
                {
                    "EventSource": "aws:sns",
                    "Sns": {
                        "MessageAttributes": {
                            "traceparent": {
                                "Type": "String",
                                "Value": "00-11112222333344445555666677778888-5555666677778888-01"
                            }
                        }
                    }
                }
            ]
        }"#;

        let links = extract_span_links(payload);

        assert_eq!(links.len(), 2);
        assert_eq!(
            hex::encode(&links[0].trace_id),
            "aaaabbbbccccddddeeeeffffaaaabbbb"
        );
        assert_eq!(
            hex::encode(&links[1].trace_id),
            "11112222333344445555666677778888"
        );
    }

    #[test]
    #[serial]
    fn extract_links_ignores_non_sqs_non_sns_events() {
        let payload = r#"{
            "Records": [{
                "eventSource": "aws:dynamodb",
                "messageAttributes": {
                    "traceparent": {
                        "stringValue": "00-026d2b5d090c15f6423df90800000000-157c058e59db86fb-01"
                    }
                }
            }]
        }"#;

        let links = extract_span_links(payload);
        assert!(links.is_empty());
    }

    #[test]
    #[serial]
    fn extract_links_handles_no_records() {
        let links = extract_span_links(r#"{"foo": "bar"}"#);
        assert!(links.is_empty());
    }
}
