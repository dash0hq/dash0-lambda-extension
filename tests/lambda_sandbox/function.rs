//! A fake function runtime. It talks to the extension's proxy exactly where
//! a real runtime talks to `AWS_LAMBDA_RUNTIME_API`.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::HeaderMap;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message;

pub struct FakeFunction {
    proxy: String,
    client: Client<HttpConnector, Full<Bytes>>,
}

/// What the runtime got from `/runtime/invocation/next`.
pub struct NextEvent {
    pub request_id: String,
    pub headers: HeaderMap,
    pub body: String,
}

/// The answer the runtime got back from the proxy.
pub struct Answer {
    pub status: u16,
    pub body: String,
}

impl FakeFunction {
    pub fn new(extension_port: u16) -> Self {
        Self {
            proxy: format!("http://127.0.0.1:{extension_port}"),
            client: Client::builder(TokioExecutor::new()).build_http(),
        }
    }

    /// Asks for the next event, as the runtime interface client does.
    pub async fn next(&self) -> NextEvent {
        let request =
            hyper::Request::get(format!("{}/2018-06-01/runtime/invocation/next", self.proxy))
                .body(Full::default())
                .unwrap();
        let response = self.client.request(request).await.unwrap();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        NextEvent {
            request_id: headers["lambda-runtime-aws-request-id"]
                .to_str()
                .unwrap()
                .to_string(),
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }

    /// Returns `body` as the handler's result.
    pub async fn respond(&self, request_id: &str, body: &str) -> Answer {
        self.post(
            &format!("/2018-06-01/runtime/invocation/{request_id}/response"),
            &[],
            body.as_bytes().to_vec(),
        )
        .await
    }

    /// Reports a handler error, as runtimes do when the handler throws.
    pub async fn report_error(&self, request_id: &str, error_type: &str, body: &str) -> Answer {
        self.post(
            &format!("/2018-06-01/runtime/invocation/{request_id}/error"),
            &[("lambda-runtime-function-error-type", error_type)],
            body.as_bytes().to_vec(),
        )
        .await
    }

    /// Sends spans to the extension's OTLP receiver, as an OpenTelemetry SDK does.
    pub async fn send_spans(&self, spans: ExportTraceServiceRequest) -> Answer {
        self.post(
            "/v1/traces",
            &[("content-type", "application/x-protobuf")],
            spans.encode_to_vec(),
        )
        .await
    }

    async fn post(&self, path: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Answer {
        let mut request = hyper::Request::post(format!("{}{path}", self.proxy));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = self
            .client
            .request(request.body(Full::new(Bytes::from(body))).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Answer {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }
}
