//! A fake of the Lambda service as one sandbox sees it: the Extensions API,
//! the Telemetry API, and the runtime API that the extension proxies.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::Response;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use super::events::{shutdown_event, Invocation, FUNCTION_ARN};
use super::http::{response, serve, Body, ReceivedRequest};

/// How long a test waits for the extension before it fails.
const WAIT_LIMIT: Duration = Duration::from_secs(10);

pub struct FakeLambda {
    /// `host:port`, the value of `AWS_LAMBDA_RUNTIME_API`.
    pub address: String,
    state: Arc<State>,
    to_extension: mpsc::UnboundedSender<Value>,
    to_runtime: mpsc::UnboundedSender<Invocation>,
    /// Number of `/event/next` calls when the last event was sent.
    next_calls_at_last_event: Mutex<usize>,
    /// When the last invocation started, for Telemetry buffering.
    last_invoke_at: Mutex<Instant>,
}

struct State {
    extension_events: tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>,
    runtime_events: tokio::sync::Mutex<mpsc::UnboundedReceiver<Invocation>>,
    /// Counts the extension's `/event/next` calls, including the one that waits now.
    next_calls: watch::Sender<usize>,
    registrations: Mutex<Vec<ReceivedRequest>>,
    telemetry_subscriptions: Mutex<Vec<ReceivedRequest>>,
    /// What reached Lambda from the runtime through the extension's proxy.
    from_runtime: Mutex<Vec<ReceivedRequest>>,
    /// Counts the runtime's `/runtime/invocation/next` calls that reached Lambda.
    runtime_next_calls: watch::Sender<usize>,
}

impl FakeLambda {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (to_extension, extension_events) = mpsc::unbounded_channel();
        let (to_runtime, runtime_events) = mpsc::unbounded_channel();
        let state = Arc::new(State {
            extension_events: tokio::sync::Mutex::new(extension_events),
            runtime_events: tokio::sync::Mutex::new(runtime_events),
            next_calls: watch::channel(0).0,
            registrations: Mutex::default(),
            telemetry_subscriptions: Mutex::default(),
            from_runtime: Mutex::default(),
            runtime_next_calls: watch::channel(0).0,
        });

        let handler_state = state.clone();
        serve(listener, move |req| handle(handler_state.clone(), req));

        Self {
            address,
            state,
            to_extension,
            to_runtime,
            next_calls_at_last_event: Mutex::new(0),
            last_invoke_at: Mutex::new(Instant::now()),
        }
    }

    // ----- Driving the sandbox -----

    /// Starts an invocation: the extension gets INVOKE, and the runtime's next
    /// `/runtime/invocation/next` returns the event.
    pub fn invoke(&self, invocation: &Invocation) {
        self.mark_event_sent();
        *self.last_invoke_at.lock().unwrap() = Instant::now();
        self.to_extension.send(invocation.invoke_event()).unwrap();
        self.to_runtime.send(invocation.clone()).unwrap();
    }

    /// Starts an invocation for the runtime only. The extension gets INVOKE
    /// when the test calls [`FakeLambda::deliver_invoke_to_extension`]. Lambda
    /// does not promise which side sees the invocation first.
    pub fn invoke_runtime_first(&self, invocation: &Invocation) {
        *self.last_invoke_at.lock().unwrap() = Instant::now();
        self.to_runtime.send(invocation.clone()).unwrap();
    }

    pub fn deliver_invoke_to_extension(&self, invocation: &Invocation) {
        self.mark_event_sent();
        self.to_extension.send(invocation.invoke_event()).unwrap();
    }

    /// Sends SHUTDOWN and waits until the extension is done with it.
    pub async fn shutdown(&self, reason: &str) {
        self.mark_event_sent();
        self.to_extension.send(shutdown_event(reason)).unwrap();
        self.wait_for_extension_to_finish().await;
    }

    /// POSTs one Telemetry API batch to the destination the extension
    /// subscribed with, and waits for its answer.
    ///
    /// Like Lambda, it holds records for the buffering window the extension
    /// subscribed with (`buffering.timeoutMs`), counted from the start of the
    /// invocation, so a batch never arrives sooner than it could in production.
    pub async fn send_telemetry(&self, records: Vec<Value>) {
        let window = Duration::from_millis(
            self.subscription()["buffering"]["timeoutMs"]
                .as_u64()
                .unwrap_or(0),
        );
        let deliver_at = *self.last_invoke_at.lock().unwrap() + window;
        tokio::time::sleep_until(deliver_at.into()).await;
        self.send_telemetry_now(records).await;
    }

    /// Like [`FakeLambda::send_telemetry`], without the buffering window.
    pub async fn send_telemetry_now(&self, records: Vec<Value>) {
        let uri = format!("http://127.0.0.1:{}/v1/telemetry", self.telemetry_port());
        let request = hyper::Request::post(uri)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(Value::Array(records).to_string())))
            .unwrap();
        let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
        let response = client.request(request).await.unwrap();
        assert_eq!(
            response.status(),
            200,
            "the extension rejected a Telemetry batch"
        );
    }

    /// Waits until the extension calls `/event/next` again after the last
    /// INVOKE or SHUTDOWN. Real Lambda waits for the same signal before it
    /// freezes the sandbox, so whatever the extension did not finish by then
    /// would not run in production either.
    pub async fn wait_for_extension_to_finish(&self) {
        let calls_before = *self.next_calls_at_last_event.lock().unwrap();
        self.wait_for_next_call_after(calls_before).await;
    }

    /// Whether the extension called `/event/next` again after the last INVOKE
    /// or SHUTDOWN, without waiting for it.
    pub fn extension_has_finished(&self) -> bool {
        *self.state.next_calls.borrow() > *self.next_calls_at_last_event.lock().unwrap()
    }

    pub(crate) async fn wait_for_extension_to_register(&self) {
        self.wait_for_next_call_after(0).await;
    }

    /// Waits until `count` of the runtime's `/next` calls reached Lambda
    /// through the extension's proxy.
    pub async fn wait_for_runtime_next_calls(&self, count: usize) {
        let mut calls = self.state.runtime_next_calls.subscribe();
        let waited = tokio::time::timeout(WAIT_LIMIT, calls.wait_for(|n| *n >= count)).await;
        assert!(waited.is_ok(), "the runtime's /next did not reach Lambda");
    }

    // ----- What the extension and the runtime sent -----

    pub fn registrations(&self) -> Vec<ReceivedRequest> {
        self.state.registrations.lock().unwrap().clone()
    }

    pub fn telemetry_subscriptions(&self) -> Vec<ReceivedRequest> {
        self.state.telemetry_subscriptions.lock().unwrap().clone()
    }

    /// Requests from the runtime that the extension forwarded to Lambda,
    /// such as `/response` and `/error`.
    pub fn requests_from_runtime(&self) -> Vec<ReceivedRequest> {
        self.state.from_runtime.lock().unwrap().clone()
    }

    // ----- Internals -----

    fn mark_event_sent(&self) {
        *self.next_calls_at_last_event.lock().unwrap() = *self.state.next_calls.borrow();
    }

    async fn wait_for_next_call_after(&self, calls: usize) {
        let mut next_calls = self.state.next_calls.subscribe();
        let waited = tokio::time::timeout(WAIT_LIMIT, next_calls.wait_for(|n| *n > calls)).await;
        assert!(
            waited.is_ok(),
            "the extension did not call /event/next within {:?}",
            WAIT_LIMIT
        );
    }

    fn subscription(&self) -> Value {
        let subscriptions = self.telemetry_subscriptions();
        let subscription = subscriptions
            .last()
            .expect("the extension never subscribed to the Telemetry API");
        serde_json::from_slice(&subscription.body).unwrap()
    }

    fn telemetry_port(&self) -> u16 {
        let uri: hyper::Uri = self.subscription()["destination"]["URI"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        uri.port_u16().unwrap()
    }
}

async fn handle(state: Arc<State>, req: ReceivedRequest) -> Response<Body> {
    let path = req.path.as_str();
    match (req.method.as_str(), path) {
        ("POST", "/2020-01-01/extension/register") => {
            state.registrations.lock().unwrap().push(req);
            Response::builder()
                .status(200)
                .header("lambda-extension-identifier", "test-extension-id")
                .body(Full::new(Bytes::from(
                    r#"{"functionName":"test-function","functionVersion":"$LATEST","handler":"index.handler"}"#,
                )))
                .unwrap()
        }
        ("GET", "/2020-01-01/extension/event/next") => {
            state.next_calls.send_modify(|n| *n += 1);
            // Like Lambda, hold the call open until there is an event.
            match state.extension_events.lock().await.recv().await {
                Some(event) => response(200, event.to_string()),
                None => std::future::pending().await,
            }
        }
        ("PUT", "/2022-07-01/telemetry") => {
            state.telemetry_subscriptions.lock().unwrap().push(req);
            response(200, "OK")
        }
        ("GET", "/2018-06-01/runtime/invocation/next") => {
            state.runtime_next_calls.send_modify(|n| *n += 1);
            let Some(invocation) = state.runtime_events.lock().await.recv().await else {
                return std::future::pending().await;
            };
            let mut builder = Response::builder()
                .status(200)
                .header("lambda-runtime-aws-request-id", &invocation.request_id)
                .header(
                    "lambda-runtime-deadline-ms",
                    invocation.deadline_ms().to_string(),
                )
                .header("lambda-runtime-invoked-function-arn", FUNCTION_ARN);
            if let Some(trace) = &invocation.trace_header {
                builder = builder.header("lambda-runtime-trace-id", trace);
            }
            builder
                .body(Full::new(Bytes::from(invocation.payload.clone())))
                .unwrap()
        }
        ("POST", _) if path.starts_with("/2018-06-01/runtime/") => {
            state.from_runtime.lock().unwrap().push(req);
            response(202, r#"{"status":"OK"}"#)
        }
        _ => response(
            404,
            format!("fake Lambda has no route {} {}", req.method, path),
        ),
    }
}
