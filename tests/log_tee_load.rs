//! Load benchmark for the DASH0_NEXT log tee. Not part of the normal test run:
//!
//! ```text
//! cargo test --release --test log_tee_load -- --ignored --nocapture
//! ```
//!
//! A Python "runtime" starts through the wrapper's `setup_log_tee`, as on
//! Lambda, and floods half its volume as 1 KiB stdout lines (buffered, like
//! `print`) and half as RIC frames on the log channel (one write per record,
//! like Python `logging` or Node `console`). The test plays Lambda: it drains
//! both original channels as fast as it can and counts what arrives.
//!
//! The point is the runtime's path to CloudWatch: with the tee, every byte
//! must still arrive, and the runtime must not write slower, even when the
//! extension cannot export.

mod lambda_sandbox;

use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lambda_sandbox::*;
use tokio::io::AsyncWriteExt;

const LINE: usize = 1024;

const WRITER: &str = r#"
import os, struct, sys, time
mb = int(sys.argv[1]); result = sys.argv[2]
rate = float(os.environ.get("RATE_MBPS") or 0)  # 0: as fast as possible
split = os.environ.get("SPLIT_FRAMES") == "1"
fd = int(os.environ["_LAMBDA_TELEMETRY_LOG_FD"])
records = mb * 1024 // 2
line = b"x" * (1023) + b"\n"
msg = b"y" * 1024
sys.stdin.readline()
start = time.perf_counter()
out = sys.stdout.buffer
def pace(i):
    # i records of each kind written so far: 2 KiB per step overall
    if rate and i % 256 == 0:
        ahead = i * 2048 / (rate * 1024 * 1024) - (time.perf_counter() - start)
        if ahead > 0:
            time.sleep(ahead)
for i in range(records):
    out.write(line)
    header = struct.pack(">IIQ", 0xa55a0003, len(msg), time.time_ns() // 1000)
    if split:
        # Like Node's RIC: the header and the message are two writes.
        os.write(fd, header); os.write(fd, msg)
    else:
        os.write(fd, header + msg)
    pace(i)
out.flush()
elapsed = time.perf_counter() - start
open(result + ".tmp", "w").write(str(elapsed)); os.rename(result + ".tmp", result)
sys.stdin.readline()
"#;

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    NoTee,
    Tee,
    TeeWhileExportsBlocked,
}

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Scenario::NoTee => "no tee (baseline)",
            Scenario::Tee => "tee",
            Scenario::TeeWhileExportsBlocked => "tee, exports blocked",
        }
    }
}

struct Result {
    write_secs: f64,
    deliver_secs: f64,
    delivered_ok: bool,
    extension_cpu_ms: u64,
    extension_peak_rss_mb: f64,
    exported_logs: usize,
    /// Exported records with bytes that are neither a line nor a message,
    /// such as frame headers.
    garbled_logs: usize,
    drops: String,
}

fn cpu_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

fn peak_rss_mb(pid: u32) -> f64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let kb: f64 = status
        .lines()
        .find(|l| l.starts_with("VmHWM:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap()
        .parse()
        .unwrap();
    kb / 1024.0
}

/// Counts bytes from `reader` on its own thread, like Lambda reading a pipe.
fn count_bytes(mut reader: impl Read + Send + 'static) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            counted.fetch_add(n, Ordering::Relaxed);
        }
    });
    count
}

async fn run(scenario: Scenario, mb: usize) -> Result {
    run_with(scenario, mb, false).await
}

/// Pins every thread of `pid` and three busy threads of this process to CPU 0,
/// until the returned flag is cleared: the tee's parser, at a lower priority,
/// then falls behind as on a small Lambda.
fn starve(pid: u32) -> Arc<std::sync::atomic::AtomicBool> {
    fn pin(tid: libc::pid_t) {
        // SAFETY: a zeroed cpu_set_t with CPU 0 set, passed by reference.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(0, &mut set);
            libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &set);
        }
    }
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).unwrap() {
        pin(task.unwrap().file_name().to_str().unwrap().parse().unwrap());
    }
    let busy = Arc::new(std::sync::atomic::AtomicBool::new(true));
    for _ in 0..3 {
        let running = busy.clone();
        std::thread::spawn(move || {
            pin(0);
            while running.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        });
    }
    busy
}

/// `split_frames`: write each frame's header and message separately, while
/// the extension gets little CPU.
async fn run_with(scenario: Scenario, mb: usize, split_frames: bool) -> Result {
    // Arrange
    let dir = std::env::temp_dir().join(format!("dash0-tee-load-{}", free_port()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir_text = dir.display().to_string();
    let mode = if scenario == Scenario::NoTee {
        Mode::Default
    } else {
        Mode::Next
    };
    // The tee starts only for a function with the wrapper.
    let sandbox = LambdaSandbox::start_with_env(
        mode,
        &[
            ("_DASH0_LOG_TEE_DIR", &dir_text),
            ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
        ],
    )
    .await;

    let tl_original = dir.join("tl-original");
    let status = std::process::Command::new("mkfifo")
        .arg(&tl_original)
        .status()
        .unwrap();
    assert!(status.success());
    let writer = dir.join("writer.py");
    std::fs::write(&writer, WRITER).unwrap();
    let result_file = dir.join("result");

    let mut runtime = tokio::process::Command::new("bash")
        .arg("-c")
        .arg(
            r#"exec 62>"$TL_ORIGINAL"; export _LAMBDA_TELEMETRY_LOG_FD=62
                source "$SHARED_SH"; setup_log_tee
                exec python3 "$WRITER" "$MB" "$RESULT""#,
        )
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("_DASH0_LOG_TEE_DIR", &dir_text)
        .env("TL_ORIGINAL", &tl_original)
        .env(
            "SHARED_SH",
            concat!(env!("CARGO_MANIFEST_DIR"), "/opt/shared.sh"),
        )
        .env("WRITER", &writer)
        .env("MB", mb.to_string())
        .env("RESULT", &result_file)
        .env(
            "RATE_MBPS",
            std::env::var("TEE_LOAD_RATE_MBPS").unwrap_or_default(),
        )
        .env("SPLIT_FRAMES", if split_frames { "1" } else { "0" })
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        // Lambda's stdout and stderr are pipes; the wrapper tees nothing else.
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = runtime.stdin.take().unwrap();
    let stdout = runtime.stdout.take().unwrap().into_owned_fd().unwrap();
    let stdout_count = count_bytes(std::fs::File::from(stdout));
    let stderr = runtime.stderr.take().unwrap().into_owned_fd().unwrap();
    let _stderr_count = count_bytes(std::fs::File::from(stderr));
    let tl_reader = std::fs::File::open(&tl_original).unwrap();
    let tl_count = count_bytes(tl_reader);

    let records = mb * 1024 / 2;
    let expected_stdout = records * LINE;
    let expected_tl = records * (16 + LINE);
    let pid = sandbox.extension.pid();

    // Act
    let started = LambdaTime::now();
    sandbox.lambda.invoke(&Invocation::new("req-1"));
    let event = sandbox.function.next().await;
    let blocked = match scenario {
        Scenario::TeeWhileExportsBlocked => Some(sandbox.dash0.hold_exports().await),
        _ => None,
    };
    let busy = split_frames.then(|| starve(pid));
    let cpu_before = cpu_ticks(pid);
    let go = Instant::now();
    stdin.write_all(b"go\n").await.unwrap();
    let deadline = go + Duration::from_secs(120);
    while stdout_count.load(Ordering::Relaxed) < expected_stdout
        || tl_count.load(Ordering::Relaxed) < expected_tl
    {
        if Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let deliver_secs = go.elapsed().as_secs_f64();
    while !result_file.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let write_secs: f64 = std::fs::read_to_string(&result_file)
        .unwrap_or_default()
        .parse()
        .unwrap_or(f64::NAN);
    drop(blocked);
    if let Some(busy) = busy {
        busy.store(false, Ordering::Relaxed);
    }
    sandbox.function.respond(&event.request_id, "{}").await;
    sandbox
        .lambda
        .send_telemetry(vec![
            platform_start("req-1", started),
            runtime_done_success("req-1", started.plus_ms(10), 10.0),
        ])
        .await;
    sandbox.lambda.wait_for_extension_to_finish().await;
    let extension_cpu_ms = (cpu_ticks(pid) - cpu_before) * 10;
    let extension_peak_rss_mb = peak_rss_mb(pid);
    stdin.write_all(b"done\n").await.unwrap();
    let _ = runtime.wait().await;

    let delivered_ok = stdout_count.load(Ordering::Relaxed) == expected_stdout
        && tl_count.load(Ordering::Relaxed) == expected_tl;
    let logs = sandbox.dash0.logs();
    let exported_logs = logs.len();
    let garbled_logs = logs
        .iter()
        .filter(|l| {
            use opentelemetry_proto::tonic::common::v1::any_value::Value;
            matches!(
                l.body.as_ref().and_then(|b| b.value.as_ref()),
                Some(Value::StringValue(s)) if s.chars().any(|c| c == '\u{fffd}' || c.is_control())
            )
        })
        .count();
    let mut drops: Vec<String> = Vec::new();
    for line in sandbox.extension.log_lines_containing("Dropped") {
        if let Some(bytes) = line
            .split("Dropped ")
            .nth(1)
            .and_then(|r| r.split(' ').next())
        {
            drops.push(format!(
                "buffer full {} MB",
                bytes.parse::<f64>().unwrap_or(0.0) / 1e6
            ));
        }
    }
    if !sandbox
        .extension
        .log_lines_containing("Log tee is behind")
        .is_empty()
    {
        drops.push("copy queue full".into());
    }
    let drops = if drops.is_empty() {
        "-".to_string()
    } else {
        drops.join(", ")
    };
    let _ = std::fs::remove_dir_all(&dir);
    Result {
        write_secs,
        deliver_secs,
        delivered_ok,
        extension_cpu_ms,
        extension_peak_rss_mb,
        exported_logs,
        garbled_logs,
        drops,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "load benchmark; run with --release --ignored --nocapture"]
async fn log_tee_load() {
    let sizes: Vec<usize> = std::env::var("TEE_LOAD_MB")
        .unwrap_or_else(|_| "10,40,80".into())
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect();
    println!(
        "| MB | scenario | runtime write s | MB/s | all bytes at originals | delivered s | ext CPU ms | ext peak RSS MB | logs exported / lines | copies dropped by |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    let mut failures = Vec::new();
    for mb in sizes {
        let scenarios: Vec<Scenario> = match std::env::var("TEE_LOAD_SCENARIOS").as_deref() {
            Ok("tee") => vec![Scenario::Tee],
            _ => vec![
                Scenario::NoTee,
                Scenario::Tee,
                Scenario::TeeWhileExportsBlocked,
            ],
        };
        for scenario in scenarios {
            let r = run(scenario, mb).await;
            println!(
                "| {mb} | {} | {:.3} | {:.0} | {} | {:.3} | {} | {:.1} | {} / {} | {} |",
                scenario.name(),
                r.write_secs,
                mb as f64 / r.write_secs,
                if r.delivered_ok { "yes" } else { "NO" },
                r.deliver_secs,
                r.extension_cpu_ms,
                r.extension_peak_rss_mb,
                r.exported_logs,
                mb * 1024,
                r.drops,
            );
            if !r.delivered_ok {
                failures.push(format!("{mb} MB, {}", scenario.name()));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "bytes missing at the originals: {failures:?}"
    );
}

/// Runs in the normal suite: the runtime's output reaches its original
/// channels even while the extension cannot export anything.
#[tokio::test(flavor = "multi_thread")]
async fn tee_delivers_every_byte_to_the_originals_while_exports_are_blocked() {
    // Arrange + Act
    let result = run(Scenario::TeeWhileExportsBlocked, 4).await;

    // Assert
    assert!(
        result.delivered_ok,
        "bytes missing at the original channels"
    );
}

/// Runs in the normal suite: when the tee drops copies of a runtime that
/// writes each frame's header and message separately, as Node's does, the
/// frames after a drop are still exported whole, never as header bytes.
#[tokio::test(flavor = "multi_thread")]
async fn tee_exports_no_frame_headers_when_it_drops_copies_of_split_frames() {
    // Arrange + Act: exports blocked and the extension short of CPU, so the
    // copies queue up and get dropped.
    let result = run_with(Scenario::TeeWhileExportsBlocked, 40, true).await;

    // Assert
    assert!(
        result.delivered_ok,
        "bytes missing at the original channels"
    );
    assert!(
        result.drops.contains("copy queue full"),
        "no copy was dropped: {}",
        result.drops
    );
    assert_eq!(
        result.garbled_logs, 0,
        "of {} exported logs",
        result.exported_logs
    );
}
