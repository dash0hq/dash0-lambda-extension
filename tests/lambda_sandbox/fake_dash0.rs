//! A fake Dash0 ingress: an HTTPS OTLP endpoint that records every export.

use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use opentelemetry_proto::tonic::metrics::v1::{metric::Data, Metric};
use opentelemetry_proto::tonic::trace::v1::Span;
use prost::Message;
use tokio::net::TcpListener;

use super::http::{response, serve_tls, ReceivedRequest};

pub struct FakeDash0 {
    /// The value of `DASH0_ENDPOINT`.
    pub endpoint: String,
    /// A CA file that trusts this server, for the extension's `SSL_CERT_FILE`.
    pub cert_file: PathBuf,
    exports: Arc<Mutex<Vec<ReceivedRequest>>>,
    /// Held for writing by [`FakeDash0::hold_exports`]; answers wait for it.
    answers: Arc<tokio::sync::RwLock<()>>,
}

impl FakeDash0 {
    pub async fn start() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![certified.cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der())
                    .into(),
            )
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cert_file = std::env::temp_dir().join(format!("fake-dash0-{port}.pem"));
        std::fs::write(&cert_file, certified.cert.pem()).unwrap();

        let exports: Arc<Mutex<Vec<ReceivedRequest>>> = Arc::default();
        let recorded = exports.clone();
        let answers: Arc<tokio::sync::RwLock<()>> = Arc::default();
        let held = answers.clone();
        serve_tls(
            listener,
            tokio_rustls::TlsAcceptor::from(Arc::new(tls)),
            move |req| {
                let recorded = recorded.clone();
                let held = held.clone();
                async move {
                    recorded.lock().unwrap().push(req);
                    let _answer = held.read().await;
                    response(200, "")
                }
            },
        );

        Self {
            endpoint: format!("https://localhost:{port}"),
            cert_file,
            exports,
            answers,
        }
    }

    /// Records exports but answers none of them until the returned guard is
    /// dropped, like a slow backend. Keep it shorter than the extension's
    /// request timeout (`DASH0_REQUEST_TIMEOUT`, 2 s by default).
    pub async fn hold_exports(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.answers.clone().write_owned().await
    }

    /// Waits until at least `count` export requests arrived.
    pub async fn wait_for_exports(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while self.exports.lock().unwrap().len() < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected {count} exports, got {}",
                self.exports.lock().unwrap().len()
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// Every export request, in arrival order.
    pub fn exports(&self) -> Vec<ReceivedRequest> {
        self.exports.lock().unwrap().clone()
    }

    /// Every exported span, across all trace exports.
    pub fn spans(&self) -> Vec<Span> {
        self.decoded::<ExportTraceServiceRequest>("/v1/traces")
            .into_iter()
            .flat_map(|r| r.resource_spans)
            .flat_map(|rs| rs.scope_spans)
            .flat_map(|ss| ss.spans)
            .collect()
    }

    /// The spans called `name`.
    pub fn spans_named(&self, name: &str) -> Vec<Span> {
        self.spans()
            .into_iter()
            .filter(|s| s.name == name)
            .collect()
    }

    /// The one span called `name`. Fails if there is none or more than one.
    pub fn span_named(&self, name: &str) -> Span {
        let mut matching = self.spans_named(name);
        assert_eq!(
            matching.len(),
            1,
            "expected exactly one span named {name:?}; exported spans: {:?}",
            self.spans().iter().map(|s| &s.name).collect::<Vec<_>>()
        );
        matching.remove(0)
    }

    /// Every exported metric, across all metric exports.
    pub fn metrics(&self) -> Vec<Metric> {
        self.decoded::<ExportMetricsServiceRequest>("/v1/metrics")
            .into_iter()
            .flat_map(|r| r.resource_metrics)
            .flat_map(|rm| rm.scope_metrics)
            .flat_map(|sm| sm.metrics)
            .collect()
    }

    /// The single recorded value of the histogram `name`.
    pub fn histogram_value(&self, name: &str) -> f64 {
        let metrics: Vec<Metric> = self
            .metrics()
            .into_iter()
            .filter(|m| m.name == name)
            .collect();
        assert_eq!(
            metrics.len(),
            1,
            "expected exactly one metric named {name:?}"
        );
        match &metrics[0].data {
            Some(Data::Histogram(h)) => {
                assert_eq!(h.data_points.len(), 1, "{name}: expected one data point");
                h.data_points[0].sum.expect("histogram without a sum")
            }
            other => panic!("{name} is not a histogram: {other:?}"),
        }
    }

    /// Every recorded value of the histogram `name`, as
    /// `(end of the measured interval in unix nanos, value)`, oldest first.
    pub fn histogram_points(&self, name: &str) -> Vec<(u64, f64)> {
        let mut points: Vec<(u64, f64)> = self
            .metrics()
            .into_iter()
            .filter(|m| m.name == name)
            .flat_map(|m| match m.data {
                Some(Data::Histogram(h)) => h.data_points,
                other => panic!("{name} is not a histogram: {other:?}"),
            })
            .map(|p| (p.time_unix_nano, p.sum.expect("histogram without a sum")))
            .collect();
        points.sort_by_key(|(time, _)| *time);
        points
    }

    /// Every exported log record, across all log exports.
    pub fn logs(&self) -> Vec<LogRecord> {
        self.decoded::<ExportLogsServiceRequest>("/v1/logs")
            .into_iter()
            .flat_map(|r| r.resource_logs)
            .flat_map(|rl| rl.scope_logs)
            .flat_map(|sl| sl.log_records)
            .collect()
    }

    fn decoded<M: Message + Default>(&self, path: &str) -> Vec<M> {
        self.exports()
            .into_iter()
            .filter(|e| e.path == path)
            .map(|e| {
                let body = if e.header("content-encoding") == Some("gzip") {
                    let mut out = Vec::new();
                    flate2::read::GzDecoder::new(&e.body[..])
                        .read_to_end(&mut out)
                        .unwrap();
                    out
                } else {
                    e.body.to_vec()
                };
                M::decode(&body[..]).unwrap_or_else(|err| panic!("bad OTLP on {path}: {err}"))
            })
            .collect()
    }
}

impl Drop for FakeDash0 {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cert_file);
    }
}
