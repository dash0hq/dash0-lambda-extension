# Dash0 Lambda Extension

An extension for capturing observability data from AWS Lambda invocations and shipping to Dash0.

## Table of Contents

- [Layer ARNs](#layer-arns)
- [Supported Regions](#supported-regions)
- [Configuration](#configuration)
  - [Required](#required)
  - [Optional](#optional)
  - [Feature Flags](#feature-flags)
  - [Secret Masking](#secret-masking)
- [Manual Instrumentation](#manual-instrumentation)
- [Extend Instrumentation](#extend-instrumentation)
  - [Node.js](#nodejs)
- [AWS Lambda Web Adapter](#aws-lambda-web-adapter)
- [Enrichment Attributes](#enrichment-attributes)
  - [Span Attributes](#span-attributes)
  - [Log Attributes](#log-attributes)
  - [Metrics](#metrics)
- [Serverless Framework Plugin](#serverless-framework-plugin)
- [Dockerized Lambdas](#dockerized-lambdas)

This extension has five main functionalities:
1. Enable auto-instrumentation for supported runtimes, which currently include Python, Node, Java.
2. Receive traces from auto/manual instrumentations, enrich with data acquired in the extension, and send to Dash0.
3. Detect runtime errors such as timeout or out of memory and create synthetic traces for them
4. Collect all logs and send to Dash0, correlated with the trace id of the invocation.
5. Create metrics for invocation duration, cold start duration, billed duration, and memory used.


## Layer ARNs

See the release page for the latest ARNs of the extension layers for each runtime.


## Supported Regions

The extension layers are published to the following AWS regions:

| Region | Location |
|---|---|
| `us-east-1` | US East (N. Virginia) |
| `us-east-2` | US East (Ohio) |
| `us-west-1` | US West (N. California) |
| `us-west-2` | US West (Oregon) |
| `ap-south-1` | Asia Pacific (Mumbai) |
| `ap-northeast-1` | Asia Pacific (Tokyo) |
| `ap-northeast-2` | Asia Pacific (Seoul) |
| `ap-northeast-3` | Asia Pacific (Osaka) |
| `ap-southeast-1` | Asia Pacific (Singapore) |
| `ap-southeast-2` | Asia Pacific (Sydney) |
| `ca-central-1` | Canada (Central) |
| `eu-central-1` | Europe (Frankfurt) |
| `eu-west-1` | Europe (Ireland) |
| `eu-west-2` | Europe (London) |
| `eu-west-3` | Europe (Paris) |
| `eu-north-1` | Europe (Stockholm) |
| `il-central-1` | Israel (Tel Aviv) |
| `sa-east-1` | South America (São Paulo) |


## Configuration

### Required

* `AWS_LAMBDA_EXEC_WRAPPER=/opt/wrapper` enables tracing on managed runtimes. If your function uses the [AWS Lambda Web Adapter](#aws-lambda-web-adapter), also configure the adapter's Runtime API proxy.

* `DASH0_ENDPOINT` - The integration endpoint for you organization in Dash0, i.e. `https://ingress.eu-west-1.aws.dash0.com:4318`.

* Either `DASH0_TOKEN` or `DASH0_TOKEN_SECRET_ARN` must be set (see below).

### Optional

* `DASH0_TOKEN` - The API token for your Dash0 project. Either this or `DASH0_TOKEN_SECRET_ARN` must be set.

* `DASH0_TOKEN_SECRET_ARN` - The ARN of an AWS Secrets Manager secret containing the Dash0 API token. Either this or `DASH0_TOKEN` must be set. If both are set, `DASH0_TOKEN` takes precedence.

* `DASH0_TOKEN_SECRET_KEY` - The JSON key within the secret to extract the token from. Required when the secret stored in `DASH0_TOKEN_SECRET_ARN` is a JSON object. If not set, the entire secret value is used as the token.

* `DASH0_DISABLE_AUTO_INSTRUMENTATION` - Auto-instrumentation can be turned off by this environment variable, which will result in creating synthetic traces by the extension for all invocations.

* `DASH0_SEND_ON_INVOCATION_END` - The extension has two modes of sending to the backend, either on invocation end or on the next invocation. The default is `true`. Sending on invocation end will increase the billed duration of the lambda, but not the response time. Sending on next invocation will decrease the billed duration since the sending will take place in parallel of the regular execution, but might delay the sending up to 7 minutes in case of last invocation in the container.

  Within a flush, traces, OTLP logs, Lambda telemetry logs, and metrics are exported concurrently as separate OTLP requests, with up to four requests in flight. The flush waits for every export, including retries, to finish. Each stream still sends its chunks sequentially. Concurrent exports need more working memory than sequential exports; see the [export benchmarks](benchmarks/README.md#high-volume-export-hardening).

  With `DASH0_NEXT`, the final flush can overlap one early flush if their combined estimated size fits within `DASH0_MAX_BUFFER_SIZE`. This allows up to eight requests in flight. The later batch can arrive first. The extension waits for both batches, including retries, before it finishes the invocation.

  If the log tee is still parsing a burst when the final flush starts, parsing continues during export. The extension gives the parser up to one second from the start of the final flush, then sends any remaining parsed lines. That last send can add another network round trip. If the parser misses the deadline, the extension logs a warning and lines may arrive on a later invocation.

* `DASH0_EXTENSION_LOG_LEVEL` - Log level for the extension itself. Valid values: `trace`, `debug`, `info`, `warn`, `error`. Default: `warn`.

* `DASH0_DISTRO_DEBUG` - When set to true, additional logs related to tracing and auto-instrumentation will be emitted. Default: `false`.

* `DASH0_FLUSH_THRESHOLD` - Buffered telemetry (traces, logs and metrics together), in KB, that triggers a send while the invocation is still running. Default: `2048`.
* `DASH0_FLUSH_INTERVAL` - Longest time, in milliseconds, that buffered telemetry waits while the invocation is still running. `0` turns off time-based flushing. Default: `10000`. Short invocations reach neither limit and are sent once at invocation end. Function logs of a running invocation are sent once the extension knows the trace and span they link to (in the default mode, when the first span of the invocation arrives); until then they stay buffered, up to `DASH0_FLUSH_THRESHOLD`.
* `DASH0_MAX_BUFFER_SIZE` - Limit, in KB, for queued telemetry. Telemetry received while the buffer is full is dropped and the extension logs a warning. This is not a limit on total extension memory: batches already being exported, encoding/compression buffers, and connections also consume memory. Default: 10% of the function memory, between 8 MiB and 64 MiB.
* `MIMALLOC_*` - The extension allocates with [mimalloc](https://github.com/microsoft/mimalloc). The layer sets `MIMALLOC_ALLOW_THP=0`, `MIMALLOC_ARENA_EAGER_COMMIT=0`, `MIMALLOC_PURGE_DELAY=0` and `MIMALLOC_PAGE_COMMIT_ON_DEMAND=1` for the extension to keep its memory low; a `MIMALLOC_*` variable set on the function overrides them, for the extension too.
* `DASH0_REQUEST_TIMEOUT` - Timeout in milliseconds for HTTP requests to the backend. Default: `2000`.

* `DASH0_CREATE_PAYLOAD_LOG_RECORDS` - When set to `true` (the default), the extension creates `dash0_payload` log records for the Lambda event, the return value, and HTTP request and response bodies. HTTP bodies are taken off their spans in both modes; other captured payloads, such as messaging, RPC and database attributes, stay on their spans. Set to `false` to disable these logs. Default: `true`.

* `DASH0_DISABLE_TELEMETRY_LOG_COLLECTION` - When set to `true`, disables collecting logs from the [Lambda Telemetry API](https://docs.aws.amazon.com/lambda/latest/dg/telemetry-api.html). Default: `false`. When Lambda drops function logs because they are written faster than it delivers them, the extension sends a `WARN` log record with the number of dropped records and bytes.

* `DASH0_DISABLE_TELEMETRY_METRICS` - When set to `true`, disables emission of the supplementary FaaS metrics (`faas.invoke_duration`, `faas.init_duration`, `dash0.faas.billed_duration`, `faas.mem_usage`). Default: `false`.

* `DASH0_DISABLE_TELEMETRY_TRACES` - When set to `true`, disables both auto-instrumentation and any synthetic spans created by the extension (including error-path synthetic traces). Stronger than `DASH0_DISABLE_AUTO_INSTRUMENTATION`, which only disables auto-instrumentation while still emitting synthetic spans. Default: `false`.

* `DASH0_NEXT` - Preview. When set to `true`, turns on the extension's next invocation-tracking behavior, which is still in development and may change between releases. Today it:
  * tracks the end of each invocation separately, so a late or repeated `platform.runtimeDone` event no longer drops or duplicates spans;
  * captures function logs live through the wrapper (the log tee) instead of from the Lambda Telemetry API. The wrapper sends the runtime's stdout, stderr and log channel through the extension, which forwards every byte unchanged, so CloudWatch still receives all logs. Logs reach the extension within about a millisecond and are attributed to the invocation the runtime is handling. Functions without the wrapper keep using the Telemetry API.
  * with the log tee, ends a successful warm invocation as soon as the runtime asks for its next event, instead of waiting for the Telemetry API's `platform.runtimeDone`. This cuts the time the extension adds after the handler returns by about 50 ms. The first invocation of an execution environment and failed invocations still wait for the Telemetry API.

  `DASH0_NEXT` needs at least 256 MB of function memory. Lambda gives a function CPU in proportion to its memory, and at 128 MB the extension parsing logs competes with the handler: a function that logs 100 or more lines per invocation runs 20–35% longer than without `DASH0_NEXT`. Below 256 MB the extension logs a warning at startup and keeps working.

  With the log tee, the function's output passes through the extension process. If the extension crashes or is killed, Lambda fails the invocation with `Extension.Crash`, and output the function writes after the crash is missing from CloudWatch. If the extension hangs without exiting, the function blocks once about 1 MiB of unread output has built up. Set `DASH0_DISABLE_LOG_TEE` if that risk is not acceptable.

  The log tee exports each log line as one record of at most 1 MiB, the most Dash0 accepts. A longer line from the runtime's logger (`console.log`, Python `logging`, the Java `LambdaLogger`) keeps its first 1 MiB and its timestamp and drops the rest. Its record carries the line's full length in bytes as `dash0.faas.log_original_bytes`. A longer run of raw stdout or stderr without a newline is cut into records of 1 MiB. For comparison, Lambda splits lines into pieces of about 1 MB on their way to CloudWatch and drops the start of lines longer than about 4 MB.

  When the extension falls behind and does not export some function logs, it exports a `WARN` record with the invocation that names how many bytes are missing (attribute `dash0.faas.log_dropped_bytes`). If the log tee stops copying a channel, the extension exports one `ERROR` record naming that channel (attribute `dash0.faas.log_channel`). The function logs from that channel stay out of Dash0 until Lambda recycles the execution environment. CloudWatch receives every byte in both cases.

  Default: `false`.

* `DASH0_DISABLE_LOG_TEE` - When set to `true` together with `DASH0_NEXT`, turns off the log tee and collects function logs from the Telemetry API as without `DASH0_NEXT`. Default: `false`.

* `DASH0_DATASET` - When set, the extension adds a `Dash0-Dataset` header to all OTLP export requests, routing telemetry to the specified dataset in the Dash0 backend.

* `SSL_CERT_FILE` / `SSL_CERT_DIR` - The CA certificates the extension trusts for its HTTPS connections (exports to Dash0 and the Secrets Manager token fetch). By default it reads only the system CA bundle file, such as `/etc/ssl/certs/ca-certificates.crt`, and does not scan the certificate directories. If you trust a custom CA, for example for a proxy in a container image, add it to the bundle with `update-ca-certificates` or `update-ca-trust`, or point `SSL_CERT_FILE` or `SSL_CERT_DIR` at it. When either variable is set, the extension uses only those locations.

* `DASH0_XRAY_TRACES_ENABLED` - When set to `true`, the extension preserves the original X-Ray trace context instead of creating supplementary spans. Use this when AWS X-Ray active tracing is enabled on the Lambda function and X-Ray traces reach Dash0. Function logs then link to the Lambda function segment from X-Ray. Lambda records that segment only for sampled requests with active tracing; otherwise, for example with PassThrough tracing behind a traced API Gateway, logs link to the handler span. Default: `false`.

The four `API_GATEWAY` variables below also apply to Application Load Balancer-triggered invocations; the names are kept for backwards compatibility.

* `DASH0_ENABLE_API_GATEWAY_SPAN_NAME` - When set to `true`, renames the handler span for an HTTP-triggered invocation (API Gateway REST API v1, HTTP API v2 proxy integration, or ALB) to `<method> <route>`, e.g. `GET /pets/{id}`. ALB reports no route, so those spans are named after the bare method (e.g. `GET`). Off by default, so existing span names don't change under you. Default: `false`.

* `DASH0_API_GATEWAY_REQUEST_HEADERS_TO_CAPTURE` - Comma-separated, case-insensitive list of request header names to capture as `http.request.header.<name>` span attributes for API Gateway- and ALB-triggered invocations. Empty by default: headers may carry PII, auth tokens, or cookies, so none are captured unless named here.

  Example: `DASH0_API_GATEWAY_REQUEST_HEADERS_TO_CAPTURE=content-type,x-request-id`

* `DASH0_API_GATEWAY_RESPONSE_HEADERS_TO_CAPTURE` - Same as above, but for the handler's response headers, captured as `http.response.header.<name>`.

* `DASH0_CAPTURE_API_GATEWAY_QUERY_STRING` - When set to `true`, captures the request query string as `url.query` for API Gateway- and ALB-triggered invocations. Off by default: query strings can carry signed-URL tokens or other sensitive values. Default: `false`.

* `DASH0_HTTP_4XX_AS_ERROR` - When set to `true`, a 4xx `statusCode` returned by an HTTP-triggered invocation (API Gateway, ALB, or a Function URL) marks the span as an error, the same as a 5xx. Off by default, following the OpenTelemetry HTTP semantic conventions. See [Span status](#span-status). Default: `false`.

* `DASH0_DISABLE_PYTHON_DEPENDENCY_CHECK` - Python only. On startup, the Python distribution checks whether its own dependencies conflict with the versions installed in the function, and skips loading the auto-instrumentation if they do. When set to `true`, that check is skipped and the distribution loads regardless. Use this if the check reports a false positive; note that a real conflict may cause the function to fail at runtime. Default: `false`.

* `DASH0_JAVA_SDK_SELF_METRICS_ENABLED` - Java only. When set to `true`, exports the OpenTelemetry SDK's self-metrics (`otlp.exporter.seen`, `otlp.exporter.exported`, `queueSize`, `processedSpans`, `processedLogs`). Default: `false`.

* `DASH0_JAVA_RUNTIME_METRICS_ENABLED` - Java only. When set to `true`, exports the JVM runtime metrics (`jvm.*`). Default: `false`.

### Feature Flags

Every setting that turns a feature on or off, with its default. Set a flag to `true` or `false` on the function. The details are in [Optional](#optional) and [Secret Masking](#secret-masking).

| Flag | Default | What `true` does | Status |
|---|---|---|---|
| `DASH0_SEND_ON_INVOCATION_END` | `true` | Sends telemetry when the invocation ends; `false` sends it during the next invocation | Stable |
| `DASH0_CREATE_PAYLOAD_LOG_RECORDS` | `true` | Creates `dash0_payload` log records for the event, the return value and HTTP bodies | Stable |
| `DASH0_DISABLE_AUTO_INSTRUMENTATION` | `false` | Turns off auto-instrumentation; the extension still creates synthetic spans | Stable |
| `DASH0_DISABLE_TELEMETRY_TRACES` | `false` | Turns off auto-instrumentation and all synthetic spans | Stable |
| `DASH0_DISABLE_TELEMETRY_LOG_COLLECTION` | `false` | Stops collecting logs from the Lambda Telemetry API | Stable |
| `DASH0_DISABLE_TELEMETRY_METRICS` | `false` | Stops emitting the FaaS metrics | Stable |
| `DASH0_XRAY_TRACES_ENABLED` | `false` | Keeps the X-Ray trace context instead of creating supplementary spans | Stable |
| `DASH0_ENABLE_API_GATEWAY_SPAN_NAME` | `false` | Names HTTP-triggered handler spans `<method> <route>` | Stable |
| `DASH0_CAPTURE_API_GATEWAY_QUERY_STRING` | `false` | Captures the query string of API Gateway and ALB requests as `url.query` | Stable |
| `DASH0_HTTP_4XX_AS_ERROR` | `false` | Marks spans of HTTP-triggered invocations that return 4xx as errors | Stable |
| `DASH0_MASK_SPAN_ATTRIBUTES` | unset | Masks top-level span attributes by name (also takes a JSON array of patterns) | Stable, opt-in |
| `DASH0_DISTRO_DEBUG` | `false` | Emits debug logs from tracing and auto-instrumentation | Stable |
| `DASH0_DISABLE_PYTHON_DEPENDENCY_CHECK` | `false` | Python only. Skips the startup dependency-conflict check | Stable |
| `DASH0_INSTRUMENT_GRPC_PAYLOADS` | `true` | Python only. Captures gRPC message payloads | Stable |
| `DASH0_JAVA_SDK_SELF_METRICS_ENABLED` | `false` | Java only. Exports the OpenTelemetry SDK's self-metrics | Stable |
| `DASH0_JAVA_RUNTIME_METRICS_ENABLED` | `false` | Java only. Exports the JVM runtime metrics | Stable |
| `DASH0_NEXT` | `false` | Turns on the next invocation tracking and the log tee | Preview |
| `DASH0_DISABLE_LOG_TEE` | `false` | With `DASH0_NEXT`, turns the log tee off again | Preview |
| `DASH0_MASK_IN_EXTENSION` | `false` | The extension applies the `DASH0_MASK_*` rules to the payloads of every runtime when it exports them ([details](docs/masking.md#masking-in-the-extension-experimental)) | Experimental |

### Secret Masking

The extension masks sensitive data in the payloads it captures. Any JSON key matching one of these patterns (case-insensitive) has its value replaced with `****`:

- `.*pass.*`
- `.*key.*`
- `.*secret.*`
- `.*credential.*`
- `.*passphrase.*`
- `.*token.*`
- `.*signature.*`
- `.*authorization.*`
- `.*cookie.*`

[Secret masking by example](docs/masking.md) shows what each option below does to the captured span attributes, with the payload before and after masking.

Masking applies to Lambda event and response payloads and to environment variables captured in traces, in every runtime. Masking of the payloads captured by the auto-instrumentation depends on the runtime:

| | Node.js | Python | Java |
|---|---|---|---|
| Lambda event and response payloads | ✅ | ✅ | ✅ |
| Environment variables (`DASH0_MASK_ENV_VARS`) | ✅ | ✅ | ✅ |
| Top-level span attributes (`DASH0_MASK_SPAN_ATTRIBUTES`, opt-in) | ✅ | ✅ | ✅ |
| Payloads captured by the auto-instrumentation (`DASH0_MASK_RULES`) | ✅ | ⚠️ ¹ | ❌ |
| `DASH0_MASK_RULES=all` | ✅ | ❌ | ❌ |
| `DASH0_MASK_REQUEST_BODY` | ✅ | ⚠️ ¹ | ❌ |
| `DASH0_MASK_RESPONSE_BODY` | ✅ | ⚠️ ¹ | ❌ |
| `DASH0_MASK_REQUEST_HEADERS` | ✅ | ⚠️ ¹ | ❌ |
| `DASH0_MASK_RESPONSE_HEADERS` | ✅ | ⚠️ ¹ | ❌ |
| `DASH0_MASK_QUERY_PARAMS` | ✅ | ❌ | ❌ |
| Kafka and RabbitMQ messages sent (masked with `DASH0_MASK_QUERY_PARAMS`) | ✅ | ❌ | ❌ |
| Keys inside a JSON string body, e.g. an SQS `MessageBody` | ⚠️ JSON HTTP bodies only | ✅ strings starting with `{` | ❌ |

¹ Python masks HTTP headers (except from `requests` and Django), AWS SDK payloads, FastAPI bodies, and MongoDB and PostgreSQL results. Bodies from `requests`, `httpx` and Django, and Redis, Kafka and RabbitMQ payloads, are not masked.

In Python, patterns must match from the start of the key, so write `.*email.*`, not `email`. Some payloads are never masked, such as gRPC messages and PostgreSQL query parameters in Node.js. [Secret masking by example](docs/masking.md) lists them for each runtime.

Masking matches keys. Where a body is a string that is not parsed, such as an SQS `MessageBody` in Node.js, mask it as a whole (see `all` below) or by its key (e.g. `.*MessageBody.*`).

**Custom masking rules:**

The payload and environment-variable settings below take a JSON array of regex patterns. Write patterns as `.*name.*` so they match anywhere in the key in every runtime. A value that is not a JSON array is ignored with a warning in the function's logs, and the fallback applies (`DASH0_MASK_RULES`, or the defaults).

* `DASH0_MASK_RULES` - Patterns for all payloads. When set, this **replaces** the default patterns, so list the defaults too if you want to keep them.

  Example: `DASH0_MASK_RULES='[".*pass.*", ".*key.*", ".*secret.*", ".*credential.*", ".*passphrase.*", ".*token.*", ".*signature.*", ".*authorization.*", ".*cookie.*", ".*email.*"]'`

  This list also applies to environment variables unless `DASH0_MASK_ENV_VARS` is set. Keep `.*key.*`, `.*secret.*` and `.*token.*` in it, or the function's `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` are sent unmasked.

* `DASH0_MASK_ENV_VARS` - Patterns for environment variables captured in traces. Falls back to `DASH0_MASK_RULES` (or the defaults). Every environment variable is captured, including the AWS credentials, so keep `.*key.*`, `.*secret.*` and `.*token.*` in the list.

  Example: `DASH0_MASK_ENV_VARS='[".*pass.*", ".*key.*", ".*secret.*", ".*credential.*", ".*token.*", ".*DATABASE_URL.*"]'`

* `DASH0_MASK_SPAN_ATTRIBUTES` - Opt-in masking of top-level span attributes, in every runtime, including manual instrumentation. Unset or `false` leaves the existing behavior unchanged. `true` uses `DASH0_MASK_RULES`, or the defaults when it is unset. A JSON array supplies independent rules, for example `DASH0_MASK_SPAN_ATTRIBUTES='["^user[.]email$", ".*token.*"]'`. `[]` disables this additional masking pass.

  Patterns match attribute names case-insensitively. Each match replaces the entire value with the string `****`, regardless of its original type. Attribute names stay unchanged; values are not inspected or parsed. This does not mask resource attributes, span events, links, span names, or payloads already moved into log records. Invalid settings or regex patterns log a warning and disable this additional pass. `all` is not supported; use `[".*"]` to mask every top-level span attribute value.

**Per-payload masking rules:**

These override `DASH0_MASK_RULES` for one kind of payload captured by the auto-instrumentation (see the table above for runtime support). When not set, that payload uses `DASH0_MASK_RULES` (or the defaults). Instead of a JSON array, each also accepts the value `all`, which replaces the whole payload with `****`.

| Variable | Applies to |
|---|---|
| `DASH0_MASK_REQUEST_BODY` | HTTP request bodies, SQS `SendMessage`/`SendMessageBatch` bodies |
| `DASH0_MASK_RESPONSE_BODY` | HTTP response bodies, SQS `ReceiveMessage` bodies |
| `DASH0_MASK_REQUEST_HEADERS` | HTTP request headers |
| `DASH0_MASK_RESPONSE_HEADERS` | HTTP response headers |
| `DASH0_MASK_QUERY_PARAMS` | HTTP query parameters |

Examples:
- Never capture outgoing HTTP request bodies or sent SQS messages: `DASH0_MASK_REQUEST_BODY=all`. Received messages need `DASH0_MASK_RESPONSE_BODY=all`. The bodies of SQS messages that trigger your function are part of the Lambda event, which only `DASH0_MASK_RULES` covers.
- Keep the defaults and also mask SQS message bodies: `DASH0_MASK_RULES='[".*pass.*", ".*key.*", ".*secret.*", ".*credential.*", ".*passphrase.*", ".*token.*", ".*signature.*", ".*authorization.*", ".*cookie.*", ".*MessageBody.*"]'`

**Experimental: masking in the extension.** Set `DASH0_MASK_IN_EXTENSION=true` to have the extension apply the `DASH0_MASK_*` variables to the payload attributes of every runtime (HTTP bodies, headers and query strings, messaging and RPC payloads, MongoDB commands, OTLP log records) when it exports them, after your function has responded. The language distros keep masking as well. Function output to CloudWatch is never masked. See [Masking in the extension](docs/masking.md#masking-in-the-extension-experimental).

## Manual Instrumentation

If you prefer to set up OpenTelemetry instrumentation yourself instead of relying on the extension's auto-instrumentation, you can use the manual layer and point your OTLP exporters to the extension's local endpoint. The extension will receive the telemetry, enrich it, and forward it to Dash0.

Published layers declare compatible runtimes for the Lambda console's runtime filter. The Node.js, Python, and Java lists come from `integration-tests/runtimes.ts`. The manual layer declares their union plus `provided.al2` and `provided.al2023`, because it has no language-specific distro and also supports custom runtimes. This metadata is not an attachment restriction. For other runtimes, add the manual layer by ARN. Lambda allows at most 15 runtime entries per layer version. Publishing fails before the API call if a derived list exceeds that limit, rather than silently dropping runtimes.

1. Add the manual layer to your Lambda function: `arn:aws:lambda:<region>:115813213817:layer:dash0-extension-manual:<version>`.
2. Configure your OTLP trace exporter to send to `http://127.0.0.1:9009/v1/traces`.
3. If exporting metrics, configure your OTLP metric exporter to send to `http://127.0.0.1:9009/v1/metrics`.
4. Make sure to flush all telemetry before the Lambda invocation completes (e.g., in a response hook or before returning the response).

## Extend Instrumentation

### Node.js

The Node.js layer calls `globalThis.configureTracer` and `globalThis.configureMeter`, if they are defined, with the tracer and meter provider configs it would use. Each key the hook returns replaces the default for that key, and the layer builds the provider from the result. Use `configureTracer` to add your own span processors, for example one that adds an attribute to every span, and `configureMeter` to add metric readers or views:

```js
// otel-extension.mjs, shipped in your deployment package
globalThis.configureTracer = (defaultConfig) => ({
  spanProcessors: [
    ...defaultConfig.spanProcessors,
    {
      onStart(span) { span.setAttribute('my.custom.attribute', 'hello'); },
      onEnd() {},
      forceFlush: () => Promise.resolve(),
      shutdown: () => Promise.resolve(),
    },
  ],
});
```

1. Assign the functions to `globalThis`. A module-level `const configureTracer` is not visible to the layer.
2. Load the file before the layer by setting `NODE_OPTIONS=--import /var/task/otel-extension.mjs` on the function. The layer appends its own `--import /opt/init.mjs` after it.
3. Keep `defaultConfig.spanProcessors` and `defaultConfig.readers`: they export the spans and metrics to the extension.
4. Return the config synchronously. If a hook returns anything other than an object, such as nothing or a Promise, the layer logs an error and uses its default config.
5. The layer does not expose OpenTelemetry packages to your code. Bundle the packages your extension file imports, such as `@opentelemetry/api`, in your deployment package.

The hooks have the same names and signatures as in the [OpenTelemetry Lambda layer](https://github.com/open-telemetry/opentelemetry-lambda/blob/cf4515c3895254c0c4b29e86fc78732163883898/nodejs/packages/layer/src/wrapper.ts), with these differences:

- The upstream layer passes empty `spanProcessors` and `readers`, so hooks written for it add their own OTLP exporter. With this layer, that exporter sends a second copy to its own endpoint: by default `localhost:4318`, where nothing listens, so it only logs export errors. Remove it and keep the defaults, which already export to the extension.
- The upstream layer marks both hooks as deprecated in favor of `configureSdk`. This layer doesn't support `configureSdk`, or upstream's other hooks.


## AWS Lambda Web Adapter

For ZIP functions on managed runtimes, configure the layers in AWS or your infrastructure code. The Dash0 UI doesn't configure the adapter proxy yet. Keep the adapter's default buffered response mode.

Keep the [AWS Lambda Web Adapter layer](https://github.com/aws/aws-lambda-web-adapter) and the existing handler (for example, `run.sh`). Attach the Dash0 layer for your runtime. In addition to the [endpoint and credentials](#required), replace `/opt/bootstrap` with `/opt/wrapper` and set the proxy **on the Lambda function**:

```bash
AWS_LAMBDA_EXEC_WRAPPER=/opt/wrapper
AWS_LWA_LAMBDA_RUNTIME_API_PROXY=127.0.0.1:9009
```

Dash0 detects the adapter, loads the Node.js preload, Python startup hook or Java agent, then runs `/opt/bootstrap`. Keep the environment intact in your startup script. The [manual layer](#manual-instrumentation) requires your own application SDK.

If application spans are missing, check that the wrapper is `/opt/wrapper`, not `/opt/bootstrap`. If invocation details are missing, check the proxy setting. The adapter runs in a separate process, so setting it in `run.sh` is too late. `AWS_LWA_PORT` is the web server's port, not the proxy port.

See [Web Adapter troubleshooting](docs/web-adapter.md) for startup examples, trace checks, and how to remove Dash0 without breaking the server.

## Enrichment Attributes

The extension enriches telemetry data with additional attributes beyond what the auto-instrumentation provides.

### API Gateway and Application Load Balancer

When a Lambda is invoked over HTTP, the extension recognizes the trigger shape and adds HTTP semantic-convention attributes to the handler span:

* **REST API (v1), proxy integration** - detected by a top-level `httpMethod` field alongside `requestContext`.
* **HTTP API (v2), proxy integration** - detected by `requestContext.http` alongside a top-level `rawPath` field.
* **Application Load Balancer** - detected by a `requestContext.elb` object. ALB events also carry a top-level `httpMethod`, so this check runs first to keep them from being reported as REST API (v1).

**Lambda Function URLs** are also covered, with no extra detection logic needed: AWS defines the Function URL invocation event as the same shape as an HTTP API (v2) proxy integration event (`requestContext.http` + top-level `rawPath`), so it's picked up by the v2 path above. The one difference is `http.route`, which is always `$default` for Function URLs, since they have no route concept of their own - `requestContext.routeKey` is always `$default` for this trigger type.

This runs independently of the in-function OpenTelemetry SDK: the extension already parses the raw invoke event and the raw return payload for every invocation (see [Manual Instrumentation](#manual-instrumentation) for how telemetry reaches the extension). As a result, these attributes appear for every supported Lambda runtime (Node.js, Python, Java, .NET, Go), and even when auto-instrumentation is disabled and the extension builds a synthetic trace itself.

| Attribute | REST API (v1) source | HTTP API (v2) source | ALB source |
|---|---|---|---|
| `http.request.method` | `httpMethod` | `requestContext.http.method` | `httpMethod` |
| `url.path` | `path` | `rawPath` | `path` |
| `url.scheme` | always `https` | same | the `x-forwarded-proto` header |
| `http.route` | `resource`, as-is (e.g. `/pets/{id}`) | `requestContext.routeKey` with the leading method stripped | *not available* |
| `server.address` / `server.port` | `requestContext.domainName` / always `443` | same | the `host` header, split on a trailing port; port falls back to `x-forwarded-port` |
| `client.address` | `requestContext.identity.sourceIp` | `requestContext.http.sourceIp` | first entry of the `x-forwarded-for` header |
| `network.protocol.version` | parsed from `requestContext.protocol` (e.g. `HTTP/1.1` -> `1.1`) | parsed from `requestContext.http.protocol` | *not available* |
| `http.response.status_code` | `statusCode` from the handler's proxy-integration return payload (`{ statusCode, headers, body }`) | same | same |

#### ALB specifics

ALB reports no route template (there is no `resource` or `routeKey` field), so `http.route` is left unset rather than filled in with the high-cardinality request path. Likewise there is no protocol field, so `network.protocol.version` is omitted. Because ALB listeners serve plain HTTP as well as HTTPS, `url.scheme` follows `x-forwarded-proto` instead of being hardcoded to `https` as it is for API Gateway.

Target groups with the `lambda.multi_value_headers.enabled` attribute send `multiValueHeaders` and `multiValueQueryStringParameters` *instead of* `headers` and `queryStringParameters`, in both directions. Both shapes are handled. A header that appears multiple times is captured as a single comma-separated value, so `http.request.header.<name>` stays a string in either configuration.

Health-check invocations (`user-agent: ELB-HealthChecker/2.0`) carry no `host` and no forwarding headers, so they yield just `http.request.method` and `url.path`.

Request attributes and the response status code are captured unconditionally, since none of them carry PII. Three behaviors are opt-in via environment variables, each defaulting to off so nothing changes for existing users until you ask for it. The variables are named after API Gateway for backwards compatibility, but they apply to ALB-triggered invocations too:

* Renaming the span from the default handler name to `<method> <route>` (e.g. `GET /pets/{id}`) - `DASH0_ENABLE_API_GATEWAY_SPAN_NAME`. For ALB, where no route is available, the span is named after the bare method (e.g. `GET`), per the HTTP semantic conventions.
* Capturing specific request or response headers as `http.request.header.<name>` / `http.response.header.<name>` - `DASH0_API_GATEWAY_REQUEST_HEADERS_TO_CAPTURE` / `DASH0_API_GATEWAY_RESPONSE_HEADERS_TO_CAPTURE`, each an explicit allow-list rather than "capture all headers", since headers can carry auth tokens or cookies.
* Capturing the request query string as `url.query` - `DASH0_CAPTURE_API_GATEWAY_QUERY_STRING`, since query strings can carry signed-URL tokens or other secrets.

See [Configuration](#configuration) for the exact syntax of each variable.

#### Span status

The extension sets the span status from the `statusCode` in the handler's return payload, following the [OpenTelemetry HTTP semantic conventions for server spans](https://opentelemetry.io/docs/specs/semconv/http/http-spans/#status):

* **5xx, or a code outside 100-599** - status `ERROR` with the status code as its message, `error.type` set to the status code (e.g. `"503"`), and an `exception` event. The event's `exception.message` is taken from the `error`, `message` or `errorMessage` field of a JSON response body, or else the body itself, after [masking](#secret-masking).
* **4xx** - status stays `UNSET` and no `exception` event is added: the function handled the request as designed, and the client sent a request it couldn't serve. `http.response.status_code` still records the code, so 4xx responses remain queryable. To mark them as errors too, set `DASH0_HTTP_4XX_AS_ERROR=true`.
* **1xx-3xx** - status stays `UNSET`.

This applies to both the handler span and the SERVER span that the extension builds for the invocation. Other triggers, such as SQS or EventBridge, get no status from a `statusCode` field in the return value: Lambda ignores it for them. An unhandled error or a timeout marks the span as an error regardless of the trigger.

The response body that `exception.message` comes from is also in the `lambda_return_value` [payload log record](docs/masking.md#lambda-event-and-return-value) of the invocation, for 4xx responses too.

### Span Attributes

The following attributes are added to spans by the extension (if relevant):

| Attribute | Type | Description |
|---|---|---|
| `faas.invocation_id` | string | The AWS request ID of the current invocation. |
| `faas.trigger` | string | The event source that triggered the Lambda (e.g., `aws:sqs`, `aws:dynamodb`, `aws:event_bridge`, `aws:kafka`, `SelfManagedKafka`). Extracted from the event payload. |
| `faas.init_duration` | double | The cold start initialization duration in milliseconds. Only present on cold start invocations. |
| `dash0.faas.record_count` | int | The number of records in a batch event (SQS, DynamoDB Streams, Kinesis, SNS, Kafka). |
| `dash0.faas.trigger_arn` | string | The ARN of the event source (e.g., SQS queue ARN, DynamoDB stream ARN, SNS topic ARN, MSK cluster ARN). |
| `messaging.system` | string | `kafka` for Amazon MSK and self-managed Kafka, `aws_sqs` for SQS, `aws.sns` for SNS, and `aws.kinesis` for Kinesis triggers. Messaging-triggered invocations only. |
| `messaging.operation.type`, `messaging.operation.name` | string | `process`. Messaging-triggered invocations only. |
| `messaging.destination.name` | string | The Kafka topic, SQS queue, SNS topic, or Kinesis stream name. Only when every record in the batch comes from the same one. |
| `messaging.destination.partition.id` | string | The Kafka partition, or the Kinesis shard ID. Only when every record in the batch comes from the same topic and partition, or the same shard. |
| `messaging.batch.message_count` | int | The number of records in the batch, across all partitions or shards. Kafka-, SQS-, and Kinesis-triggered invocations, including batches of one record. Not set for SNS, which delivers one message per invocation. |
| `dash0.faas.event_bridge_source` | string | The `source` field from an EventBridge event. |
| `dash0.faas.event_bridge_detail_type` | string | The `detail-type` field from an EventBridge event. |
| `http.request.method` | string | The HTTP method. API Gateway- and ALB-triggered invocations only. |
| `url.path` | string | The request path. API Gateway- and ALB-triggered invocations only. |
| `url.scheme` | string | Always `https` for API Gateway; from `x-forwarded-proto` for ALB. |
| `http.route` | string | The matched route template, as reported by API Gateway (e.g. `/pets/{id}`). API Gateway-triggered invocations only - ALB reports no route. |
| `server.address` | string | The API Gateway domain name, or the `host` header for ALB. |
| `server.port` | int | Always `443` for API Gateway; from the `host` header or `x-forwarded-port` for ALB. |
| `client.address` | string | The caller's source IP. API Gateway- and ALB-triggered invocations only. |
| `network.protocol.version` | string | The HTTP protocol version (e.g. `1.1`). API Gateway-triggered invocations only - ALB reports no protocol. |
| `http.response.status_code` | int | The `statusCode` from the handler's return payload. API Gateway- and ALB-triggered invocations only. |
| `error.type` | string | The response status code, when it marks the span as an error. See [Span status](#span-status). |

See [API Gateway and Application Load Balancer](#api-gateway-and-application-load-balancer) above for how these are derived per trigger type, and which related attributes are opt-in.

### Span Links

For SQS, SNS, SNS→SQS, Kinesis, Amazon MSK and self-managed Kafka triggers, the handler span gets one link per message to the span context its producer propagated. The context comes from SQS and SNS message attributes, the JSON in a Kinesis record's data, or Kafka record headers. For SQS, when neither the message attributes nor an SNS message in the body carry a context, the `AWSTraceHeader` system attribute is used if an X-Ray propagator is configured.

- **Propagators:** the extension reads `traceparent` for `tracecontext` and `X-Amzn-Trace-Id` for `xray` or `xray-lambda` from `OTEL_PROPAGATORS`. When a message carries both, the propagator listed last wins, as in the runtime's composite propagator. When `OTEL_PROPAGATORS` is unset, the layer default applies: `tracecontext,baggage,xray-lambda`, or `tracecontext,baggage` with the Lambda Web Adapter.
- **Limit:** at most `OTEL_SPAN_LINK_COUNT_LIMIT` links (default `128`); the rest count in the span's `dropped_links_count`.
- **SQS links** carry `messaging.message.id`; **Kafka links** carry `messaging.destination.partition.id` and `kafka.offset`.
- No links are added when `DASH0_XRAY_TRACES_ENABLED` is set.

#### Resource Attributes (Spans)

These attributes are added to the resource of span data:

| Attribute | Type | Description |
|---|---|---|
| `cloud.platform` | string | Always set to `aws_lambda`. |
| `cloud.resource_id` | string | The full ARN of the Lambda function. Not overwritten if the resource already has one. |
| `cloud.account.id` | string | The AWS account ID. Not overwritten if the resource already has one. |
| `service.name` | string | The service name, from `OTEL_SERVICE_NAME` or defaults to `unknown_service`. |
| `process.environment_variable.<KEY>` | string | Lambda environment variables (with sensitive values masked). Added to the span resource. |

### Log Attributes

The following attributes are added to log records by the extension (if relevant):

| Attribute | Type | Description |
|---|---|---|
| `faas.invocation_id` | string | The AWS request ID, used to correlate logs with the invocation span. |
| `dash0.faas.payload_type` | string | The type of payload log record. Values: `lambda_event`, `lambda_return_value`, `http_request_body`, `http_response_body`. Only present on payload log records. |

#### Resource Attributes (Logs)

These attributes are added to the resource of log data:

| Attribute           | Type | Description |
|---------------------|---|---|
| `cloud.platform`    | string | Always set to `aws_lambda`. |
| `cloud.resource_id` | string | The full ARN of the Lambda function. |
| `cloud.account.id`  | string | The AWS account ID. |
| `service.name`      | string | The service name, from `OTEL_SERVICE_NAME` or defaults to `unknown_service`. |

### Metrics

The extension creates the following histogram metrics for each Lambda invocation:

| Metric | Unit | Description |
|---|---|---|
| `faas.invoke_duration` | ms | Duration of the invocation. |
| `faas.init_duration` | ms | Duration of the cold start initialization. Only present on cold start invocations. |
| `dash0.faas.billed_duration` | ms | Billed duration of the invocation. |
| `faas.mem_usage` | MB | Memory used by the invocation. |

#### Custom Metrics

Besides the metrics created by the extension, functions can record their own metrics through the OpenTelemetry API. How this works depends on the runtime; the following applies to all of them:

* Metrics are exported with the OpenTelemetry default, cumulative temporality. Set `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE` (`cumulative`, `delta` or `lowmemory`) to change it.
* `DASH0_DISABLE_TELEMETRY_METRICS` only disables the metrics created by the extension, not custom metrics.

##### Java

With auto-instrumentation, Java functions can record their own metrics through the OpenTelemetry API (for example `GlobalOpenTelemetry.getMeter("my-app").counterBuilder("orders.processed").build().add(1)`). The agent exports them to the extension with an OTLP exporter that is enabled by default, and flushes them when the handler returns. Add `io.opentelemetry:opentelemetry-api` to your function as a regular runtime dependency (`implementation` in Gradle, the default `compile` scope in Maven); the agent only bundles a private copy. Set `OTEL_METRICS_EXPORTER=none` to turn metric export off.

The agent's JVM runtime metrics (`jvm.*`) are disabled by default. To enable them, set `DASH0_JAVA_RUNTIME_METRICS_ENABLED=true`. The OpenTelemetry SDK's own self-metrics about its exporter and span processor (`otlp.exporter.seen`, `otlp.exporter.exported`, `queueSize`, `processedSpans`, `processedLogs`) are also not exported by default; set `DASH0_JAVA_SDK_SELF_METRICS_ENABLED=true` to export them.

##### Node.js

With auto-instrumentation, Node.js functions can record their own metrics through the OpenTelemetry API. The layer registers a global `MeterProvider` that exports to the extension, and flushes it when the handler returns, so there is no `MeterProvider` to set up and no `forceFlush()` to call:

```js
import { metrics } from '@opentelemetry/api';

const meter = metrics.getMeter('my-app');
const ordersProcessed = meter.createCounter('orders.processed');
const orderValue = meter.createHistogram('order.value', { unit: 'EUR' });

export async function handler(event) {
    ordersProcessed.add(1, { 'order.type': event.type });
    orderValue.record(event.total);
    return { statusCode: 200 };
}
```

Add `@opentelemetry/api` to your function as a regular dependency and bundle it with your code; the layer only bundles a private copy. The global `MeterProvider` is shared across copies of the API as long as the major version matches and the minor version of your copy is not higher than the layer's (currently `1.9`), so any `@opentelemetry/api` from `1.0.0` up to `1.9.x` works.

Only metrics your code records are exported: the layer's library instrumentations (HTTP, AWS SDK, databases, ...) and the OpenTelemetry SDK do not emit metrics of their own. Functions that record no metrics send nothing to the metrics endpoint. Custom metrics are part of auto-instrumentation, so setting `DASH0_DISABLE_AUTO_INSTRUMENTATION` or `DASH0_DISABLE_TELEMETRY_TRACES` turns them off as well.

#### Resource Attributes (Metrics)

These attributes are added to the resource of metric data:

| Attribute           | Type | Description |
|---------------------|---|---|
| `cloud.platform`    | string | Always set to `aws_lambda`. |
| `cloud.resource_id` | string | The full ARN of the Lambda function. |
| `cloud.account.id`  | string | The AWS account ID. |
| `service.name`      | string | The service name, from `OTEL_SERVICE_NAME` or defaults to `unknown_service`. |


## Serverless Framework Plugin

For Serverless Framework users, the `serverless-dash0` plugin can automatically add the Dash0 layer and configuration to your Lambda functions. See the [plugin README](sls-plugin/README.md) for setup instructions and configuration options.

## Dockerized Lambdas

For containerized Lambda functions, use the provided Docker images in a multi-stage build. The extension images are available for Node.js, Python, and Java runtimes in the ECR Public Gallery:

| Runtime | Image |
|---|---|
| Node.js | `public.ecr.aws/dash0-integrations/extension-node` |
| Python | `public.ecr.aws/dash0-integrations/extension-python` |
| Java | `public.ecr.aws/dash0-integrations/extension-java` |

The images support `linux/amd64` and `linux/arm64`, and you can pull them without AWS credentials.

Each release publishes two tags:

* `v<N>`, for example `v32`, where `<N>` is the Lambda layer version of the same release. Use it to pin a version. Releases up to `v31` have no version tag.
* `latest`, which moves to the newest release.

### Node.js

Published layers support Node.js 18.19 or newer. Repository tooling uses Node.js 24 or newer; the published Serverless plugin supports Node.js 22 or newer.

```dockerfile
FROM public.ecr.aws/lambda/nodejs:22

# Copy extension from Dash0 image
COPY --from=public.ecr.aws/dash0-integrations/extension-node:latest /opt /opt

# Enable tracing
ENV AWS_LAMBDA_EXEC_WRAPPER=/opt/wrapper
ENV DASH0_TOKEN=your-token-here

# Copy your function code
COPY index.js ${LAMBDA_TASK_ROOT}

CMD ["index.handler"]
```

### Python

```dockerfile
FROM public.ecr.aws/lambda/python:3.12

# Copy extension from Dash0 image
COPY --from=public.ecr.aws/dash0-integrations/extension-python:latest /opt /opt

# Enable tracing
ENV AWS_LAMBDA_EXEC_WRAPPER=/opt/wrapper
ENV DASH0_TOKEN=your-token-here

# Copy your function code
COPY app.py ${LAMBDA_TASK_ROOT}

CMD ["app.handler"]
```

### Java

```dockerfile
FROM public.ecr.aws/lambda/java:21

# Copy extension from Dash0 image
COPY --from=public.ecr.aws/dash0-integrations/extension-java:latest /opt /opt

# Enable tracing
ENV AWS_LAMBDA_EXEC_WRAPPER=/opt/wrapper
ENV DASH0_TOKEN=your-token-here

# Copy your function code
COPY target/my-function.jar ${LAMBDA_TASK_ROOT}

CMD ["com.example.Handler::handleRequest"]
```
