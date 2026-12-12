//! The extension binary under test, started as a child process.

use std::process::Stdio;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use super::events::FUNCTION_NAME;
use super::fake_dash0::FakeDash0;
use super::fake_lambda::FakeLambda;
use super::http::free_port;

pub struct Extension {
    /// The port of the runtime API proxy and the OTLP and Telemetry receivers.
    pub port: u16,
    _process: Child,
    output: Arc<Mutex<Vec<String>>>,
}

impl Extension {
    pub fn start(lambda: &FakeLambda, dash0: &FakeDash0, env: &[(String, String)]) -> Self {
        let port = free_port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_aws-lambda-runtime-api-proxy-rs"));
        command
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("AWS_LAMBDA_RUNTIME_API", &lambda.address)
            .env("AWS_LAMBDA_FUNCTION_NAME", FUNCTION_NAME)
            .env("AWS_REGION", "eu-central-1")
            .env("DASH0_LISTENER_PORT", port.to_string())
            .env("DASH0_ENDPOINT", &dash0.endpoint)
            .env("DASH0_TOKEN", "test-token")
            .env("DASH0_EXTENSION_LOG_LEVEL", "info")
            .env("SSL_CERT_FILE", &dash0.cert_file)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut process = command.spawn().expect("cannot start the extension binary");

        let output: Arc<Mutex<Vec<String>>> = Arc::default();
        collect_lines(process.stdout.take().unwrap(), output.clone());
        collect_lines(process.stderr.take().unwrap(), output.clone());

        Self {
            port,
            _process: process,
            output,
        }
    }

    /// The extension's process ID, for reading its CPU time and memory.
    pub fn pid(&self) -> u32 {
        self._process.id().expect("the extension exited")
    }

    /// The extension's own log lines (stdout and stderr) that contain `text`.
    pub fn log_lines_containing(&self, text: &str) -> Vec<String> {
        self.output
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(text))
            .cloned()
            .collect()
    }
}

impl Drop for Extension {
    fn drop(&mut self) {
        // A failing test shows what the extension logged.
        if std::thread::panicking() {
            eprintln!("----- extension output -----");
            for line in self.output.lock().unwrap().iter() {
                eprintln!("{line}");
            }
        }
    }
}

fn collect_lines(
    stream: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    output: Arc<Mutex<Vec<String>>>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            output.lock().unwrap().push(line);
        }
    });
}
