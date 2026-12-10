//! DASH0_NEXT live log tee.
//!
//! The extension creates three FIFOs before it registers, so they exist when
//! Lambda starts the runtime. The wrapper (`setup_log_tee` in `opt/shared.sh`)
//! moves the runtime's log channels to fds 17-19 and points the runtime at the
//! FIFOs instead:
//!
//! | FIFO  | Replaces                    | Content                                  |
//! |-------|-----------------------------|------------------------------------------|
//! | `tl`  | `_LAMBDA_TELEMETRY_LOG_FD`  | Framed records written by the RIC        |
//! | `out` | fd 1                        | stdout bytes                             |
//! | `err` | fd 2                        | stderr bytes                             |
//!
//! Once the extension is in this path, the customer's logs depend on it, so it
//! follows two rules: it never stops draining a FIFO (a full FIFO would block
//! the runtime's `write()`), and it forwards every byte to the original channel
//! before it parses anything. Parsed lines become `function` logs of the
//! invocation the runtime proxy delivered last, as if the Telemetry API had
//! sent them; the Telemetry receiver then skips its own `function` records.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::{Condvar, Mutex};

use crate::state::invocation_data::TelemetryLog;

/// Frame header of `_LAMBDA_TELEMETRY_LOG_FD` records: type, length, µs timestamp.
const FRAME_HEADER: usize = 16;
/// Upper 16 bits of every frame type.
const FRAME_MAGIC: u32 = 0xa55a_0000;
/// Bytes held per channel while the original is not open yet.
const MAX_PENDING: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Channel {
    TelemetryLogFd,
    Stdout,
    Stderr,
}

impl Channel {
    const ALL: [Channel; 3] = [Channel::TelemetryLogFd, Channel::Stdout, Channel::Stderr];

    fn fifo(self) -> &'static str {
        match self {
            Channel::TelemetryLogFd => "tl",
            Channel::Stdout => "out",
            Channel::Stderr => "err",
        }
    }

    /// Where the wrapper moved the original channel in the runtime process.
    fn original_fd(self) -> u32 {
        match self {
            Channel::TelemetryLogFd => 19,
            Channel::Stdout => 17,
            Channel::Stderr => 18,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// The original channel, once opened, and bytes read before that.
#[derive(Default)]
struct Target {
    file: Option<File>,
    pending: Vec<u8>,
}

static TARGETS: Lazy<[Mutex<Target>; 3]> = Lazy::new(Default::default);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static DROPPED_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Whether the runtime's logs go through the tee. The Telemetry receiver then
/// drops `function` records, which would duplicate the tee's.
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Creates the FIFOs and starts the readers. Call before registering with the
/// Extensions API. Does nothing when the tee is disabled, except removing a
/// stale ready file, so the wrapper never redirects to a dead tee.
pub fn start() {
    let dir = crate::config::user::log_tee_dir();
    // /tmp survives a runtime reset, so files of an earlier extension may remain.
    let _ = std::fs::remove_file(dir.join("ready"));
    let _ = std::fs::remove_file(dir.join("runtime.pid"));
    if !crate::config::user::is_log_tee_enabled() {
        return;
    }
    match open_fifos(&dir) {
        Ok(readers) => {
            for (channel, reader) in readers {
                std::thread::spawn(move || drain(channel, reader, store));
            }
            let watched = dir.clone();
            std::thread::spawn(move || open_originals(&watched));
            if let Err(e) = write_atomically(&dir.join("ready"), &std::process::id().to_string()) {
                tracing::warn!(
                    "[{}] Log tee off: cannot write the ready file: {}",
                    crate::log_prefix(),
                    e
                );
            }
        }
        Err(e) => tracing::warn!(
            "[{}] Log tee off: cannot create the FIFOs in {}: {}",
            crate::log_prefix(),
            dir.display(),
            e
        ),
    }
}

fn open_fifos(dir: &Path) -> std::io::Result<Vec<(Channel, File)>> {
    std::fs::create_dir_all(dir)?;
    let mut readers = Vec::new();
    for channel in Channel::ALL {
        let path = dir.join(channel.fifo());
        let _ = std::fs::remove_file(&path);
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        // SAFETY: c_path is a valid NUL-terminated path.
        if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Read-write: the open does not wait for a writer, and the reader never
        // sees EOF when the runtime restarts.
        readers.push((
            channel,
            OpenOptions::new().read(true).write(true).open(&path)?,
        ));
    }
    Ok(readers)
}

fn write_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

/// Waits for the wrapper's PID file, then opens the runtime's original
/// channels through `/proc/<pid>/fd` and forwards what was held so far.
fn open_originals(dir: &Path) {
    let pid_file = dir.join("runtime.pid");
    let started = Instant::now();
    let pid = loop {
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            if !pid.trim().is_empty() {
                break pid.trim().to_string();
            }
        }
        // A function without the wrapper never writes it; stop polling fast.
        let pause = if started.elapsed() < Duration::from_secs(30) {
            2
        } else {
            100
        };
        std::thread::sleep(Duration::from_millis(pause));
    };
    ACTIVE.store(true, Ordering::Relaxed);
    for channel in Channel::ALL {
        let path: PathBuf = format!("/proc/{pid}/fd/{}", channel.original_fd()).into();
        match OpenOptions::new().write(true).open(&path) {
            Ok(mut file) => {
                let mut target = TARGETS[channel.index()].lock();
                let pending = std::mem::take(&mut target.pending);
                if let Err(e) = file.write_all(&pending) {
                    forward_failed(channel, e);
                }
                target.file = Some(file);
            }
            // The tee channel is missing on runtimes without a log FD (provided.*).
            Err(_) if matches!(channel, Channel::TelemetryLogFd) => {}
            Err(e) => tracing::error!(
                "[{}] Log tee cannot open the runtime's original {}: {}",
                crate::log_prefix(),
                channel.fifo(),
                e
            ),
        }
    }
}

/// Copies queued per channel for the parser: up to 64 reads of at most 64 KiB.
const COPY_QUEUE: usize = 64;
static DROPPED_COPY_BYTES: AtomicUsize = AtomicUsize::new(0);

enum Copy {
    Bytes(Vec<u8>),
    /// Everything read before this was parsed and stored once it is processed.
    Barrier(u64),
}

/// Write end of each drain thread's wake-up pipe; -1 until the thread runs.
static WAKE: [AtomicI32; 3] = [AtomicI32::new(-1), AtomicI32::new(-1), AtomicI32::new(-1)];
/// The latest barrier `settle` asked for.
static REQUESTED: AtomicU64 = AtomicU64::new(0);
/// The latest barrier each channel's parser processed.
static SETTLED: Mutex<[u64; 3]> = parking_lot::const_mutex([0; 3]);
static SETTLED_CHANGED: Condvar = Condvar::new();

/// Waits until every byte the runtime wrote before this call is parsed and
/// stored as a function log, or `limit` passes. Returns whether it settled.
///
/// The runtime proxy calls this once the runtime asked for its next event:
/// all of the finished invocation's writes are in the FIFOs by then.
pub fn settle(limit: Duration) -> bool {
    let barrier = REQUESTED.fetch_add(1, Ordering::SeqCst) + 1;
    for wake in &WAKE {
        let fd = wake.load(Ordering::SeqCst);
        if fd >= 0 {
            // SAFETY: fd is the write end of a pipe this module never closes.
            unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
        }
    }
    let deadline = Instant::now() + limit;
    let mut settled = SETTLED.lock();
    while settled.iter().any(|&s| s < barrier) {
        if SETTLED_CHANGED
            .wait_until(&mut settled, deadline)
            .timed_out()
        {
            return settled.iter().all(|&s| s >= barrier);
        }
    }
    true
}

fn mark_settled(channel: Channel, barrier: u64) {
    let mut settled = SETTLED.lock();
    let slot = &mut settled[channel.index()];
    *slot = (*slot).max(barrier);
    SETTLED_CHANGED.notify_all();
}

/// Reads one FIFO until the extension exits. Never stops while it can read.
///
/// This thread only reads and forwards, so the runtime's path to CloudWatch
/// never waits on parsing, storing or exporting. Copies go to a parser thread
/// through a bounded queue; when the parser falls behind, copies are dropped
/// and counted, never the forwarded bytes.
///
/// It waits on the FIFO and on a wake-up pipe. A wake-up from `settle` makes
/// it read the FIFO until it is empty, then queue a barrier behind the copies.
/// `store` takes the parsed records (`store` below, outside tests).
fn drain(channel: Channel, mut reader: File, store: fn(Vec<TelemetryLog>)) {
    let (copies, queued) = std::sync::mpsc::sync_channel::<Copy>(COPY_QUEUE);
    std::thread::spawn(move || {
        let mut parser = Parser::default();
        for copy in queued {
            match copy {
                Copy::Bytes(bytes) => store(parser.push(channel, &bytes)),
                Copy::Barrier(barrier) => mark_settled(channel, barrier),
            }
        }
    });
    let wake = match wake_pipe() {
        Ok(wake) => wake,
        Err(e) => return drain_stopped(channel, e),
    };
    WAKE[channel.index()].store(wake[1], Ordering::SeqCst);
    // SAFETY: the reader's fd stays open for the life of this thread.
    unsafe {
        let flags = libc::fcntl(reader.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake[0],
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: fds is a valid array of two pollfd.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return drain_stopped(channel, e);
        }
        let barrier = (fds[1].revents != 0).then(|| {
            let mut sink = [0u8; 64];
            // SAFETY: wake[0] is a non-blocking pipe read end; sink is writable.
            while unsafe { libc::read(wake[0], sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
            REQUESTED.load(Ordering::SeqCst)
        });
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break, // not reached: the extension holds a write end
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return drain_stopped(channel, e),
            };
            forward(channel, &buf[..n]);
            if copies.try_send(Copy::Bytes(buf[..n].to_vec())).is_err()
                && DROPPED_COPY_BYTES.fetch_add(n, Ordering::Relaxed) == 0
            {
                tracing::warn!(
                    "[{}] Log tee is behind; dropping copies of function logs (they still reach CloudWatch)",
                    crate::log_prefix()
                );
            }
        }
        if let Some(barrier) = barrier {
            // Waits only while the parser holds a full queue, which it drains.
            let _ = copies.send(Copy::Barrier(barrier));
        }
    }
}

fn wake_pipe() -> std::io::Result<[i32; 2]> {
    let mut fds = [-1; 2];
    // SAFETY: fds has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(fds)
}

/// A channel nobody reads can never settle; settle must not wait for it.
fn drain_stopped(channel: Channel, e: std::io::Error) {
    tracing::error!(
        "[{}] Log tee stopped reading {}: {}",
        crate::log_prefix(),
        channel.fifo(),
        e
    );
    mark_settled(channel, u64::MAX);
}

fn forward(channel: Channel, bytes: &[u8]) {
    let mut guard = TARGETS[channel.index()].lock();
    let target = &mut *guard;
    if let Some(file) = target.file.as_mut() {
        if let Err(e) = file.write_all(bytes) {
            forward_failed(channel, e);
        }
    } else if target.pending.len() + bytes.len() <= MAX_PENDING {
        target.pending.extend_from_slice(bytes);
    } else if DROPPED_BYTES.fetch_add(bytes.len(), Ordering::Relaxed) == 0 {
        tracing::error!(
            "[{}] Log tee dropped runtime output: the original {} is not open",
            crate::log_prefix(),
            channel.fifo()
        );
    }
}

fn forward_failed(channel: Channel, e: std::io::Error) {
    if DROPPED_BYTES.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::error!(
            "[{}] Log tee cannot forward to the original {}: {}",
            crate::log_prefix(),
            channel.fifo(),
            e
        );
    }
}

fn store(records: Vec<TelemetryLog>) {
    if records.is_empty() {
        return;
    }
    let bytes: usize = records
        .iter()
        .map(|r| r.record.as_str().map_or(0, str::len))
        .sum();
    if !crate::otlp::flusher::admit(bytes, "function logs") {
        return;
    }
    crate::state::invocation_entry::store_telemetry_logs(records);
    crate::otlp::flusher::stored();
}

/// Turns the bytes of one channel into `function` records: frames on the
/// log FD, lines on stdout and stderr (reads split lines, as on Lambda).
#[derive(Default)]
struct Parser {
    partial: Vec<u8>,
}

impl Parser {
    fn push(&mut self, channel: Channel, bytes: &[u8]) -> Vec<TelemetryLog> {
        self.partial.extend_from_slice(bytes);
        let mut records = Vec::new();
        match channel {
            Channel::TelemetryLogFd => {
                while self.partial.len() >= FRAME_HEADER {
                    let header = &self.partial[..FRAME_HEADER];
                    let frame_type = u32::from_be_bytes(header[0..4].try_into().unwrap());
                    let len = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
                    let micros = u64::from_be_bytes(header[8..16].try_into().unwrap());
                    if frame_type & 0xffff_0000 != FRAME_MAGIC {
                        // Not a frame: keep the bytes as text rather than lose them.
                        let text = String::from_utf8_lossy(&self.partial).into_owned();
                        self.partial.clear();
                        records.push(function_log(&text, None));
                        break;
                    }
                    if self.partial.len() < FRAME_HEADER + len {
                        break;
                    }
                    let body = &self.partial[FRAME_HEADER..FRAME_HEADER + len];
                    let text = String::from_utf8_lossy(body);
                    records.push(function_log(
                        text.strip_suffix('\n').unwrap_or(&text),
                        Some(micros),
                    ));
                    self.partial.drain(..FRAME_HEADER + len);
                }
            }
            Channel::Stdout | Channel::Stderr => {
                while let Some(end) = self.partial.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&self.partial[..end]).into_owned();
                    self.partial.drain(..=end);
                    records.push(function_log(line.strip_suffix('\r').unwrap_or(&line), None));
                }
            }
        }
        records
    }
}

fn function_log(text: &str, micros: Option<u64>) -> TelemetryLog {
    let time = micros
        .and_then(|us| chrono::DateTime::from_timestamp_micros(us as i64))
        .unwrap_or_else(chrono::Utc::now);
    TelemetryLog {
        time: time.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        r#type: "function".to_string(),
        record: serde_json::Value::String(text.to_string()),
        invocation_id: crate::state::invocation_data::get_current_invocation_id(),
        trace_id: None,
        span_id: None,
        custom_attributes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(frame_type: u32, micros: u64, body: &str) -> Vec<u8> {
        let mut f = frame_type.to_be_bytes().to_vec();
        f.extend_from_slice(&(body.len() as u32).to_be_bytes());
        f.extend_from_slice(&micros.to_be_bytes());
        f.extend_from_slice(body.as_bytes());
        f
    }

    fn texts(records: &[TelemetryLog]) -> Vec<&str> {
        records.iter().map(|r| r.record.as_str().unwrap()).collect()
    }

    #[test]
    fn frames_split_across_reads_become_one_record_each_with_the_ric_timestamp() {
        // Arrange: two frames, the second cut in the middle of its header.
        let mut bytes = frame(0xa55a_0003, 1_700_000_000_123_456, "first\n");
        bytes.extend(frame(0xa55a_000f, 1_700_000_001_000_000, "second"));
        let (a, b) = bytes.split_at(30);
        let mut parser = Parser::default();

        // Act
        let mut records = parser.push(Channel::TelemetryLogFd, a);
        records.extend(parser.push(Channel::TelemetryLogFd, b));

        // Assert
        assert_eq!(texts(&records), vec!["first", "second"]);
        assert_eq!(records[0].time, "2023-11-14T22:13:20.123456Z");
        assert_eq!(records[0].r#type, "function");
    }

    #[test]
    fn stdout_lines_are_reassembled_and_a_line_without_newline_waits() {
        // Arrange
        let mut parser = Parser::default();

        // Act
        let mut records = parser.push(Channel::Stdout, b"rust stderr ");
        records.extend(parser.push(Channel::Stdout, b"0\nnext\r\nhalf"));

        // Assert
        assert_eq!(texts(&records), vec!["rust stderr 0", "next"]);
    }

    #[test]
    fn settle_returns_once_every_line_written_before_it_is_stored() {
        // Arrange: the tee's readers on fresh FIFOs, with a store that takes
        // 50 ms per batch, so parsing lags behind the writes.
        static STORED: Mutex<Vec<String>> = parking_lot::const_mutex(Vec::new());
        fn slow_store(records: Vec<TelemetryLog>) {
            std::thread::sleep(Duration::from_millis(50));
            STORED.lock().extend(
                records
                    .iter()
                    .map(|r| r.record.as_str().unwrap().to_string()),
            );
        }
        let dir = std::env::temp_dir().join(format!("dash0-settle-{}", std::process::id()));
        for (channel, reader) in open_fifos(&dir).unwrap() {
            std::thread::spawn(move || drain(channel, reader, slow_store));
        }
        while WAKE.iter().any(|w| w.load(Ordering::SeqCst) < 0) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut stdout = OpenOptions::new()
            .write(true)
            .open(dir.join("out"))
            .unwrap();
        let lines: String = (0..1000).map(|i| format!("line {i:04}\n")).collect();

        // Act
        stdout.write_all(lines.as_bytes()).unwrap();
        let settled = settle(Duration::from_secs(5));

        // Assert
        assert!(settled);
        assert_eq!(STORED.lock().len(), 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bytes_that_are_not_frames_are_kept_as_text() {
        // Arrange
        let mut parser = Parser::default();

        // Act
        let records = parser.push(Channel::TelemetryLogFd, b"plain text written to the log fd");

        // Assert
        assert_eq!(texts(&records), vec!["plain text written to the log fd"]);
    }
}
