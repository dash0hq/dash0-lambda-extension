# Secret masking by example

This page shows what each masking option does to the payloads the Dash0 Lambda layer captures. Every example gives the environment variable, the payload as your function sent or received it, and the value that reaches Dash0.

The examples use a Node.js function. Support differs by runtime, so each section starts with a line like this:

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

- ✅ works as described
- ⚠️ works in part; the note below the line says what differs
- ❌ has no effect; the payload is sent as captured

Masking of the Lambda event, the return value, environment variables and opt-in top-level span attributes is done by the Dash0 extension, so it works the same in every runtime.

- [How masking works](#how-masking-works)
- [Where each payload ends up](#where-each-payload-ends-up)
- [The example payloads](#the-example-payloads)
- [Defaults: nothing configured](#defaults-nothing-configured)
- [`DASH0_MASK_RULES`](#dash0_mask_rules)
- [`DASH0_MASK_REQUEST_BODY`](#dash0_mask_request_body)
- [`DASH0_MASK_RESPONSE_BODY`](#dash0_mask_response_body)
- [`DASH0_MASK_REQUEST_HEADERS`](#dash0_mask_request_headers)
- [`DASH0_MASK_RESPONSE_HEADERS`](#dash0_mask_response_headers)
- [`DASH0_MASK_QUERY_PARAMS`](#dash0_mask_query_params)
- [Combining variables](#combining-variables)
- [`DASH0_MASK_ENV_VARS`](#dash0_mask_env_vars)
- [Lambda event and return value](#lambda-event-and-return-value)
- [`DASH0_MASK_SPAN_ATTRIBUTES`](#dash0_mask_span_attributes)
- [Invalid values](#invalid-values)
- [Payloads that are strings](#payloads-that-are-strings)
- [Payloads that are not masked](#payloads-that-are-not-masked)
- [Masking in the extension (experimental)](#masking-in-the-extension-experimental)

## How masking works

- **Masking goes by key name.** A pattern is a regular expression that is checked against every key in the payload, at any depth. The check ignores case and matches anywhere in the key, so `.*email.*` and `email` both match `x-email`. Use `^email$` to match only the exact key.
  - **Python:** patterns must match from the start of the key, so `email` does not match `x-email`. Write patterns as `.*email.*` to get the same result in every runtime.
- **A matching key masks its whole value.** The value becomes `"****"`, even when it is an object or an array.
- **Values are never checked.** A key named `note` that contains an email address is left alone.
- **Strings are not parsed.** When a payload is a string, such as an SQS `MessageBody`, a Kafka message or a Redis command, nothing inside it is checked, even when it holds JSON. See [Payloads that are strings](#payloads-that-are-strings).
  - **Node.js:** HTTP bodies sent as `application/json` are parsed and masked by key. The bounded `fetch` response capture also parses `application/graphql-response+json`. Other strings are not parsed.
  - **Python:** any string that starts with `{` is parsed and masked by key.
- **`all` replaces the whole payload** with `"****"`.
- **Your list replaces the defaults.** `DASH0_MASK_RULES` replaces the [default patterns](#defaults-nothing-configured). A per-payload variable replaces the rules for its own payload type. To add to the defaults, list them too.

## Where each payload ends up

| Payload | Span attribute | Controlled by | Node.js | Python | Java |
|---|---|---|---|---|---|
| Query string of requests your app receives | `http.request.query` | `DASH0_MASK_QUERY_PARAMS`, then `DASH0_MASK_RULES` | ✅ Express, Fastify | ❌ | ❌ |
| HTTP request headers | `http.request.headers` | `DASH0_MASK_REQUEST_HEADERS`, then `DASH0_MASK_RULES` | ✅ `http`/`https`, `fetch`, Express, Fastify | ⚠️ not `requests` or Django | ❌ |
| HTTP request body | `http.request.body` ¹ | `DASH0_MASK_REQUEST_BODY`, then `DASH0_MASK_RULES` | ✅ `http`/`https`, `fetch`, Express, Fastify | ⚠️ FastAPI and AWS SDK only; not `requests`, `httpx` or Django | ❌ |
| HTTP response headers | `http.response.headers` | `DASH0_MASK_RESPONSE_HEADERS`, then `DASH0_MASK_RULES` | ✅ `http`/`https`, `fetch`, Express; Fastify captures none | ⚠️ not Flask | ❌ |
| HTTP response body | `http.response.body` ¹ | `DASH0_MASK_RESPONSE_BODY`, then `DASH0_MASK_RULES` | ✅ `http`/`https` (see below), Express; bounded JSON capture for `fetch` (see below); Fastify captures none | ⚠️ depends on the library | ❌ |
| SQS `SendMessage` / `SendMessageBatch` input | `messaging.publish.body` | `DASH0_MASK_REQUEST_BODY`, then `DASH0_MASK_RULES` | ✅ | ⚠️ `SendMessage` captures only `MessageBody`, in `http.request.body` | ❌ |
| SQS `ReceiveMessage` output | `messaging.consume.body` | `DASH0_MASK_RESPONSE_BODY`, then `DASH0_MASK_RULES` | ✅ | not captured | ❌ |
| Kafka message sent | `messaging.produce.body` | `DASH0_MASK_QUERY_PARAMS`, then `DASH0_MASK_RULES` ² | ✅ `kafkajs` | ❌ | ❌ |
| RabbitMQ message published | `messaging.publish.body` | `DASH0_MASK_QUERY_PARAMS`, then `DASH0_MASK_RULES` ² | ✅ `amqplib` | ❌ | ❌ |
| Kafka or RabbitMQ message received | `messaging.consume.body` | `DASH0_MASK_RESPONSE_BODY`, then `DASH0_MASK_RULES` | ✅ | ❌ | ❌ |
| Redis command | `db.query.text` | `DASH0_MASK_REQUEST_BODY`, then `DASH0_MASK_RULES` | ✅ `redis`, `ioredis` | ❌ | ❌ |
| Redis reply | `db.response.body` | `DASH0_MASK_RESPONSE_BODY`, then `DASH0_MASK_RULES` | ✅ `redis`, `ioredis` | ❌ | ❌ |
| Lambda event and return value | `dash0_payload` log records | `DASH0_MASK_RULES` | ✅ | ✅ | ✅ |
| Environment variables | `process.environment_variable.*` resource attributes | `DASH0_MASK_ENV_VARS`, then `DASH0_MASK_RULES` | ✅ | ✅ | ✅ |
| Top-level span attributes, opt-in | Any span attribute name | `DASH0_MASK_SPAN_ATTRIBUTES` | ✅ | ✅ | ✅ |

¹ The extension moves HTTP bodies off the span into a `dash0_payload` log record of type `http_request_body` or `http_response_body`. It doesn't mask them again, so what you see below is what the log record contains. In Java, these records contain the bodies unmasked.

² Messages sent to Kafka and RabbitMQ are masked with the query-parameter rules, not the request-body rules.

Some payloads are captured but not masked at all. See [Payloads that are not masked](#payloads-that-are-not-masked).

"Then" means: the per-payload variable applies if it is set and valid; otherwise `DASH0_MASK_RULES` applies; otherwise the defaults.

Attribute values are stored as compact JSON strings. They are pretty-printed here for readability.

### Node.js `http`/`https` compressed responses

> **Node.js** ✅ · **Python** ❌ · **Java** ❌

This covers clients built on the `http` and `https` modules, such as axios, got and
node-fetch v2. Node never decompresses a response; these clients do it themselves. The
capture therefore decodes `gzip`, `x-gzip`, `deflate` and `br` response bodies first.
A compressed body is captured whole, up to 32 KiB on the wire and 64 KiB decoded. An
`application/json` body is then parsed, masked by key, and only then truncated to the
span attribute limit (4 KiB by default). Other content types are exported as text,
truncated to that limit.

Larger bodies, any other `content-encoding` value (such as `zstd`), corrupt streams, and
responses whose client calls `setEncoding()` are omitted, never exported as compressed
bytes.

The test `opt/node/test/http-payload.test.ts` sends real `http.request` traffic through
the instrumentation. A gzip GraphQL response with default masking rules:

```diff
-{"data":{"order":{"id":"order-42","status":"DELIVERED","items":[{"name":"Chicken Bucket","qty":1}]}},"extensions":{"accessToken":"response-canary"}}
+{"data":{"order":{"id":"order-42","status":"DELIVERED","items":[{"name":"Chicken Bucket","qty":1}]}},"extensions":{"accessToken":"****"}}
```

### Bounded Node.js `fetch` responses

> **Node.js** ✅ · **Python** ❌ · **Java** ❌

On Node.js 20 and 22 with bundled Undici 6, and Node.js 24 with bundled Undici 7,
the layer captures complete `application/json` and `application/graphql-response+json`
responses, including gzip, **by default**. No response-capture opt-in is required.
The small JSON/GraphQL canaries in the real-fetch regression suite remain captured
and masked under default settings for both identity and gzip encoding. Unsupported
callback implementations pass through without body capture. Brotli, deflate, binary,
multipart and indefinite streams are not captured.

Capture is limited to 32 KiB encoded, 64 KiB decoded, and 16 simultaneous responses.
Retained encoded buffers total at most 512 KiB. This is not a limit on the function's
overall memory. Identity responses cannot exceed 32 KiB; gzip responses can reach
64 KiB decoded only when the configured attribute limit permits it. Bodies that exceed
the span attribute limit (4 KiB by default) are omitted before masking, even if masking
could make them smaller. The decoded-byte limit is also capped by that attribute
limit. Bodies are never truncated. Invalid JSON, invalid UTF-8, corrupt gzip and
incomplete bodies cause omission. Key-based
traversal stops after 2,048 visited keys, a key longer than 128 UTF-16 code units,
or unmasked object nesting beyond 32 levels. Replaced values are not traversed.
The application still receives its original response. Gzip metadata is only an
early rejection hint: accepted streams must finish decoding within an enforced
output bound, including concatenated members.

Capture adds synchronous copying, optional gzip decoding, masking and serialization
to response completion on the invocation thread. It increases CPU work and exported
data, even when the application also decodes the response. The size and traversal
bounds do not promise a hard completion time or a ceiling on process RSS.

To avoid running arbitrary regexes on response-controlled keys, this capture accepts
at most 32 patterns of up to 128 UTF-16 code units each, with at most 4,096 code units
in the complete effective configuration string. Patterns can contain a literal name
(ASCII letters, numbers, spaces, `_` and `-`), optional `^` and `$` anchors, and optional
leading or trailing `.*`. For example, `.*email.*`, `^password$`, `token` and `^x-`
work. These patterns are compiled into a case-insensitive JavaScript literal matcher
with optional anchors, without customer-supplied quantifiers or other regex syntax.
An empty list disables masking, and `all` masks the whole body. If the effective
masking configuration contains a malformed or more complex pattern, or a legacy
Lumigo allow-list, the body is omitted rather than exported without reliable
masking. Any nonempty `LUMIGO_WHITELIST_KEYS_REGEXES` environment
value, including `[]`, causes omission. These restrictions apply only to the new
`fetch` response capture, not to other payloads.

#### Differences from existing Node.js HTTP masking

This is **not compatibility-equivalent** to the existing Express and other HTTP
body maskers. Existing request/header masking and other libraries are unchanged.
The following differences are exercised through the real wrapper mapping and hooks
in `opt/node/test/masking-env.test.ts`:

| Input or configuration | Existing Express response masking | New `fetch` response capture |
|---|---|---|
| Default small JSON body with `password` | Replaces its value with `"****"` | Same, for identity and gzip |
| `DASH0_MASK_RULES='["email\|password"]'` | Supports the general regex alternative | Omits the response body |
| Malformed effective legacy response rule, such as `[` | Falls back to defaults | Omits the response body |
| Legacy allow-list permits `password` | Leaves its value clear | Omits the response body |
| Default limit: more than 4 KiB before masking, but `all` would make it tiny | Can export `"****"` after masking | Omits the response body, for identity and gzip |
| 2,500 `é` characters fit the character limit but exceed the UTF-8 byte limit | Can export the complete body | Omits the response body |
| A matching `password` value is `null` | Leaves `null` unchanged | Replaces it with `"****"` |
| The complete payload is `null` and the rule is `all` | Leaves `null` unchanged | Exports `"****"` |

Invalid `DASH0_MASK_*` values that the wrapper rejects never become effective rules;
the wrapper's existing warning and fallback behavior is unchanged. `[]` explicitly
allows unmasked values, but does not remove the size, completeness or traversal
bounds. The new capture also applies the configured attribute limit to decoded
UTF-8 **bytes**, not only JSON character count, so multibyte text can be omitted even
when its character count fits. Unlike truncating HTTP maskers, it never exports an
incomplete prefix. These limits do not guarantee protection from process-wide OOM
or bound work in the application's own response handling.

This example was generated by sending a gzip GraphQL response through the packaged
Node.js distro to a local OTLP collector, with default masking rules:

```diff
-{"data":{"product":{"id":42,"name":"Coffee","password":"http-canary"}}}
+{"data":{"product":{"id":42,"name":"Coffee","password":"****"}}}
```

## The example payloads

All examples use the same payloads. Each one has three kinds of keys:

- `email`: personal data that isn't masked by default
- `password`, `apiToken`, `authorization`, `cookie`: secrets that are masked by default
- `orderId`: data that is never masked

<details>
<summary>Show the unmasked payloads</summary>

`http.request.query`

```json
{ "email": "jane@example.com", "password": "q-pw", "orderId": "42" }
```

`http.request.headers`

```json
{
  "content-type": "application/json",
  "x-email": "jane@example.com",
  "x-password": "h-pw",
  "authorization": "Bearer abc",
  "cookie": "session=abc",
  "x-signature": "sig",
  "x-orderid": "42"
}
```

`http.request.body`

```json
{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
```

`http.response.headers`

```json
{ "content-type": "application/json", "x-email": "jane@example.com", "x-password": "h-pw", "set-cookie": "session=abc", "x-orderid": "42" }
```

`http.response.body`

```json
{ "email": "jane@example.com", "password": "r-pw", "sessionToken": "s", "orderId": "42" }
```

`messaging.publish.body`

```json
{
  "QueueUrl": "https://sqs.eu-central-1.amazonaws.com/123456789012/orders",
  "MessageBody": "order 42 for jane@example.com",
  "MessageAttributes": {
    "email": { "DataType": "String", "StringValue": "jane@example.com" },
    "password": { "DataType": "String", "StringValue": "m-pw" },
    "orderId": { "DataType": "String", "StringValue": "42" }
  }
}
```

`messaging.consume.body`

```json
{
  "Messages": [{
    "MessageId": "m1",
    "Body": "order 42 for jane@example.com",
    "MessageAttributes": {
      "email": { "DataType": "String", "StringValue": "jane@example.com" },
      "password": { "DataType": "String", "StringValue": "m-pw" },
      "orderId": { "DataType": "String", "StringValue": "42" }
    }
  }]
}
```

</details>

## Defaults: nothing configured

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Python applies the defaults only to the payloads it masks (see the [table](#where-each-payload-ends-up)). Java applies them to the Lambda event, the return value and environment variables only.

```bash
# no DASH0_MASK_* variables
```

These patterns apply everywhere:

```json
[".*pass.*", ".*key.*", ".*secret.*", ".*credential.*", ".*passphrase.*", ".*token.*", ".*signature.*", ".*authorization.*", ".*cookie.*"]
```

`http.request.headers`

```diff
 {
   "content-type": "application/json",
   "x-email": "jane@example.com",
-  "x-password": "h-pw",
-  "authorization": "Bearer abc",
-  "cookie": "session=abc",
-  "x-signature": "sig",
+  "x-password": "****",
+  "authorization": "****",
+  "cookie": "****",
+  "x-signature": "****",
   "x-orderid": "42"
 }
```

`http.response.headers`

```diff
-{ "content-type": "application/json", "x-email": "jane@example.com", "x-password": "h-pw", "set-cookie": "session=abc", "x-orderid": "42" }
+{ "content-type": "application/json", "x-email": "jane@example.com", "x-password": "****", "set-cookie": "****", "x-orderid": "42" }
```

`http.request.body`

```diff
-{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
+{ "email": "jane@example.com", "password": "****", "apiToken": "****", "orderId": "42" }
```

`messaging.publish.body`

```diff
 {
   "QueueUrl": "https://sqs.eu-central-1.amazonaws.com/123456789012/orders",
   "MessageBody": "order 42 for jane@example.com",
   "MessageAttributes": {
     "email": { "DataType": "String", "StringValue": "jane@example.com" },
-    "password": { "DataType": "String", "StringValue": "m-pw" },
+    "password": "****",
     "orderId": { "DataType": "String", "StringValue": "42" }
   }
 }
```

The secrets are masked. The email address and the message body are not, because no default pattern matches them. The query, the response body and the consume body follow the same pattern.

## `DASH0_MASK_RULES`

Sets the patterns for every payload. It replaces the defaults.

### Only your own patterns

> **Node.js** ✅ · **Python** ⚠️ · **Java** ⚠️

Python applies the rules only to the payloads it masks. Java applies them to the Lambda event, the return value and environment variables only.

```bash
DASH0_MASK_RULES='[".*email.*"]'
```

`http.request.body`

```diff
-{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
+{ "email": "****", "password": "b-pw", "apiToken": "t", "orderId": "42" }
```

`http.request.headers`

```diff
 {
   "content-type": "application/json",
-  "x-email": "jane@example.com",
+  "x-email": "****",
   "x-password": "h-pw",
   "authorization": "Bearer abc",
   "cookie": "session=abc",
   "x-signature": "sig",
   "x-orderid": "42"
 }
```

The email address is masked everywhere. The password, token, `authorization` and `cookie` headers are now **not** masked, because the defaults were replaced.

> [!WARNING]
> The same list also applies to environment variables, unless you set [`DASH0_MASK_ENV_VARS`](#dash0_mask_env_vars). Without `.*key.*`, `.*secret.*` and `.*token.*`, the function's `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` are sent unmasked. Include the defaults, as in the next example.

### Your patterns plus the defaults

> **Node.js** ✅ · **Python** ⚠️ · **Java** ⚠️

Python applies the rules only to the payloads it masks, and doesn't capture the SQS receive below. Java applies them to the Lambda event, the return value and environment variables only.

```bash
DASH0_MASK_RULES='[".*pass.*",".*key.*",".*secret.*",".*credential.*",".*passphrase.*",".*token.*",".*signature.*",".*authorization.*",".*cookie.*",".*email.*"]'
```

`http.request.body`

```diff
-{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
+{ "email": "****", "password": "****", "apiToken": "****", "orderId": "42" }
```

`messaging.consume.body`

```diff
 {
   "Messages": [{
     "MessageId": "m1",
     "Body": "order 42 for jane@example.com",
     "MessageAttributes": {
-      "email": { "DataType": "String", "StringValue": "jane@example.com" },
-      "password": { "DataType": "String", "StringValue": "m-pw" },
+      "email": "****",
+      "password": "****",
       "orderId": { "DataType": "String", "StringValue": "42" }
     }
   }]
 }
```

This is the setting to use when you want to mask more than the defaults.

### `all`

> **Node.js** ✅ · **Python** ❌ · **Java** ❌

In Python, `DASH0_MASK_RULES=all` breaks masking and the payloads are sent unmasked. Use `all` in the per-payload variables instead.

```bash
DASH0_MASK_RULES=all
```

Every payload the Node.js distro masks becomes `"****"`:

```diff
-{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
+"****"
```

This doesn't cover the [payloads that are not masked](#payloads-that-are-not-masked).

> [!NOTE]
> The extension doesn't accept `all` in `DASH0_MASK_RULES`. It uses the defaults for the Lambda event, the return value and environment variables, and logs `Failed to parse DASH0_MASK_RULES as JSON array of strings: … Using default masking rules.`

## `DASH0_MASK_REQUEST_BODY`

Sets the patterns for request bodies: `http.request.body`, the SQS `messaging.publish.body` and Redis commands. Inside those payloads it replaces `DASH0_MASK_RULES` and the defaults. Every other payload keeps its rules.

### Patterns

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Python applies it to FastAPI and AWS SDK request bodies only. Its SQS `SendMessage` capture contains only `MessageBody`, so the `MessageAttributes` example below doesn't apply.

```bash
DASH0_MASK_REQUEST_BODY='[".*email.*"]'
```

`http.request.body`

```diff
-{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
+{ "email": "****", "password": "b-pw", "apiToken": "t", "orderId": "42" }
```

`messaging.publish.body`

```diff
 {
   "QueueUrl": "https://sqs.eu-central-1.amazonaws.com/123456789012/orders",
   "MessageBody": "order 42 for jane@example.com",
   "MessageAttributes": {
-    "email": { "DataType": "String", "StringValue": "jane@example.com" },
+    "email": "****",
     "password": { "DataType": "String", "StringValue": "m-pw" },
     "orderId": { "DataType": "String", "StringValue": "42" }
   }
 }
```

`http.response.body`: unchanged from the defaults

```diff
-{ "email": "jane@example.com", "password": "r-pw", "sessionToken": "s", "orderId": "42" }
+{ "email": "jane@example.com", "password": "****", "sessionToken": "****", "orderId": "42" }
```

The password in the request body is no longer masked, because the per-payload list replaced the defaults there. Add the defaults to the list to keep them.

### `all`

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Python applies it to FastAPI and AWS SDK request bodies only.

```bash
DASH0_MASK_REQUEST_BODY=all
```

`http.request.body`

```diff
-{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
+"****"
```

`messaging.publish.body`

```diff
-{ "QueueUrl": "https://sqs.eu-central-1.amazonaws.com/123456789012/orders", "MessageBody": "order 42 for jane@example.com", "MessageAttributes": { … } }
+"****"
```

The queue URL is masked as well. Received messages are covered by [`DASH0_MASK_RESPONSE_BODY`](#dash0_mask_response_body). The bodies of SQS messages that trigger your function are part of the Lambda event, which only [`DASH0_MASK_RULES`](#lambda-event-and-return-value) covers.

## `DASH0_MASK_RESPONSE_BODY`

Sets the patterns for response bodies: `http.response.body`, the SQS, Kafka and RabbitMQ `messaging.consume.body`, and Redis replies.

### Patterns

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Python applies it only to the response bodies it masks, and doesn't capture SQS receives.

```bash
DASH0_MASK_RESPONSE_BODY='[".*email.*"]'
```

`http.response.body`

```diff
-{ "email": "jane@example.com", "password": "r-pw", "sessionToken": "s", "orderId": "42" }
+{ "email": "****", "password": "r-pw", "sessionToken": "s", "orderId": "42" }
```

`messaging.consume.body`

```diff
 {
   "Messages": [{
     "MessageId": "m1",
     "Body": "order 42 for jane@example.com",
     "MessageAttributes": {
-      "email": { "DataType": "String", "StringValue": "jane@example.com" },
+      "email": "****",
       "password": { "DataType": "String", "StringValue": "m-pw" },
       "orderId": { "DataType": "String", "StringValue": "42" }
     }
   }]
 }
```

### `all`

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Same coverage as the patterns above.

```bash
DASH0_MASK_RESPONSE_BODY=all
```

`http.response.body` and `messaging.consume.body`

```diff
-{ "email": "jane@example.com", "password": "r-pw", "sessionToken": "s", "orderId": "42" }
+"****"
```

## `DASH0_MASK_REQUEST_HEADERS`

Sets the patterns for `http.request.headers`.

### Patterns

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Python doesn't mask headers sent with `requests` or received by Django.

```bash
DASH0_MASK_REQUEST_HEADERS='[".*email.*"]'
```

`http.request.headers`

```diff
 {
   "content-type": "application/json",
-  "x-email": "jane@example.com",
+  "x-email": "****",
   "x-password": "h-pw",
   "authorization": "Bearer abc",
   "cookie": "session=abc",
   "x-signature": "sig",
   "x-orderid": "42"
 }
```

Be careful with this one: the `authorization` and `cookie` headers are no longer masked. Include `".*authorization.*"` and `".*cookie.*"` in the list to keep them masked.

### `all`

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Same coverage as the patterns above.

```bash
DASH0_MASK_REQUEST_HEADERS=all
```

`http.request.headers`

```diff
-{ "content-type": "application/json", "x-email": "jane@example.com", "x-password": "h-pw", "authorization": "Bearer abc", "cookie": "session=abc", "x-signature": "sig", "x-orderid": "42" }
+"****"
```

## `DASH0_MASK_RESPONSE_HEADERS`

Sets the patterns for `http.response.headers`.

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Fastify captures no response headers. Python doesn't mask Flask response headers.

```bash
DASH0_MASK_RESPONSE_HEADERS='[".*email.*"]'
```

`http.response.headers`

```diff
-{ "content-type": "application/json", "x-email": "jane@example.com", "x-password": "h-pw", "set-cookie": "session=abc", "x-orderid": "42" }
+{ "content-type": "application/json", "x-email": "****", "x-password": "h-pw", "set-cookie": "session=abc", "x-orderid": "42" }
```

As with request headers, the defaults no longer apply, so `set-cookie` is not masked. `all` works the same way as for request headers.

## `DASH0_MASK_QUERY_PARAMS`

Sets the patterns for `http.request.query`, and for messages sent to Kafka and RabbitMQ.

> **Node.js** ✅ · **Python** ❌ · **Java** ❌

Python doesn't mask query strings at all.

```bash
DASH0_MASK_QUERY_PARAMS='[".*email.*"]'
```

`http.request.query`

```diff
-{ "email": "jane@example.com", "password": "q-pw", "orderId": "42" }
+{ "email": "****", "password": "q-pw", "orderId": "42" }
```

## Combining variables

A per-payload variable wins over `DASH0_MASK_RULES` for its own payloads. `DASH0_MASK_RULES` applies to the rest.

> **Node.js** ✅ · **Python** ⚠️ · **Java** ❌

Python follows the same order for the payloads it masks.

```bash
DASH0_MASK_RULES='[".*orderId.*"]'
DASH0_MASK_REQUEST_BODY='[".*email.*"]'
```

`http.request.body`: uses `DASH0_MASK_REQUEST_BODY`

```diff
-{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
+{ "email": "****", "password": "b-pw", "apiToken": "t", "orderId": "42" }
```

`http.response.body`: uses `DASH0_MASK_RULES`

```diff
-{ "email": "jane@example.com", "password": "r-pw", "sessionToken": "s", "orderId": "42" }
+{ "email": "jane@example.com", "password": "r-pw", "sessionToken": "s", "orderId": "****" }
```

`http.request.headers`: uses `DASH0_MASK_RULES`

```diff
-{ "content-type": "application/json", "x-email": "jane@example.com", "x-password": "h-pw", "authorization": "Bearer abc", "cookie": "session=abc", "x-signature": "sig", "x-orderid": "42" }
+{ "content-type": "application/json", "x-email": "jane@example.com", "x-password": "h-pw", "authorization": "Bearer abc", "cookie": "session=abc", "x-signature": "sig", "x-orderid": "****" }
```

## `DASH0_MASK_ENV_VARS`

Sets the patterns for the environment variables the extension records as `process.environment_variable.<NAME>` resource attributes. It replaces `DASH0_MASK_RULES` for environment variables only. If it is unset or invalid, `DASH0_MASK_RULES` (or the defaults) applies.

> **Node.js** ✅ · **Python** ✅ · **Java** ✅

The extension records every environment variable of the function, including the AWS credentials Lambda provides. Keep `.*key.*`, `.*secret.*` and `.*token.*` in your list, or `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` are sent unmasked.

```bash
DASH0_MASK_ENV_VARS='[".*pass.*",".*key.*",".*secret.*",".*credential.*",".*passphrase.*",".*token.*",".*signature.*",".*authorization.*",".*cookie.*",".*DATABASE_URL.*"]'
```

Resource attributes, with function environment `DATABASE_URL=postgres://app:pw@db/orders`, `DB_PASSWORD=hunter2`, `GITHUB_TOKEN=ghp_123`, `LOG_LEVEL=info`:

```diff
-process.environment_variable.DATABASE_URL = "postgres://app:pw@db/orders"
-process.environment_variable.DB_PASSWORD  = "hunter2"
-process.environment_variable.GITHUB_TOKEN = "ghp_123"
+process.environment_variable.DATABASE_URL = "****"
+process.environment_variable.DB_PASSWORD  = "****"
+process.environment_variable.GITHUB_TOKEN = "****"
 process.environment_variable.LOG_LEVEL    = "info"
```

Without `DASH0_MASK_ENV_VARS`, the defaults would mask `DB_PASSWORD` and `GITHUB_TOKEN`, but `DATABASE_URL` would stay visible.

## Lambda event and return value

The extension masks the event your handler receives and the value it returns before writing them as `dash0_payload` log records. It uses `DASH0_MASK_RULES` or the defaults. The per-payload variables don't apply here.

> **Node.js** ✅ · **Python** ✅ · **Java** ✅

```bash
# no DASH0_MASK_* variables
```

`dash0_payload` log record, type `lambda_event`

```diff
 {
   "headers": {
-    "Authorization": "Bearer eyJhbGciOi…",
-    "Cookie": "session=abc",
+    "Authorization": "****",
+    "Cookie": "****",
     "x-request-id": "7f3c"
   },
   "body": "{\"email\":\"jane@example.com\",\"password\":\"hunter2\"}"
 }
```

The same patterns mask `multiValueHeaders`, the `cookies` array of HTTP API (v2) events, and the `Set-Cookie` header and `cookies` array of the return value.

The API Gateway `body` is a string, so the extension doesn't look inside it, and the password in it is not masked. Add `"^body$"` to `DASH0_MASK_RULES` if the event body can contain secrets. The same applies to `rawQueryString`.

Keys in the masked event are written in alphabetical order.

> [!WARNING]
> Headers and the query string captured with `DASH0_API_GATEWAY_REQUEST_HEADERS_TO_CAPTURE` and `DASH0_CAPTURE_API_GATEWAY_QUERY_STRING` are read from the event before masking. Payload rules do not mask them. The opt-in span-attribute pass below can mask their entire values by attribute name.

## `DASH0_MASK_SPAN_ATTRIBUTES`

> **Node.js** ✅ · **Python** ✅ · **Java** ✅ · **Manual instrumentation** ✅

This additional masking pass is disabled by default. The extension applies it at trace export, after correlation and enrichment, to all top-level span attributes that remain on the span.

| Setting | Behavior |
|---|---|
| Unset or `false` | No additional span-attribute masking |
| `true` | Match names using `DASH0_MASK_RULES`, or the default patterns if it is unset |
| JSON array of regex patterns | Match names using this independent list, without adding the general rules |
| `[]` | No additional span-attribute masking |

Matching ignores case and searches anywhere in the attribute name. Use anchors for an exact match. Dots in attribute names do not imply nesting. A match replaces the entire value with the string `"****"`, including numeric, boolean, array or object values. Names stay unchanged. Nonmatching values are not inspected, including strings containing JSON.

These examples come from `cargo test span_attribute_masking_at_export -- --nocapture`, which runs the actual trace export builder. With `DASH0_MASK_RULES` unset:

| Span attribute | Original value | Unset / `false` | `true` | `["^user[.]email$"]` |
|---|---|---|---|---|
| `User.Password` | `"secret"` | `"secret"` | `"****"` | `"secret"` |
| `api_token` | `123` | `123` | `"****"` | `123` |
| `secret.flags` | `[true]` | `[true]` | `"****"` | `[true]` |
| `user.email` | `"alice@example.com"` | `"alice@example.com"` | `"alice@example.com"` | `"****"` |
| `custom.data` | `"{\"password\":\"visible\"}"` | Unchanged | Unchanged | Unchanged |

To hide database query parameters, which Python records as `db.query.parameter.<index or name>`, use `DASH0_MASK_SPAN_ATTRIBUTES='["^db[.]query[.]parameter[.]"]'`.

With `DASH0_MASK_RULES='["^user[.]email$"]'` and `DASH0_MASK_SPAN_ATTRIBUTES=true`, only `user.email` is masked in this example. An explicit span-attribute list replaces rather than extends those general rules.

This setting does not affect resource attributes, span events, span links, span names, status messages, or log records. HTTP bodies already moved into `dash0_payload` logs are not covered. Keep the existing per-payload rules for masking fields inside headers and bodies.

Invalid settings, including `inherit`, `all`, malformed JSON or any invalid regex, produce a warning and disable this additional pass. Existing payload masking is unaffected. Use `[".*"]` if you intend to replace every top-level span attribute value. Configuration is read once when the extension starts.

## Invalid values

For the payload and environment-variable settings, a value that is not a JSON array of strings or `all` is ignored. The function logs show a warning, and the next rule in line applies. `DASH0_MASK_SPAN_ATTRIBUTES` has its own validation described above.

> **Node.js** ✅ · **Python** ✅ · **Java** ✅

The check runs in the wrapper, before the runtime starts, so the warning and the fallback are the same in every runtime.

```bash
DASH0_MASK_RULES='.*email.*'   # missing the [ ] and quotes
```

Function log:

```text
[dash0] Ignoring DASH0_MASK_RULES: expected a JSON array of regular expressions or "all"
```

`http.request.body`: the defaults apply

```diff
-{ "email": "jane@example.com", "password": "b-pw", "apiToken": "t", "orderId": "42" }
+{ "email": "jane@example.com", "password": "****", "apiToken": "****", "orderId": "42" }
```

Values that look like an array but aren't a valid JSON array of strings, such as `[".*email.*",]`, `[.*email.*]` or `[null]`, are ignored in the same way.

The wrapper doesn't check that each string is a valid regular expression. The extension drops such a pattern without a warning. `[]` is a valid value, and in the extension it turns masking off.

## Payloads that are strings

Patterns are checked against keys, so they never see inside a string. Several payloads are strings, or contain one:

| Payload | Attribute | What works | Node.js | Python | Java |
|---|---|---|---|---|---|
| SQS message body | `MessageBody` and `Body` keys inside `messaging.publish.body` and `messaging.consume.body` | A pattern for the key, or `all` | ✅ | ❌ | ❌ |
| API Gateway request body | `body` key inside the Lambda event | A pattern for the key | ✅ | ✅ | ✅ |
| Kafka and RabbitMQ messages | the whole `messaging.produce.body`, `messaging.publish.body` or `messaging.consume.body` | `all` only | ✅ | ❌ | ❌ |
| Redis commands and replies | the whole `db.query.text` or `db.response.body` | `all` only ³ | ✅ | ❌ | ❌ |

³ Replies from `redis` that are objects, such as `HGETALL`, are masked by key. `ioredis` writes object replies as `"[object Object]"`.

### SQS messages

> **Node.js** ✅ · **Python** ❌ · **Java** ❌

Python captures `SendMessage` as the bare `MessageBody` string and doesn't capture receives.

The SQS attributes are JSON objects, so you can mask the key that holds the message:

```bash
DASH0_MASK_RULES='[".*pass.*",".*key.*",".*secret.*",".*credential.*",".*passphrase.*",".*token.*",".*signature.*",".*authorization.*",".*cookie.*",".*MessageBody.*","^Body$"]'
```

`messaging.publish.body`

```diff
 {
   "QueueUrl": "https://sqs.eu-central-1.amazonaws.com/123456789012/orders",
-  "MessageBody": "order 42 for jane@example.com",
+  "MessageBody": "****",
   "MessageAttributes": {
     "email": { "DataType": "String", "StringValue": "jane@example.com" },
-    "password": { "DataType": "String", "StringValue": "m-pw" },
+    "password": "****",
     "orderId": { "DataType": "String", "StringValue": "42" }
   }
 }
```

`messaging.consume.body`

```diff
 {
   "Messages": [{
     "MessageId": "m1",
-    "Body": "order 42 for jane@example.com",
+    "Body": "****",
     "MessageAttributes": {
       "email": { "DataType": "String", "StringValue": "jane@example.com" },
-      "password": { "DataType": "String", "StringValue": "m-pw" },
+      "password": "****",
       "orderId": { "DataType": "String", "StringValue": "42" }
     }
   }]
 }
```

`^Body$` matches only a key named exactly `Body`. Patterns ignore case, so it also masks any `body` key in your HTTP payloads and in the Lambda event, such as the API Gateway request body.

To hide the whole SQS payload, including the queue URL and attributes, use `DASH0_MASK_REQUEST_BODY=all` and `DASH0_MASK_RESPONSE_BODY=all` instead.

### Kafka and RabbitMQ messages

> **Node.js** ✅ · **Python** ❌ · **Java** ❌

Python and Java send Kafka and RabbitMQ messages unmasked.

The message is captured as a string. Even when it contains JSON, its keys are not checked:

```bash
DASH0_MASK_RULES='[".*email.*"]'
```

`messaging.produce.body`: not masked

```diff
 "{\"email\":\"jane@example.com\",\"orderId\":42}"
```

Use `all` for the matching payload type. Sent messages follow the query-parameter rules:

```bash
DASH0_MASK_QUERY_PARAMS=all     # messages sent to Kafka or RabbitMQ
DASH0_MASK_RESPONSE_BODY=all    # messages received from Kafka, RabbitMQ or SQS
```

`messaging.produce.body`

```diff
-"{\"email\":\"jane@example.com\",\"orderId\":42}"
+"****"
```

`DASH0_MASK_QUERY_PARAMS=all` also masks the query string of requests to Express and Fastify. `DASH0_MASK_RESPONSE_BODY=all` also masks HTTP response bodies, SQS receives and Redis replies.

### Redis commands

> **Node.js** ✅ · **Python** ❌ · **Java** ❌

Python and Java send Redis commands and replies unmasked.

The command and its arguments are captured as one string in `db.query.text`, for both `redis` and `ioredis`:

```bash
DASH0_MASK_RULES='[".*email.*"]'
```

`db.query.text`: not masked

```diff
 "SET user:1 jane@example.com"
```

Use `all` to hide the commands:

```bash
DASH0_MASK_REQUEST_BODY=all
```

`db.query.text`

```diff
-"SET user:1 jane@example.com"
+"****"
```

`DASH0_MASK_REQUEST_BODY=all` also masks HTTP request bodies and SQS sends.

## Payloads that are not masked

These attributes are captured without payload masking. None of the per-payload masking variables apply to them, not even `all`. You can opt in to `DASH0_MASK_SPAN_ATTRIBUTES` to replace an entire attribute value by matching its name, but it does not mask individual fields inside the value.

With `DASH0_MASK_IN_EXTENSION=true`, the extension masks some of them, such as gRPC messages, MongoDB commands and the Python HTTP payloads. See [Masking in the extension](#masking-in-the-extension-experimental).

**Node.js**

| Payload | Attribute |
|---|---|
| gRPC request and response messages (`@grpc/grpc-js`) | `rpc.request.payload`, `rpc.response.payload` |
| PostgreSQL query parameters (`pg`) | `db.postgresql.values` |
| MySQL queries, with the parameter values filled in (`mysql2`) | `db.query.text` |
| MongoDB commands, including the values in them (`mongodb`) | `db.query.text` |

**Python**

| Payload | Attribute |
|---|---|
| Request bodies sent with `requests` or `httpx`, and received by Django | `http.request.body` |
| Headers sent with `requests` or received by Django, and Flask response headers | `http.request.headers`, `http.response.headers` |
| Query strings (Flask, FastAPI) | `http.request.query` |
| Redis replies, Kafka and RabbitMQ (`pika`) payloads | the library's payload attributes |
| SQL query parameters (`psycopg`, `psycopg2`, `pymysql`) | `db.query.parameter.<index or name>`, such as `db.query.parameter.0` |
| Redis command arguments | `db.query.parameter.<index>`; `db.query.text` holds the command with `?` placeholders |
| gRPC request and response messages | `rpc.grpc.*.payload` |

**Java**

Without the opt-in `DASH0_MASK_SPAN_ATTRIBUTES` pass, nothing the auto-instrumentation captures is masked. That includes:
- HTTP headers and bodies
- AWS SDK payloads
- Kafka and RabbitMQ messages
- gRPC messages
- Redis (Lettuce) commands
- JDBC results

If these can contain sensitive data, turn off auto-instrumentation for the function with `DASH0_DISABLE_AUTO_INSTRUMENTATION=true`. The extension still masks the Lambda event, the return value and environment variables. In Python, you can also turn off single instrumentations with `DASH0_DISABLE_INSTRUMENTATION=<names>`, or only gRPC payloads with `DASH0_INSTRUMENT_GRPC_PAYLOADS=false`.

## Masking in the extension (experimental)

> **Node.js** ✅ · **Python** ✅ · **Java** ✅ — only with `DASH0_MASK_IN_EXTENSION=true`

```bash
DASH0_MASK_IN_EXTENSION=true
```

The extension applies the same variables to the span attributes and log records it exports, in every runtime. It masks after your function has responded, so it adds no latency to the response.

With this setting the Node.js and Python distros stop masking, so all masking happens in the extension. The legacy `LUMIGO_SECRET_MASKING_REGEX*` variables are ignored. The distros still cut payloads to the attribute length limit. The Java distro never masked payloads, so nothing changes there.

Differences from the per-runtime behaviour above:

- **Bodies cut off by the attribute length limit are masked.** A key whose value was cut is masked up to the cut.
- **Form-encoded bodies are masked by field name**, not only by `all`. That includes the quoted form bodies the Node.js distro writes, such as `"email=jane&password=****"`, field names with brackets such as `user[password]=…`, and bodies with a final newline or with spaces in values between `&`-separated fields. Text whose first name holds a space, such as `INFO password=x`, and a single field followed by more text, such as `token=abc user=bob`, are plain text.
- **Query strings in URLs are masked by parameter name** in `url.full`, `http.url`, `http.target` and `url.query`, and in the URL of a `Location` response header. The password in `https://user:password@host` counts as the key `password`. With `DASH0_MASK_QUERY_PARAMS=all`, the password and the query string are replaced and the rest of the URL kept.
- **Credentials in connection strings are masked** in `db.connection_string` and `messaging.url`, with `DASH0_MASK_QUERY_PARAMS`. The password in `postgres://user:password@host` counts as the key `password`, so the defaults mask it. Pairs such as `Password=…;`, `password = '…'` or `?sslkey=…` are masked by name, also when the value is quoted. Host, port, database and user name are kept, also with `all`, in URL, JDBC, ADO.NET and libpq strings.
- **Per-header attributes** such as `http.request.header.authorization` are masked by the header name.
- **Key order and numbers are kept**; only the masked values change.
- **A string that holds JSON is masked by key.** A Kafka or RabbitMQ message such as `"{\"email\":\"jane@example.com\"}"` becomes `"{\"email\":\"****\"}"` with `[".*email.*"]`. Plain text, such as an SQS `MessageBody` or a Redis command, is still only masked by a pattern for its key or by `all`.
- **The attribute decides, not the runtime.** Payloads listed as [not masked](#payloads-that-are-not-masked) for one runtime are masked when they use the attributes in the [table](#where-each-payload-ends-up): for example Python `requests`, `httpx` and Django bodies and headers. The `requests` headers, which the Python distro writes as a Python dict (`{'x-api-key': '…'}`), are masked by key too. FastAPI writes its query string to `http.request.query_string`, which is masked by parameter name with `DASH0_MASK_QUERY_PARAMS`. gRPC messages (`rpc.request.payload`, `rpc.response.payload`, `rpc.grpc.*.payload`) follow `DASH0_MASK_REQUEST_BODY` and `DASH0_MASK_RESPONSE_BODY`. RabbitMQ messages sent from any runtime follow `DASH0_MASK_QUERY_PARAMS`.
- **MongoDB commands** in `db.statement` or `db.query.text` (`mongodb` in Node.js, the Java MongoDB driver) are masked by key with `DASH0_MASK_REQUEST_BODY`, like a request body. With `all`, the whole command is replaced.
- **`[]`** turns masking off for that payload type. **`all`** in `DASH0_MASK_RULES` applies to every payload type that has no variable of its own set.
- **OTLP log records** sent to the extension are masked too: payload attributes as on spans, and map or JSON bodies by key with `DASH0_MASK_RULES`. `DASH0_MASK_RULES=all` is not applied to log bodies, because it would replace every log message; with `all`, log bodies are sent unmasked. To mask secrets in log bodies, set `DASH0_MASK_RULES` to a list of patterns.

The Lambda event, the return value and environment variables are masked as before, whether this is set or not.

These examples are generated by the `docs_extension_section_examples` test.

`url.full`, default patterns:

```diff
-https://h/p?token=XQZSECRET&email=jane&page=1
+https://h/p?token=****&email=jane&page=1
```

`url.full`, `DASH0_MASK_QUERY_PARAMS=all`:

```diff
-https://h/p?token=XQZSECRET&email=jane&page=1
+https://h/p?****
```

`http.response.body` cut off by the attribute limit, default patterns:

```diff
-{"email":"jane","sessionToken":"XQZSECRET
+{"email":"jane","sessionToken":"****"
```

`http.request.body`, form-encoded, default patterns:

```diff
-email=jane&password=XQZSECRET&orderId=42
+email=jane&password=****&orderId=42
```

`http.request.header.authorization`, default patterns:

```diff
-Bearer XQZSECRET
+****
```

`http.request.body`, default patterns, key order and numbers kept:

```diff
-{"orderId":42,"total":1.50,"apiToken":"XQZSECRET","email":"jane"}
+{"orderId":42,"total":1.50,"apiToken":"****","email":"jane"}
```

`db.connection_string`, default patterns:

```diff
-postgres://app:XQZSECRET@db.internal:5432/orders?sslmode=require
+postgres://app:****@db.internal:5432/orders?sslmode=require
```

`http.response.headers` with a `Location` header, default patterns:

```diff
-{"content-type":"text/html","location":"https://app/cb?code=42&access_token=XQZSECRET"}
+{"content-type":"text/html","location":"https://app/cb?code=42&access_token=****"}
```

`http.request.query_string` (Python FastAPI), default patterns:

```diff
-"email=jane&api_token=XQZSECRET"
+"email=jane&api_token=****"
```

Still not masked with this setting: exception messages and stack traces, LLM prompts and completions, SQL statements and query parameters, `messaging.header.*`, URLs inside other values than the ones above, and function output to stdout.

> [!WARNING]
> **CloudWatch Logs are never masked**, with or without this setting. What your function writes to stdout or stderr goes to CloudWatch as written, and the extension forwards the same lines to Dash0 as log records, unmasked. Don't log secrets. The extension's own log lines contain no payload content at any `DASH0_EXTENSION_LOG_LEVEL`.
>
> `DASH0_DEBUG_SPANDUMP` makes the Node.js, Python and Java distros write every span to the file it names. The spans are written before they reach the extension, so they contain only what the distro masked. With `DASH0_MASK_IN_EXTENSION=true` the distros mask nothing, so the dump contains the raw values. Use it only for debugging, and never point it at `/dev/stdout`.
