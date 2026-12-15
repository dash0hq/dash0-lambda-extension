//! DASH0_NEXT live log tee.
//!
//! The extension creates its FIFOs before it registers, so they exist when
//! Lambda starts the runtime. The wrapper (`setup_log_tee` in `opt/shared.sh`)
//! copies the runtime's log channels to free fds and names them in
//! `runtime.pid`; the extension opens those originals through `/proc` and
//! answers `ok` on the `ack` FIFO. Only then does the wrapper point the runtime
//! at the FIFOs and close its copies:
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

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::{Condvar, Mutex};

use crate::state::invocation_data::TelemetryLog;

/// Frame header of `_LAMBDA_TELEMETRY_LOG_FD` records: type, length, µs timestamp.
const FRAME_HEADER: usize = 16;
/// The first two bytes of every frame (the upper 16 bits of its type).
const FRAME_MAGIC: [u8; 2] = [0xa5, 0x5a];
/// Bytes held per channel while the original is not open yet.
const MAX_PENDING: usize = 4 * 1024 * 1024;
/// Longest record: Dash0 rejects longer log bodies. A longer frame keeps its
/// first `MAX_LINE` bytes; a longer run without a newline on stdout or stderr
/// (progress bars, binary output) is cut into records of this size. Lambda
/// cuts lines at 1,046,502 bytes on its way to CloudWatch.
const MAX_LINE: usize = crate::otlp::log_mutations::MAX_LOG_BODY_BYTES;
/// How far a frame's timestamp may be from now for its header to be trusted
/// with a length over `MAX_LINE`.
const MAX_CLOCK_SKEW_MICROS: u64 = 3600 * 1_000_000;

/// The FIFOs `start` creates: one per channel, and the one it answers the
/// wrapper on.
const FIFOS: [&str; 4] = ["tl", "out", "err", "ack"];

#[derive(Clone, Copy)]
enum Channel {
    TelemetryLogFd,
    Stdout,
    Stderr,
}

impl Channel {
    const ALL: [Channel; 3] = [Channel::TelemetryLogFd, Channel::Stdout, Channel::Stderr];

    fn fifo(self) -> &'static str {
        FIFOS[self.index()]
    }

    fn index(self) -> usize {
        self as usize
    }

    /// How the tee's reports to Dash0 name the channel.
    fn name(self) -> &'static str {
        ["log_fd", "stdout", "stderr"][self.index()]
    }
}

/// Bytes read before the original channel was open.
#[derive(Default)]
struct Target {
    pending: Vec<u8>,
}

static TARGETS: Lazy<[Mutex<Target>; 3]> = Lazy::new(Default::default);
/// The runtime's original channels. Set once, then read without a lock.
static ORIGINALS: [OnceLock<File>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
/// The extension's end of the `ack` FIFO, kept open so that an answer
/// written before the wrapper reads it stays in the FIFO.
static ACK: OnceLock<File> = OnceLock::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);
static DROPPED_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Record type of the tee's report that a channel stopped copying.
pub const LOG_TEE_STOPPED: &str = "dash0.logTee.stopped";
/// Record type of the tee's report that it dropped copies during an invocation.
pub const LOG_TEE_DROPPED: &str = "dash0.logTee.dropped";

/// Whether the runtime's logs go through the tee. The Telemetry receiver then
/// drops `function` records, which would duplicate the tee's.
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Whether the Telemetry API can leave out `function` records because the
/// tee carries the runtime's output. Lambda starts the runtime once the
/// extension registered, so the wrapper redirects it while the extension
/// subscribes; this waits up to `limit` for that. Without the wrapper, or
/// when it does not come up in time, Telemetry keeps delivering them.
pub async fn carries_function_logs(limit: Duration) -> bool {
    if !crate::config::user::is_log_tee_enabled()
        || std::env::var("AWS_LAMBDA_EXEC_WRAPPER").is_err()
    {
        return false;
    }
    let deadline = Instant::now() + limit;
    while !is_active() {
        if Instant::now() >= deadline {
            tracing::warn!(
                "[{}] Log tee: the wrapper did not start within {} ms; function logs come from the Telemetry API",
                crate::log_prefix(),
                limit.as_millis()
            );
            return false;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    true
}

/// Creates the FIFOs and starts the readers. Call before registering with the
/// Extensions API. Does nothing when the tee is disabled or no wrapper could
/// use it, except removing a stale ready file, so the wrapper never redirects
/// to a dead tee. Marks the tee ready only once every channel is drained.
pub fn start() {
    let dir = crate::config::user::log_tee_dir();
    // /tmp survives a runtime reset, so files of an earlier extension may remain.
    let _ = std::fs::remove_file(dir.join("ready"));
    let _ = std::fs::remove_file(dir.join("runtime.pid"));
    if !crate::config::user::is_log_tee_enabled()
        || std::env::var("AWS_LAMBDA_EXEC_WRAPPER").is_err()
    {
        return;
    }
    if let Some(mb) = crate::config::user::function_memory_mb().filter(|&mb| mb < MIN_MEMORY_MB) {
        tracing::warn!(
            "[{}] DASH0_NEXT needs at least {} MB of function memory; with {} MB, logging adds to the function's duration",
            crate::log_prefix(),
            MIN_MEMORY_MB,
            mb
        );
    }
    Lazy::force(&DEFERRED_LOGS);
    let started = open_fifos(&dir).and_then(|(readers, ack)| {
        for (channel, reader) in readers {
            spawn_drain(channel, reader, store)?;
        }
        let watched = dir.clone();
        std::thread::Builder::new()
            .name("tee-originals".into())
            .spawn(move || open_originals(&watched, ack))?;
        write_atomically(&dir.join("ready"), &std::process::id().to_string())
    });
    if let Err(e) = started {
        tracing::warn!(
            "[{}] Log tee off: cannot set it up in {}: {}",
            crate::log_prefix(),
            dir.display(),
            e
        );
    }
}

/// Creates the FIFOs, and opens them read-write: the open does not wait for a
/// writer, and the reader never sees EOF when the runtime restarts.
fn open_fifos(dir: &Path) -> std::io::Result<(Vec<(Channel, File)>, File)> {
    std::fs::create_dir_all(dir)?;
    let mut files = Vec::new();
    for name in FIFOS {
        let path = dir.join(name);
        let _ = std::fs::remove_file(&path);
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        // SAFETY: c_path is a valid NUL-terminated path.
        if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        files.push(OpenOptions::new().read(true).write(true).open(&path)?);
    }
    let ack = files.pop().expect("the ack FIFO");
    Ok((Channel::ALL.into_iter().zip(files).collect(), ack))
}

fn write_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

/// Where the wrapper copied the runtime's original channels, from its
/// `runtime.pid`: "<pid> <stdout fd> <stderr fd> [<log fd>]".
struct Originals {
    pid: String,
    fds: [Option<u32>; 3],
}

fn parse_originals(text: &str) -> Option<Originals> {
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.to_string();
    let stdout = parts.next()?.parse().ok()?;
    let stderr = parts.next()?.parse().ok()?;
    let log_fd = parts.next().and_then(|v| v.parse().ok());
    let mut fds = [None; 3];
    fds[Channel::Stdout.index()] = Some(stdout);
    fds[Channel::Stderr.index()] = Some(stderr);
    fds[Channel::TelemetryLogFd.index()] = log_fd;
    Some(Originals { pid, fds })
}

/// Waits for the wrapper's PID file, then opens the runtime's original
/// channels through `/proc/<pid>/fd` and answers the wrapper on `ack`: `ok`
/// once it holds them all, so the wrapper redirects the runtime and closes
/// its copies, else `fail`, so the runtime keeps its channels.
fn open_originals(dir: &Path, ack: File) {
    let ack = ACK.get_or_init(|| ack);
    let pid_file = dir.join("runtime.pid");
    let started = Instant::now();
    let originals = loop {
        if let Some(o) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| parse_originals(&t))
        {
            break o;
        }
        // A function without the wrapper never writes it; stop polling fast.
        let pause = if started.elapsed() < Duration::from_secs(30) {
            2
        } else {
            100
        };
        std::thread::sleep(Duration::from_millis(pause));
    };
    let mut opened = Vec::new();
    for channel in Channel::ALL {
        // No log fd on runtimes without one (provided.*): nothing writes that FIFO.
        let Some(fd) = originals.fds[channel.index()] else {
            continue;
        };
        let path: PathBuf = format!("/proc/{}/fd/{fd}", originals.pid).into();
        match OpenOptions::new().write(true).open(&path) {
            Ok(file) => opened.push((channel, file)),
            Err(e) => {
                tracing::error!(
                    "[{}] Log tee off: cannot open the runtime's original {}: {}",
                    crate::log_prefix(),
                    channel.fifo(),
                    e
                );
                return answer(ack, "fail");
            }
        }
    }
    for (channel, mut file) in opened {
        let mut target = TARGETS[channel.index()].lock();
        let pending = std::mem::take(&mut target.pending);
        if let Err(e) = file.write_all(&pending) {
            forward_failed(channel, pending.len(), e);
        }
        // splice gives every write its own slot of the original pipe, and a
        // default pipe has 16: without room, a lagging reader blocks the
        // function after 16 lines.
        // SAFETY: fcntl on an fd this File owns.
        unsafe {
            let fd = file.as_raw_fd();
            if libc::fcntl(fd, libc::F_GETPIPE_SZ) < PIPE_SIZE {
                libc::fcntl(fd, libc::F_SETPIPE_SZ, PIPE_SIZE);
            }
        }
        let _ = ORIGINALS[channel.index()].set(file);
    }
    ACTIVE.store(true, Ordering::Relaxed);
    answer(ack, "ok");
}

fn answer(mut ack: &File, answer: &str) {
    if let Err(e) = ack.write_all(format!("{answer}\n").as_bytes()) {
        tracing::error!(
            "[{}] Log tee cannot answer the wrapper: {}",
            crate::log_prefix(),
            e
        );
    }
}

/// Size asked for the FIFOs and the copy pipes. While the tee is off the
/// CPU, the runtime keeps writing until this fills; 1 MiB is the default
/// limit for unprivileged processes (`/proc/sys/fs/pipe-max-size`).
const PIPE_SIZE: i32 = 1024 * 1024;
/// Below this, Lambda's CPU share is too small for the extension to parse
/// logs without slowing the function: at 128 MB, 100 lines per invocation
/// cost a short function 20–35% more time.
const MIN_MEMORY_MB: usize = 256;
/// Most bytes moved per call.
const CHUNK: usize = 256 * 1024;
/// Bytes of function logs not exported: copies the parser dropped, and
/// parsed lines the full buffer refused.
static DROPPED_COPY_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Write end of each drain thread's wake-up pipe; -1 until the thread runs.
static WAKE: [AtomicI32; 3] = [AtomicI32::new(-1), AtomicI32::new(-1), AtomicI32::new(-1)];
/// The latest barrier `settle` asked for.
static REQUESTED: AtomicU64 = AtomicU64::new(0);
/// The latest barrier each channel's parser processed.
static SETTLED: Mutex<[u64; 3]> = parking_lot::const_mutex([0; 3]);
static SETTLED_CHANGED: Condvar = Condvar::new();
/// Bytes each channel put into its copy pipe so far.
static COPIED: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// Test-only fault injection: a drain thread panics once it took this many
/// bytes out of its FIFO.
#[cfg(test)]
static PANIC_DRAIN_AT: AtomicU64 = AtomicU64::new(u64::MAX);
/// Test-only fault injection: a parser thread panics on its first copy.
#[cfg(test)]
static PANIC_PARSER: AtomicBool = AtomicBool::new(false);

/// What changes at an offset of a copy stream.
enum Mark {
    /// The invocation the following bytes belong to.
    Invocation(Option<String>),
    /// When the following bytes were copied, in µs since the epoch.
    Time(u64),
    /// This many bytes of copies were dropped here: what came before does
    /// not continue.
    Gap(usize),
}

/// The marks of each copy stream, by offset.
type Segments = Mutex<VecDeque<(u64, Mark)>>;
static SEGMENTS: [Segments; 3] = [
    parking_lot::const_mutex(VecDeque::new()),
    parking_lot::const_mutex(VecDeque::new()),
    parking_lot::const_mutex(VecDeque::new()),
];

/// Bytes each parser consumed, and the barrier waiting for it to reach a
/// copied offset.
struct Progress {
    parsed: u64,
    pending: Option<(u64, u64)>,
}
static PROGRESS: [Mutex<Progress>; 3] = [
    parking_lot::const_mutex(Progress {
        parsed: 0,
        pending: None,
    }),
    parking_lot::const_mutex(Progress {
        parsed: 0,
        pending: None,
    }),
    parking_lot::const_mutex(Progress {
        parsed: 0,
        pending: None,
    }),
];

/// How long an invocation's end waits for the tee to store its last lines.
/// Settling takes well under a millisecond unless the runtime is flooding.
const SETTLE_LIMIT: Duration = Duration::from_millis(100);

/// Before anything exports an invocation's end (the runtime's `/next`, an
/// error, shutdown): waits until the tee stored what the runtime wrote, then
/// reports what it lost. Does nothing while the tee is off.
pub async fn settle_and_report() {
    if !is_active() {
        return;
    }
    if !settle_bounded().await {
        tracing::warn!(
            "[{}] Log tee did not settle within {} ms; the last lines may be missing from the invocation's export",
            crate::log_prefix(),
            SETTLE_LIMIT.as_millis()
        );
    }
    report_losses();
}

/// Settles, at most twice `SETTLE_LIMIT` in all: the blocking pool may have
/// no free thread to run `settle` on, and the runtime may wait meanwhile.
async fn settle_bounded() -> bool {
    // Publish the target even if the blocking pool cannot start the waiter.
    let barrier = request_barrier();
    let settle = tokio::task::spawn_blocking(move || {
        wait_for_barrier(barrier, Instant::now() + SETTLE_LIMIT)
    });
    matches!(
        tokio::time::timeout(2 * SETTLE_LIMIT, settle).await,
        Ok(Ok(true))
    )
}

/// Capture the outstanding parser work before taking the final log batch.
/// Reuse the original target so a background writer cannot extend the wait.
pub struct PendingLogs {
    barrier: u64,
    deadline: Instant,
}

impl PendingLogs {
    pub fn capture() -> Option<Self> {
        if !is_active() {
            return None;
        }
        let barrier = REQUESTED.load(Ordering::SeqCst);
        SETTLED.lock().iter().any(|&s| s < barrier).then(|| Self {
            barrier,
            deadline: Instant::now() + Duration::from_secs(1),
        })
    }

    pub async fn finish(self) {
        let deadline = self.deadline;
        if SETTLED.lock().iter().any(|&s| s < self.barrier) {
            let wait =
                tokio::task::spawn_blocking(move || wait_for_barrier(self.barrier, deadline));
            if !matches!(
                tokio::time::timeout_at(deadline.into(), wait).await,
                Ok(Ok(true))
            ) {
                tracing::warn!("[{}] Log tee still behind at final export; remaining lines may arrive in a later invocation", crate::log_prefix());
            }
        }
        report_losses();
    }
}

#[cfg(test)]
fn settle(limit: Duration) -> bool {
    wait_for_barrier(request_barrier(), Instant::now() + limit)
}

fn request_barrier() -> u64 {
    let barrier = REQUESTED.fetch_add(1, Ordering::SeqCst) + 1;
    for wake in &WAKE {
        let fd = wake.load(Ordering::SeqCst);
        if fd >= 0 {
            // SAFETY: fd is the write end of a pipe this module never closes.
            unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
        }
    }
    barrier
}

fn wait_for_barrier(barrier: u64, deadline: Instant) -> bool {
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

/// When each channel stopped copying, in µs since the epoch; 0 while it copies.
static STOPPED_AT: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
/// Whether each channel's stop was reported to Dash0.
static STOP_REPORTED: [AtomicBool; 3] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];
/// `DROPPED_COPY_BYTES` as of the last report.
static REPORTED_DROPS: AtomicUsize = AtomicUsize::new(0);

/// Stores what the tee lost since the last call as logs of the invocation
/// that just ended, so Dash0 shows it with that invocation: an ERROR for
/// each channel that stopped copying, once per execution environment, and a
/// WARN with the bytes of copies dropped. The runtime proxy calls this at
/// every runtime `/next`. Before the first invocation there is nothing to
/// attach them to, so they wait for the next call.
pub fn report_losses() {
    let Some(id) = crate::state::invocation_data::get_current_invocation_id() else {
        return;
    };
    let log = |micros: u64, r#type: &str, record: serde_json::Value| TelemetryLog {
        r#type: r#type.to_string(),
        record,
        ..function_log("", Some(micros), Some(id.clone()))
    };
    let mut records = Vec::new();
    for channel in Channel::ALL {
        let at = STOPPED_AT[channel.index()].load(Ordering::SeqCst);
        if at != 0 && !STOP_REPORTED[channel.index()].swap(true, Ordering::SeqCst) {
            let record = serde_json::json!({ "channel": channel.name() });
            records.push(log(at, LOG_TEE_STOPPED, record));
        }
    }
    let dropped = DROPPED_COPY_BYTES.load(Ordering::Relaxed);
    let new = dropped.saturating_sub(REPORTED_DROPS.fetch_max(dropped, Ordering::Relaxed));
    if new > 0 {
        let record = serde_json::json!({ "droppedBytes": new });
        records.push(log(micros_now(), LOG_TEE_DROPPED, record));
    }
    if records.is_empty() {
        return;
    }
    // Not admitted against the buffer: a few hundred bytes, and the only
    // trace in Dash0 of what is missing.
    crate::state::invocation_entry::store_telemetry_logs(records);
    crate::otlp::flusher::stored();
}

fn mark_settled(channel: Channel, barrier: u64) {
    let mut settled = SETTLED.lock();
    let slot = &mut settled[channel.index()];
    *slot = (*slot).max(barrier);
    SETTLED_CHANGED.notify_all();
}

/// Creates one channel's copy and wake-up pipes and starts its drain and
/// parser threads. Returns an error, and starts nothing that reads the FIFO,
/// unless all of them came up.
fn spawn_drain(
    channel: Channel,
    reader: File,
    store: fn(Vec<TelemetryLog>),
) -> std::io::Result<()> {
    let copy = copy_pipe()?;
    let wake = wake_pipe()?;
    std::thread::Builder::new()
        .name(format!("tee-parse-{}", channel.fifo()))
        .spawn(move || parse_copies(channel, copy[0], store))?;
    std::thread::Builder::new()
        .name(format!("tee-drain-{}", channel.fifo()))
        .spawn(move || drain(channel, reader, copy[1], wake[0]))?;
    WAKE[channel.index()].store(wake[1], Ordering::SeqCst);
    Ok(())
}

/// Reads one FIFO until the extension exits. Never stops while it can read.
///
/// This thread only moves bytes: once the original channel is open, `tee(2)`
/// puts a copy into the parser's pipe and `splice(2)` moves the bytes to the
/// original, both inside the kernel. It takes no lock and allocates nothing
/// on that path. When the parser's pipe is full the copy is dropped and
/// counted, never the forwarded bytes. Where the kernel refuses `splice`, or
/// before the original is open, it reads and writes instead. After any other
/// error it only forwards, with blocking reads and writes.
///
/// It waits on the FIFO and on a wake-up pipe. A wake-up from `settle` makes
/// it note how many bytes the FIFO holds, and once it moved them, tell the
/// parser which copied offset settles.
///
/// A panic falls back the same way as an error. `reader` stays owned here,
/// outside the unwinding, so the FIFO stays open for `forward_forever`.
fn drain(channel: Channel, reader: File, copy: i32, wake: i32) {
    let fifo = reader.as_raw_fd();
    // SAFETY: the reader's fd stays open for the life of this thread.
    let size = unsafe {
        let flags = libc::fcntl(fifo, libc::F_GETFL);
        libc::fcntl(fifo, libc::F_SETFL, flags | libc::O_NONBLOCK);
        libc::fcntl(fifo, libc::F_SETPIPE_SZ, PIPE_SIZE)
    };
    log_later(
        tracing::Level::INFO,
        format!(
            "[{}] Log tee {} buffers {} bytes",
            crate::log_prefix(),
            channel.fifo(),
            size
        ),
    );
    let mut tee = Tee {
        channel,
        fifo,
        copy,
        buf: vec![0u8; CHUNK],
        zero_copy: true,
        seq: u64::MAX,
        copied_at: 0,
        consumed: 0,
        asked: 0,
        settle_at: None,
    };
    let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tee.run(wake)))
        .unwrap_or_else(|panic| panicked("drain", panic));
    drain_stopped(channel, e);
    tee.forward_forever();
}

/// The drain thread's state for one FIFO.
struct Tee {
    channel: Channel,
    fifo: i32,
    /// Non-blocking write end of the parser's copy pipe.
    copy: i32,
    buf: Vec<u8>,
    zero_copy: bool,
    /// The invocation sequence number the copies were last tagged with.
    seq: u64,
    /// When the copies were last timed, in µs since the epoch.
    copied_at: u64,
    /// Bytes taken out of the FIFO so far.
    consumed: u64,
    /// The latest barrier `settle` asked for that this thread has seen.
    asked: u64,
    /// The barrier to settle, once `consumed` reaches the offset.
    settle_at: Option<(u64, u64)>,
}

impl Tee {
    /// Moves bytes until an error it cannot recover from.
    fn run(&mut self, wake: i32) -> std::io::Error {
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: self.fifo,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake,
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
                return e;
            }
            if fds[1].revents != 0 {
                let mut sink = [0u8; 64];
                // SAFETY: wake is a non-blocking pipe read end; sink is writable.
                while unsafe { libc::read(wake, sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
            }
            loop {
                self.note_settle_request();
                let more = match self.step() {
                    Ok(more) => more,
                    Err(e) => return e,
                };
                if let Some((barrier, at)) = self.settle_at {
                    if self.consumed >= at {
                        request_settle(self.channel, barrier);
                        self.settle_at = None;
                    }
                }
                if !more {
                    break;
                }
            }
        }
    }

    /// A barrier `settle` asked for covers the bytes in the FIFO now, not
    /// those written later: with a writer that never pauses, the FIFO is
    /// never empty.
    fn note_settle_request(&mut self) {
        let requested = REQUESTED.load(Ordering::SeqCst);
        if requested > self.asked {
            self.asked = requested;
            self.settle_at = Some((requested, self.consumed + fifo_len(self.fifo) as u64));
        }
    }

    /// Moves one chunk. Returns false once the FIFO is empty.
    fn step(&mut self) -> std::io::Result<bool> {
        #[cfg(test)]
        if self.consumed >= PANIC_DRAIN_AT.load(Ordering::SeqCst) {
            panic!("injected drain panic");
        }
        self.note_marks();
        match ORIGINALS[self.channel.index()].get() {
            Some(original) if self.zero_copy => self.tee_and_splice(original.as_raw_fd()),
            _ => self.read_and_copy(),
        }
    }

    /// Records where the copies of a new invocation start, and when the
    /// next bytes were copied (to the millisecond).
    fn note_marks(&mut self) {
        let seq = crate::state::invocation_data::CURRENT_INVOCATION_SEQ.load(Ordering::SeqCst);
        let now = micros_now();
        let new_invocation = seq != self.seq;
        let new_time = now >= self.copied_at + 1000;
        if !new_invocation && !new_time {
            return;
        }
        let id = new_invocation.then(crate::state::invocation_data::get_current_invocation_id);
        let at = COPIED[self.channel.index()].load(Ordering::SeqCst);
        let mut segments = SEGMENTS[self.channel.index()].lock();
        if let Some(id) = id {
            self.seq = seq;
            segments.push_back((at, Mark::Invocation(id)));
        }
        if new_time {
            self.copied_at = now;
            segments.push_back((at, Mark::Time(now)));
        }
    }

    /// Counts copies that were dropped, and marks the gap they leave.
    fn dropped(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        dropped_copy(bytes);
        let at = COPIED[self.channel.index()].load(Ordering::SeqCst);
        let mut segments = SEGMENTS[self.channel.index()].lock();
        match segments.back_mut() {
            Some((last, Mark::Gap(gap))) if *last == at => *gap += bytes,
            _ => segments.push_back((at, Mark::Gap(bytes))),
        }
    }

    fn tee_and_splice(&mut self, original: i32) -> std::io::Result<bool> {
        // tee's EAGAIN means an empty FIFO or a full copy pipe. Only this
        // thread reads the FIFO, so bytes seen here are still there for tee,
        // and an EAGAIN below can only mean the copy pipe is full.
        if fifo_len(self.fifo) == 0 {
            return Ok(false);
        }
        // SAFETY: both fds are pipes this module holds open.
        let teed = unsafe { libc::tee(self.fifo, self.copy, CHUNK, libc::SPLICE_F_NONBLOCK) };
        let copied = match teed {
            0 => return Ok(false),
            n if n > 0 => {
                COPIED[self.channel.index()].fetch_add(n as u64, Ordering::SeqCst);
                n as usize
            }
            _ => match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => return Ok(true),
                // The parser's pipe is full: forward without a copy.
                Some(libc::EAGAIN) => 0,
                _ => {
                    self.fall_back("tee");
                    return Ok(true);
                }
            },
        };
        // Forward exactly what was copied, or one chunk without a copy.
        let limit = if copied == 0 { CHUNK } else { copied };
        let mut moved = 0;
        while moved < limit {
            // SAFETY: fifo is a pipe; original is the runtime's open channel.
            let n = unsafe {
                libc::splice(
                    self.fifo,
                    std::ptr::null_mut(),
                    original,
                    std::ptr::null_mut(),
                    limit - moved,
                    libc::SPLICE_F_MOVE,
                )
            };
            if n > 0 {
                moved += n as usize;
                self.consumed += n as u64;
                continue;
            }
            if n == 0 {
                break;
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) if copied == 0 => {
                    if moved == 0 {
                        wait_writable(original)?;
                    }
                    break;
                }
                // The FIFO is non-blocking, which makes splice non-blocking
                // too: the original is full for now, so wait for room.
                Some(libc::EAGAIN) => wait_writable(original)?,
                _ => {
                    // The rest is copied already; forward it by hand.
                    self.fall_back("splice");
                    self.forward_without_copy(copied.saturating_sub(moved))?;
                    break;
                }
            }
        }
        if copied == 0 {
            self.dropped(moved);
        }
        Ok(true)
    }

    fn fall_back(&mut self, call: &str) {
        let e = std::io::Error::last_os_error();
        self.zero_copy = false;
        log_later(
            tracing::Level::INFO,
            format!(
                "[{}] Log tee {}: {} unsupported, reading and writing instead: {}",
                crate::log_prefix(),
                self.channel.fifo(),
                call,
                e
            ),
        );
    }

    /// Forwards exactly `len` bytes whose copy was already made.
    fn forward_without_copy(&mut self, mut len: usize) -> std::io::Result<()> {
        while len > 0 {
            let n = self.read(len)?;
            if n == 0 {
                break;
            }
            forward(self.channel, &self.buf[..n]);
            len -= n;
        }
        Ok(())
    }

    /// Reads a chunk, forwards it and copies it. Returns false once the FIFO
    /// is empty.
    fn read_and_copy(&mut self) -> std::io::Result<bool> {
        let n = self.read(CHUNK)?;
        if n == 0 {
            return Ok(false);
        }
        forward(self.channel, &self.buf[..n]);
        let mut written = 0;
        while written < n {
            // SAFETY: copy is a non-blocking pipe write end; the range is in buf.
            let w = unsafe {
                libc::write(self.copy, self.buf[written..n].as_ptr().cast(), n - written)
            };
            if w > 0 {
                written += w as usize;
            } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
        }
        COPIED[self.channel.index()].fetch_add(written as u64, Ordering::SeqCst);
        self.dropped(n - written);
        Ok(true)
    }

    /// Reads at most `limit` bytes into buf; 0 when the FIFO is empty.
    fn read(&mut self, limit: usize) -> std::io::Result<usize> {
        let len = self.buf.len().min(limit);
        loop {
            // SAFETY: fifo is open; buf has room for len bytes.
            let n = unsafe { libc::read(self.fifo, self.buf.as_mut_ptr().cast(), len) };
            if n >= 0 {
                self.consumed += n as u64;
                return Ok(n as usize);
            }
            let e = std::io::Error::last_os_error();
            match e.kind() {
                std::io::ErrorKind::WouldBlock => return Ok(0),
                std::io::ErrorKind::Interrupted => continue,
                _ => return Err(e),
            }
        }
    }

    /// The last resort after an error: keep the runtime's writes flowing to
    /// the original channel, without copies, with blocking reads.
    fn forward_forever(&mut self) -> ! {
        // SAFETY: fcntl on the FIFO this thread reads.
        unsafe {
            let flags = libc::fcntl(self.fifo, libc::F_GETFL);
            libc::fcntl(self.fifo, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
        loop {
            // SAFETY: fifo is open; buf is writable.
            let n = unsafe { libc::read(self.fifo, self.buf.as_mut_ptr().cast(), self.buf.len()) };
            if n > 0 {
                forward(self.channel, &self.buf[..n as usize]);
            } else if n == 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn micros_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

fn wait_writable(fd: i32) -> std::io::Result<()> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        // SAFETY: pfd is one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, -1) } >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn fifo_len(fd: i32) -> libc::c_int {
    let mut len: libc::c_int = 0;
    // SAFETY: FIONREAD writes one int.
    unsafe { libc::ioctl(fd, libc::FIONREAD, &mut len) };
    len
}

fn dropped_copy(bytes: usize) {
    if DROPPED_COPY_BYTES.fetch_add(bytes, Ordering::Relaxed) == 0 {
        log_later(
            tracing::Level::WARN,
            format!(
                "[{}] Log tee is behind; dropping copies of function logs (they still reach CloudWatch)",
                crate::log_prefix()
            ),
        );
    }
}

/// The bytes the barrier covers are out of the FIFO: it settles once the
/// parser consumed every byte copied so far.
fn request_settle(channel: Channel, barrier: u64) {
    let target = COPIED[channel.index()].load(Ordering::SeqCst);
    let mut progress = PROGRESS[channel.index()].lock();
    if progress.parsed >= target {
        mark_settled(channel, barrier);
    } else {
        let earlier = progress.pending.map_or(0, |(b, _)| b);
        progress.pending = Some((barrier.max(earlier), target));
    }
}

/// The parser's pipe: blocking read end, non-blocking write end.
fn copy_pipe() -> std::io::Result<[i32; 2]> {
    let mut fds = [-1; 2];
    // SAFETY: fds has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fds[1] was just created.
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
        libc::fcntl(fds[1], libc::F_SETPIPE_SZ, PIPE_SIZE);
    }
    Ok(fds)
}

/// Parses the copies of one channel at a lower priority than the drain
/// thread and the rest of the extension, so it yields when the CPU is
/// scarce. Copies it cannot keep up with are dropped by the drain thread.
fn parse_copies(channel: Channel, copies: i32, store: fn(Vec<TelemetryLog>)) {
    // SAFETY: setpriority on this thread's own id.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS as _, tid, 10);
    }
    let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parse(channel, copies, store)
    }))
    .unwrap_or_else(|panic| panicked("parser", panic));
    drain_stopped(channel, e);
    discard_copies(channel, copies);
}

/// Parses copies until the copy pipe fails.
fn parse(channel: Channel, copies: i32, store: fn(Vec<TelemetryLog>)) -> std::io::Error {
    let index = channel.index();
    let mut parser = Parser::default();
    let mut buf = vec![0u8; CHUNK];
    let mut offset = 0u64;
    let mut invocation_id = None;
    loop {
        // SAFETY: copies is a blocking pipe read end; buf is writable.
        let n = unsafe { libc::read(copies, buf.as_mut_ptr().cast(), buf.len()) };
        if n == 0 {
            return std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "copy pipe closed");
        }
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return e;
        }
        #[cfg(test)]
        if PANIC_PARSER.load(Ordering::SeqCst) {
            panic!("injected parser panic");
        }
        let n = n as usize;
        let mut start = 0;
        while start < n {
            let mut end = n;
            let mut records = Vec::new();
            {
                let mut segments = SEGMENTS[index].lock();
                while let Some(&(at, _)) = segments.front() {
                    if at > offset + start as u64 {
                        end = end.min((at - offset) as usize);
                        break;
                    }
                    match segments.pop_front().map(|(_, mark)| mark) {
                        Some(Mark::Invocation(id)) => invocation_id = id,
                        Some(Mark::Time(micros)) => parser.copied_at = micros,
                        Some(Mark::Gap(dropped)) => {
                            records.extend(parser.gap(channel, dropped, &invocation_id))
                        }
                        None => {}
                    }
                }
            }
            push_in_pieces(
                &mut parser,
                channel,
                &buf[start..end],
                &invocation_id,
                records,
                store,
            );
            start = end;
        }
        offset += n as u64;
        let mut progress = PROGRESS[index].lock();
        progress.parsed = offset;
        if let Some((barrier, target)) = progress.pending {
            if offset >= target {
                mark_settled(channel, barrier);
                progress.pending = None;
            }
        }
    }
}

/// Bytes parsed per batch of records. A read of empty lines turns each byte
/// into a record of a few hundred bytes, so a whole read at once would
/// allocate far more than the buffer admits before `store` could refuse it.
const PIECE: usize = 4 * 1024;

/// Parses `bytes` and stores their records, `PIECE` bytes at a time, after
/// `records` parsed before them.
fn push_in_pieces(
    parser: &mut Parser,
    channel: Channel,
    bytes: &[u8],
    invocation_id: &Option<String>,
    mut records: Vec<TelemetryLog>,
    store: fn(Vec<TelemetryLog>),
) {
    for piece in bytes.chunks(PIECE) {
        records.extend(parser.push(channel, piece, invocation_id.clone()));
        store(std::mem::take(&mut records));
    }
    store(records);
}

fn wake_pipe() -> std::io::Result<[i32; 2]> {
    let mut fds = [-1; 2];
    // SAFETY: fds has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(fds)
}

/// Once a parser stopped, reads and drops the copies, and the marks the drain
/// thread keeps adding for them, so neither piles up. The drain thread keeps
/// teeing as before; settle no longer waits for this channel.
fn discard_copies(channel: Channel, copies: i32) {
    let mut buf = [0u8; 64 * 1024];
    loop {
        // SAFETY: copies is a blocking pipe read end; buf is writable.
        let n = unsafe { libc::read(copies, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            SEGMENTS[channel.index()].lock().clear();
        } else if n == 0
            || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
        {
            return;
        }
    }
}

/// A panic in a tee thread, as the error its fallback reports.
fn panicked(thread: &str, panic: Box<dyn std::any::Any + Send>) -> std::io::Error {
    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    std::io::Error::other(format!("the {thread} thread panicked: {message}"))
}

/// A channel nobody parses can never settle; settle must not wait for it.
/// `report_losses` tells Dash0 at the end of the invocation.
fn drain_stopped(channel: Channel, e: std::io::Error) {
    let _ = STOPPED_AT[channel.index()].compare_exchange(
        0,
        micros_now().max(1),
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    log_later(
        tracing::Level::ERROR,
        format!(
            "[{}] Log tee stopped copying {}: {}",
            crate::log_prefix(),
            channel.fifo(),
            e
        ),
    );
    mark_settled(channel, u64::MAX);
}

/// The extension's own log lines from the drain threads, which a thread of
/// their own writes: writing to the extension's stdout can block, and a
/// blocked drain thread blocks the runtime. When it falls behind, lines are
/// dropped.
static DEFERRED_LOGS: Lazy<std::sync::mpsc::SyncSender<(tracing::Level, String)>> =
    Lazy::new(|| {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<(tracing::Level, String)>(64);
        let _ = std::thread::Builder::new()
            .name("tee-log".into())
            .spawn(move || {
                for (level, message) in receiver {
                    match level {
                        tracing::Level::ERROR => tracing::error!("{message}"),
                        tracing::Level::WARN => tracing::warn!("{message}"),
                        _ => tracing::info!("{message}"),
                    }
                }
            });
        sender
    });

/// Logs from a drain thread without ever waiting on the extension's stdout.
fn log_later(level: tracing::Level, message: String) {
    let _ = DEFERRED_LOGS.try_send((level, message));
}

fn forward(channel: Channel, bytes: &[u8]) {
    let write = |mut file: &File| {
        if let Err(e) = file.write_all(bytes) {
            forward_failed(channel, bytes.len(), e);
        }
    };
    if let Some(file) = ORIGINALS[channel.index()].get() {
        return write(file);
    }
    let mut target = TARGETS[channel.index()].lock();
    if let Some(file) = ORIGINALS[channel.index()].get() {
        return write(file);
    }
    if target.pending.len() + bytes.len() <= MAX_PENDING {
        target.pending.extend_from_slice(bytes);
    } else if DROPPED_BYTES.fetch_add(bytes.len(), Ordering::Relaxed) == 0 {
        log_later(
            tracing::Level::ERROR,
            format!(
                "[{}] Log tee dropped runtime output: the original {} is not open",
                crate::log_prefix(),
                channel.fifo()
            ),
        );
    }
}

fn forward_failed(channel: Channel, bytes: usize, e: std::io::Error) {
    if DROPPED_BYTES.fetch_add(bytes, Ordering::Relaxed) == 0 {
        log_later(
            tracing::Level::ERROR,
            format!(
                "[{}] Log tee cannot forward to the original {}: {}",
                crate::log_prefix(),
                channel.fifo(),
                e
            ),
        );
    }
}

fn store(records: Vec<TelemetryLog>) {
    if records.is_empty() {
        return;
    }
    // Admitted at the size the buffer accounts for them, which counts every
    // record's overhead: a read of empty lines is mostly overhead.
    let bytes: usize = records
        .iter()
        .map(crate::state::invocation_entry::telemetry_log_size)
        .sum();
    if !crate::otlp::flusher::admit(bytes, "function logs") {
        // Lost like dropped copies, so `report_losses` tells Dash0.
        let text: usize = records
            .iter()
            .map(|r| r.record.as_str().map_or(0, str::len))
            .sum();
        DROPPED_COPY_BYTES.fetch_add(text, Ordering::Relaxed);
        return;
    }
    crate::state::invocation_entry::store_telemetry_logs(records);
    crate::otlp::flusher::stored();
}

/// Turns the bytes of one channel into `function` records: frames on the
/// log FD, lines on stdout and stderr (reads split lines, as on Lambda).
/// Each push scans only bytes it has not scanned before.
#[derive(Default)]
struct Parser {
    partial: Vec<u8>,
    /// Bytes of `partial` already searched for a newline.
    scanned: usize,
    /// When the tee copied the bytes pushed next, in µs since the epoch; the
    /// time of stdout and stderr lines. 0 for now.
    copied_at: u64,
    /// Bytes still to drop of a frame cut at `MAX_LINE`.
    skip: usize,
}

impl Parser {
    /// `dropped` bytes of copies were dropped: the bytes held so far do not
    /// continue with the next ones. A held line is stored as it is; part of a
    /// frame is dropped. Inside the skipped rest of a cut frame, the dropped
    /// bytes count towards the skip, so the bytes after them are still
    /// skipped up to the frame's end.
    fn gap(
        &mut self,
        channel: Channel,
        dropped: usize,
        invocation_id: &Option<String>,
    ) -> Vec<TelemetryLog> {
        let mut records = Vec::new();
        if !matches!(channel, Channel::TelemetryLogFd) && !self.partial.is_empty() {
            let line = self.partial.strip_suffix(b"\r").unwrap_or(&self.partial);
            records.push(capped_log(
                line,
                self.line_time(),
                None,
                invocation_id.clone(),
            ));
        }
        self.partial.clear();
        self.scanned = 0;
        // Past the frame's end, the next bytes may start anywhere: resync.
        self.skip = self.skip.saturating_sub(dropped);
        records
    }

    fn line_time(&self) -> Option<u64> {
        (self.copied_at > 0).then_some(self.copied_at)
    }

    fn push(
        &mut self,
        channel: Channel,
        bytes: &[u8],
        invocation_id: Option<String>,
    ) -> Vec<TelemetryLog> {
        self.partial.extend_from_slice(bytes);
        let mut records = Vec::new();
        let line_time = self.line_time();
        let mut record = |bytes: &[u8], micros: Option<u64>, original_len: Option<usize>| {
            records.push(capped_log(
                bytes,
                micros,
                original_len,
                invocation_id.clone(),
            ));
        };
        let mut start = 0;
        match channel {
            Channel::TelemetryLogFd => loop {
                if self.skip > 0 {
                    let skipped = self.skip.min(self.partial.len() - start);
                    self.skip -= skipped;
                    start += skipped;
                    if self.skip > 0 {
                        break;
                    }
                }
                let rest = &self.partial[start..];
                if rest.len() < 2 {
                    if rest.first().is_some_and(|&b| b != FRAME_MAGIC[0]) {
                        record(rest, line_time, None);
                        start += 1;
                    }
                    break;
                }
                if rest[..2] == FRAME_MAGIC {
                    if rest.len() < FRAME_HEADER {
                        break;
                    }
                    let frame_type = u32::from_be_bytes(rest[..4].try_into().unwrap());
                    let len = u32::from_be_bytes(rest[4..8].try_into().unwrap()) as usize;
                    let micros = u64::from_be_bytes(rest[8..16].try_into().unwrap());
                    if len <= MAX_LINE {
                        if rest.len() < FRAME_HEADER + len {
                            break;
                        }
                        let body = &rest[FRAME_HEADER..FRAME_HEADER + len];
                        record(body.strip_suffix(b"\n").unwrap_or(body), Some(micros), None);
                        start += FRAME_HEADER + len;
                        continue;
                    }
                    if trusted_header(frame_type, micros) {
                        // One byte past MAX_LINE shows whether the cut splits a character.
                        if rest.len() <= FRAME_HEADER + MAX_LINE {
                            break;
                        }
                        let body = &rest[FRAME_HEADER..=FRAME_HEADER + MAX_LINE];
                        let cut = char_boundary(body, MAX_LINE);
                        record(&body[..cut], Some(micros), Some(len));
                        let held = rest.len().min(FRAME_HEADER + len);
                        self.skip = FRAME_HEADER + len - held;
                        start += held;
                        continue;
                    }
                }
                // Not a frame: text, or the rest of a frame whose start was
                // dropped. Kept as text up to where the next frame may start.
                let end = match rest[1..].windows(2).position(|w| w == FRAME_MAGIC) {
                    Some(i) => i + 1,
                    None if rest.last() == Some(&FRAME_MAGIC[0]) => rest.len() - 1,
                    None => rest.len(),
                };
                let mut text = &rest[..end];
                while !text.is_empty() {
                    let cut = char_boundary(text, MAX_LINE);
                    record(&text[..cut], line_time, None);
                    text = &text[cut..];
                }
                start += end;
            },
            Channel::Stdout | Channel::Stderr => {
                let mut from = self.scanned;
                while let Some(i) = self.partial[from..].iter().position(|&b| b == b'\n') {
                    let mut line = &self.partial[start..from + i];
                    line = line.strip_suffix(b"\r").unwrap_or(line);
                    // The newline can come in the read that took the line past
                    // MAX_LINE: cut it as a run without a newline would be.
                    while line.len() > MAX_LINE {
                        let cut = char_boundary(line, MAX_LINE);
                        record(&line[..cut], line_time, None);
                        line = &line[cut..];
                    }
                    record(line, line_time, None);
                    start = from + i + 1;
                    from = start;
                }
                while self.partial.len() - start >= MAX_LINE {
                    let cut = char_boundary(&self.partial[start..], MAX_LINE);
                    record(&self.partial[start..start + cut], line_time, None);
                    start += cut;
                }
            }
        }
        self.partial.drain(..start);
        self.scanned = self.partial.len();
        records
    }
}

/// Whether a frame header is real, so its length can be trusted even past
/// `MAX_LINE`: a log frame type (format in the low two bits, level above
/// them), and a timestamp close to now. A length read from the middle of a
/// frame, after a dropped copy, fails this.
fn trusted_header(frame_type: u32, micros: u64) -> bool {
    let kind = frame_type & 0xffff;
    let now = chrono::Utc::now().timestamp_micros() as u64;
    kind <= 0x1f && kind & 0b11 >= 2 && micros.abs_diff(now) <= MAX_CLOCK_SKEW_MICROS
}

/// Where to cut `bytes` into at most `max` bytes without splitting a UTF-8
/// character: before the last character that starts at or below `max`.
fn char_boundary(bytes: &[u8], max: usize) -> usize {
    if bytes.len() <= max {
        return bytes.len();
    }
    (max.saturating_sub(3)..=max)
        .rev()
        .find(|&i| i > 0 && bytes[i] & 0xc0 != 0x80)
        .unwrap_or(max)
}

/// A `function` record of `bytes`, at most `MAX_LINE` bytes once decoded:
/// bytes that are not UTF-8 decode to 3-byte replacement characters, so the
/// text is cut again after decoding. A cut record carries the length of what
/// it was cut from, `original_len` or else `bytes`.
fn capped_log(
    bytes: &[u8],
    micros: Option<u64>,
    original_len: Option<usize>,
    invocation_id: Option<String>,
) -> TelemetryLog {
    let mut text = String::from_utf8_lossy(bytes);
    let mut original_len = original_len;
    if text.len() > MAX_LINE {
        let cut = char_boundary(text.as_bytes(), MAX_LINE);
        text.to_mut().truncate(cut);
        original_len = original_len.or(Some(bytes.len()));
    }
    let mut log = function_log(&text, micros, invocation_id);
    if let Some(len) = original_len {
        log.custom_attributes.push((
            crate::otlp::attributes::DASH0_FAAS_LOG_ORIGINAL_BYTES.to_string(),
            len.to_string(),
        ));
    }
    log
}

fn function_log(text: &str, micros: Option<u64>, invocation_id: Option<String>) -> TelemetryLog {
    let time = micros
        .and_then(|us| chrono::DateTime::from_timestamp_micros(us as i64))
        .unwrap_or_else(chrono::Utc::now);
    TelemetryLog {
        time: time.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        r#type: "function".to_string(),
        record: serde_json::Value::String(text.to_string()),
        invocation_id,
        trace_id: None,
        span_id: None,
        custom_attributes: Vec::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
        let mut records = parser.push(Channel::TelemetryLogFd, a, None);
        records.extend(parser.push(Channel::TelemetryLogFd, b, None));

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
        let mut records = parser.push(Channel::Stdout, b"rust stderr ", None);
        records.extend(parser.push(Channel::Stdout, b"0\nnext\r\nhalf", None));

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
        spawn_tee(&dir, slow_store);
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
    fn a_long_run_without_newline_is_cut_into_capped_records_instead_of_held() {
        // Arrange: 4 MiB of progress-bar output (carriage returns, no newline),
        // written in 64 KiB reads.
        let output = b"progress 42%\r".repeat(4 * MAX_LINE / 13 + 1);
        let mut parser = Parser::default();

        // Act
        let records: Vec<_> = output
            .chunks(64 * 1024)
            .flat_map(|read| parser.push(Channel::Stdout, read, None))
            .collect();

        // Assert: four full records; only the remainder waits for more bytes.
        assert_eq!(records.len(), output.len() / MAX_LINE);
        assert!(records
            .iter()
            .all(|r| r.record.as_str().unwrap().len() == MAX_LINE));
        assert_eq!(parser.partial.len(), output.len() % MAX_LINE);
    }

    #[test]
    fn lines_belong_to_the_invocation_that_was_running_when_they_were_read() {
        // Arrange: a line split across two reads in different invocations.
        let mut parser = Parser::default();

        // Act
        let first = parser.push(Channel::Stdout, b"a\nb", Some("req-1".into()));
        let second = parser.push(Channel::Stdout, b"c\n", Some("req-2".into()));

        // Assert: a line goes to the invocation whose read completed it.
        assert_eq!(first[0].invocation_id.as_deref(), Some("req-1"));
        assert_eq!(texts(&second), vec!["bc"]);
        assert_eq!(second[0].invocation_id.as_deref(), Some("req-2"));
    }

    #[test]
    fn a_frame_with_an_impossible_length_is_kept_as_text_instead_of_awaited() {
        // Arrange: valid magic, but a 4 GiB length.
        let mut bytes = 0xa55a_0003u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        bytes.extend_from_slice(&0u64.to_be_bytes());
        bytes.extend_from_slice(b"rest");
        let mut parser = Parser::default();

        // Act
        let records = parser.push(Channel::TelemetryLogFd, &bytes, None);

        // Assert
        assert_eq!(records.len(), 1);
        assert!(texts(&records)[0].ends_with("rest"));
        assert!(parser.partial.is_empty());
    }

    fn now_micros() -> u64 {
        chrono::Utc::now().timestamp_micros() as u64
    }

    #[test]
    fn a_frame_over_1_mib_keeps_its_first_mib_and_timestamp_and_skips_the_rest() {
        // Arrange: a 3 MiB frame, then a short one, read 256 KiB at a time.
        // "¥Z" is c2 a5 5a: the body holds the frame magic, and 1 MiB falls
        // inside a character.
        let micros = now_micros();
        let body = format!("{}\n", "¥Z".repeat(MAX_LINE));
        let mut bytes = frame(0xa55a_0017, micros, &body);
        bytes.extend(frame(0xa55a_0003, micros + 1, "after\n"));
        let mut parser = Parser::default();
        let mut most_held = 0;

        // Act
        let mut records = Vec::new();
        for read in bytes.chunks(256 * 1024) {
            records.extend(parser.push(Channel::TelemetryLogFd, read, None));
            most_held = most_held.max(parser.partial.len());
        }

        // Assert
        assert_eq!(records.len(), 2);
        let kept = records[0].record.as_str().unwrap();
        assert!(body.starts_with(kept));
        assert!(kept.len() > MAX_LINE - 3 && kept.len() <= MAX_LINE);
        assert_eq!(
            chrono::DateTime::parse_from_rfc3339(&records[0].time)
                .unwrap()
                .timestamp_micros() as u64,
            micros
        );
        assert_eq!(
            records[0].custom_attributes,
            vec![(
                crate::otlp::attributes::DASH0_FAAS_LOG_ORIGINAL_BYTES.to_string(),
                body.len().to_string()
            )]
        );
        assert_eq!(texts(&records[1..]), vec!["after"]);
        assert!(most_held <= FRAME_HEADER + MAX_LINE + 256 * 1024);
    }

    #[test]
    fn a_stdout_line_whose_newline_comes_past_1_mib_is_cut_into_records_of_at_most_1_mib() {
        // Arrange: a line of 1 MiB + 10 bytes, its newline in the read that
        // crosses 1 MiB.
        let mut parser = Parser::default();
        let head = vec![b'a'; MAX_LINE - 10];
        let tail = [vec![b'b'; 20], b"\n".to_vec()].concat();

        // Act
        let mut records = parser.push(Channel::Stdout, &head, None);
        records.extend(parser.push(Channel::Stdout, &tail, None));

        // Assert: nothing lost, nothing over 1 MiB.
        assert!(texts(&records).iter().all(|t| t.len() <= MAX_LINE));
        assert_eq!(texts(&records).concat().len(), MAX_LINE + 10);
    }

    #[test]
    fn invalid_utf8_is_decoded_into_records_of_at_most_1_mib() {
        // Arrange: 1 MiB of bytes that are not UTF-8, each of which decodes
        // to a 3-byte replacement character, on stdout and in a frame.
        let invalid = vec![0xffu8; MAX_LINE];
        let line = [invalid.clone(), b"\n".to_vec()].concat();
        let mut frame_bytes = 0xa55a_0003u32.to_be_bytes().to_vec();
        frame_bytes.extend_from_slice(&(invalid.len() as u32).to_be_bytes());
        frame_bytes.extend_from_slice(&now_micros().to_be_bytes());
        frame_bytes.extend_from_slice(&invalid);

        // Act
        let mut records = Parser::default().push(Channel::Stdout, &line, None);
        records.extend(Parser::default().push(Channel::TelemetryLogFd, &frame_bytes, None));

        // Assert
        assert!(!records.is_empty());
        assert!(texts(&records).iter().all(|t| t.len() <= MAX_LINE));
    }

    #[test]
    fn settling_the_tee_gives_up_when_no_blocking_thread_is_free() {
        // Arrange: a runtime whose only blocking thread is busy for 5 s.
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        rt.spawn_blocking(|| std::thread::sleep(std::time::Duration::from_secs(5)));
        let started = std::time::Instant::now();

        // Act
        let settled = rt.block_on(settle_bounded());

        // Assert: the runtime's /next waits about 200 ms, not 5 s.
        assert!(!settled);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        rt.shutdown_background();
    }

    /// Feeds a 3 MiB frame, then a 100-byte frame, then a short one, with
    /// `dropped` bytes cut out right after the first 1 MiB + 1 byte of the big
    /// frame's body: the copies the tee dropped there, and the gap they leave.
    fn big_frame_with_a_gap(dropped: usize) -> Vec<TelemetryLog> {
        let micros = now_micros();
        let big = frame(0xa55a_0003, micros, &"x".repeat(3 * MAX_LINE));
        let middle = frame(0xa55a_0003, micros, &"m".repeat(100));
        let after = frame(0xa55a_0003, micros, "after\n");
        let bytes = [big, middle, after].concat();
        let cut = FRAME_HEADER + MAX_LINE + 1;
        let mut parser = Parser::default();
        let mut records = parser.push(Channel::TelemetryLogFd, &bytes[..cut], None);
        records.extend(parser.gap(Channel::TelemetryLogFd, dropped, &None));
        for read in bytes[cut + dropped..].chunks(256 * 1024) {
            records.extend(parser.push(Channel::TelemetryLogFd, read, None));
        }
        records
    }

    #[test]
    fn a_gap_inside_the_skipped_rest_of_a_cut_frame_still_skips_the_rest() {
        // Arrange + Act: 64 KiB of the skipped rest were dropped.
        let records = big_frame_with_a_gap(64 * 1024);

        // Assert: only the cut record and the two frames after it.
        let lens: Vec<_> = texts(&records).iter().map(|t| t.len()).collect();
        assert_eq!(lens, vec![MAX_LINE, 100, 5], "{} records", records.len());
    }

    #[test]
    fn a_gap_ending_exactly_at_the_end_of_a_cut_frame_resumes_with_the_next_frame() {
        // Arrange + Act: the whole skipped rest was dropped.
        let records = big_frame_with_a_gap(2 * MAX_LINE - 1);

        // Assert
        let lens: Vec<_> = texts(&records).iter().map(|t| t.len()).collect();
        assert_eq!(lens, vec![MAX_LINE, 100, 5]);
    }

    #[test]
    fn a_gap_past_the_end_of_a_cut_frame_resyncs_on_the_next_whole_frame() {
        // Arrange + Act: the rest and the next frame's header and 40 bytes
        // were dropped, so its last 60 bytes have no frame to belong to.
        let records = big_frame_with_a_gap(2 * MAX_LINE - 1 + FRAME_HEADER + 40);

        // Assert: those 60 bytes are kept as text, and the frame after them
        // is parsed again.
        let texts = texts(&records);
        assert_eq!(texts.first().map(|t| t.len()), Some(MAX_LINE));
        assert_eq!(texts.last(), Some(&"after"));
        assert_eq!(texts[1..texts.len() - 1].concat(), "m".repeat(60));
    }

    #[test]
    fn a_frame_of_exactly_1_mib_is_kept_whole() {
        // Arrange
        let body = "x".repeat(MAX_LINE);
        let bytes = frame(0xa55a_0003, now_micros(), &body);

        // Act
        let records = Parser::default().push(Channel::TelemetryLogFd, &bytes, None);

        // Assert
        assert_eq!(texts(&records), vec![body.as_str()]);
        assert!(records[0].custom_attributes.is_empty());
    }

    /// Set in a child process that runs one test by itself.
    const ALONE: &str = "DASH0_TEE_TEST_ALONE";

    fn alone() -> bool {
        std::env::var_os(ALONE).is_some()
    }

    /// Runs the test `name` by itself in a new process of this test binary,
    /// with `env` and a fresh tee directory: it starts the tee's threads or
    /// changes process limits, which other tests must not share.
    fn run_alone(name: &str, env: &[(&str, &str)]) {
        let path = format!("{}::{name}", module_path!().split_once("::").unwrap().1);
        let dir = std::env::temp_dir().join(format!("dash0-{name}-{}", std::process::id()));
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([path.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(ALONE, "1")
            .env("_DASH0_LOG_TEE_DIR", &dir)
            .env_remove("AWS_LAMBDA_EXEC_WRAPPER")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Starts the tee's readers on fresh FIFOs in `dir`.
    fn spawn_tee(dir: &Path, store: fn(Vec<TelemetryLog>)) {
        for (channel, reader) in open_fifos(dir).unwrap().0 {
            spawn_drain(channel, reader, store).unwrap();
        }
    }

    /// Only for an isolated exporter test: hold a real parser before its store.
    pub(crate) fn stall_last_line() -> std::sync::mpsc::Sender<()> {
        static RELEASE: Mutex<Option<std::sync::mpsc::Receiver<()>>> =
            parking_lot::const_mutex(None);
        let (tx, rx) = std::sync::mpsc::channel();
        *RELEASE.lock() = Some(rx);
        let dir = std::env::temp_dir().join(format!("dash0-last-line-{}", std::process::id()));
        spawn_tee(&dir, |records| {
            if let Some(rx) = RELEASE.lock().take() {
                rx.recv().unwrap();
            }
            store(records);
        });
        ACTIVE.store(true, Ordering::SeqCst);
        std::fs::write(dir.join("out"), b"last-line\n").unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        tx
    }

    fn open_fds() -> Vec<i32> {
        // SAFETY: F_GETFD only reads the descriptor's flags.
        (0..4096)
            .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0)
            .collect()
    }

    #[test]
    fn without_the_wrapper_start_creates_no_fifos() {
        if !alone() {
            return run_alone(
                "without_the_wrapper_start_creates_no_fifos",
                &[("DASH0_NEXT", "true")],
            );
        }
        // Arrange
        let dir = crate::config::user::log_tee_dir();

        // Act
        start();

        // Assert: nothing would redirect the runtime, so nothing waits for it.
        assert!(
            !dir.join("out").exists(),
            "FIFOs created without the wrapper"
        );
        assert!(!dir.join("ready").exists());
    }

    #[test]
    fn start_does_not_mark_the_tee_ready_when_it_cannot_create_its_pipes() {
        if !alone() {
            return run_alone(
                "start_does_not_mark_the_tee_ready_when_it_cannot_create_its_pipes",
                &[
                    ("DASH0_NEXT", "true"),
                    ("AWS_LAMBDA_EXEC_WRAPPER", "/opt/wrapper"),
                ],
            );
        }
        // Arrange: room for the FIFOs and one descriptor more, not for a pipe.
        let dir = crate::config::user::log_tee_dir();
        let open = open_fds();
        let wanted = FIFOS.len() + 1;
        let (mut limit, mut free) = (0, 0);
        while free < wanted {
            if !open.contains(&limit) {
                free += 1;
            }
            limit += 1;
        }
        let mut rlimit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit/setrlimit on valid rlimit structs.
        unsafe {
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlimit);
            rlimit.rlim_cur = limit as libc::rlim_t;
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &rlimit), 0);
        }

        // Act
        start();
        std::thread::sleep(Duration::from_millis(100));

        // Assert: the wrapper must not send the runtime to FIFOs nobody drains.
        assert!(dir.join("out").exists(), "the FIFOs were not created");
        assert!(
            !dir.join("ready").exists(),
            "ready although the pipes failed"
        );
    }

    #[test]
    fn the_tee_is_not_active_when_it_cannot_open_an_original_channel() {
        if !alone() {
            return run_alone(
                "the_tee_is_not_active_when_it_cannot_open_an_original_channel",
                &[],
            );
        }
        // Arrange: stdout is a pipe, stderr a socket, which /proc cannot reopen.
        let dir = crate::config::user::log_tee_dir();
        let (_readers, ack) = open_fifos(&dir).unwrap();
        let mut fds = [-1; 2];
        // SAFETY: fds has room for two descriptors.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let (_peer, socket) = std::os::unix::net::UnixStream::pair().unwrap();
        let pid = std::process::id();
        let runtime_pid = format!("{pid} {} {}", fds[1], socket.as_raw_fd());
        std::fs::write(dir.join("runtime.pid"), runtime_pid).unwrap();
        let mut answers = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("ack"))
            .unwrap();

        // Act
        std::thread::spawn(move || open_originals(&dir, ack));
        let mut answer = [0u8; 5];
        std::io::Read::read_exact(&mut answers, &mut answer).unwrap();

        // Assert: the wrapper keeps the runtime's channels; Telemetry keeps
        // delivering function logs.
        assert_eq!(&answer, b"fail\n");
        assert!(!is_active());
    }

    #[test]
    fn settle_returns_soon_while_a_background_writer_keeps_the_fifo_full() {
        if !alone() {
            return run_alone(
                "settle_returns_soon_while_a_background_writer_keeps_the_fifo_full",
                &[],
            );
        }
        // Arrange: the tee in front of an original that Lambda reads at
        // 64 KiB per millisecond, and a writer that never pauses.
        fn ignore(_: Vec<TelemetryLog>) {}
        let dir = crate::config::user::log_tee_dir();
        spawn_tee(&dir, ignore);
        let mut fds = [-1; 2];
        // SAFETY: fds has room for two descriptors.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: both descriptors were just created and are owned here.
        let (mut lambda, original) = unsafe {
            use std::os::fd::FromRawFd;
            (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1]))
        };
        let _ = ORIGINALS[Channel::Stdout.index()].set(original);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = vec![0u8; 64 * 1024];
            while lambda.read(&mut buf).is_ok_and(|n| n > 0) {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let mut stdout = OpenOptions::new()
            .write(true)
            .open(dir.join("out"))
            .unwrap();
        let block = format!("{}\n", "z".repeat(4095)).repeat(16);
        std::thread::spawn(move || loop {
            stdout.write_all(block.as_bytes()).unwrap();
        });
        std::thread::sleep(Duration::from_millis(50));

        // Act
        let mut settles = Vec::new();
        for _ in 0..10 {
            let started = Instant::now();
            let settled = settle(Duration::from_millis(100));
            settles.push((settled, started.elapsed()));
            std::thread::sleep(Duration::from_millis(10));
        }

        // Assert: each settle waits only for the bytes written before it.
        assert!(
            settles
                .iter()
                .all(|&(settled, took)| settled && took < Duration::from_millis(60)),
            "{settles:?}"
        );
    }

    /// Makes a pipe the original of `channel` and reads it like Lambda, as
    /// fast as it can. Returns the bytes that arrived so far.
    fn capture_original(channel: Channel) -> std::sync::Arc<Mutex<Vec<u8>>> {
        let mut fds = [-1; 2];
        // SAFETY: fds has room for two descriptors.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: both descriptors were just created and are owned here.
        let (mut lambda, original) = unsafe {
            use std::os::fd::FromRawFd;
            (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1]))
        };
        let _ = ORIGINALS[channel.index()].set(original);
        let arrived = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = arrived.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = vec![0u8; 64 * 1024];
            while let Ok(n @ 1..) = lambda.read(&mut buf) {
                sink.lock().extend_from_slice(&buf[..n]);
            }
        });
        arrived
    }

    /// Writes `bytes` to the FIFO at `path` from another thread, like the
    /// runtime; the receiver gets the result once the write returns.
    fn write_like_the_runtime(
        path: PathBuf,
        bytes: Vec<u8>,
    ) -> std::sync::mpsc::Receiver<std::io::Result<()>> {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let written = OpenOptions::new()
                .write(true)
                .open(path)
                .and_then(|mut fifo| fifo.write_all(&bytes));
            let _ = done.send(written);
        });
        result
    }

    /// 8 MiB that show any byte lost, repeated or out of order.
    fn runtime_output() -> Vec<u8> {
        (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect()
    }

    fn wait_for_bytes(arrived: &Mutex<Vec<u8>>, len: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while arrived.lock().len() < len && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_drain_thread_that_panics_keeps_forwarding_every_byte_to_the_original() {
        if !alone() {
            return run_alone(
                "a_drain_thread_that_panics_keeps_forwarding_every_byte_to_the_original",
                &[],
            );
        }
        // Arrange: stdout's drain thread panics once it moved 64 KiB.
        fn ignore(_: Vec<TelemetryLog>) {}
        let dir = crate::config::user::log_tee_dir();
        let arrived = capture_original(Channel::Stdout);
        PANIC_DRAIN_AT.store(64 * 1024, Ordering::SeqCst);
        spawn_tee(&dir, ignore);
        let output = runtime_output();

        // Act: far more than the FIFO holds.
        let written = write_like_the_runtime(dir.join("out"), output.clone());

        // Assert: the runtime never blocks, and every byte arrives once, in order.
        let written = written.recv_timeout(Duration::from_secs(10));
        assert!(matches!(written, Ok(Ok(()))), "runtime write: {written:?}");
        wait_for_bytes(&arrived, output.len());
        let arrived = arrived.lock();
        assert!(
            *arrived == output,
            "{} of {} bytes arrived intact",
            arrived.len(),
            output.len()
        );
    }

    #[test]
    fn a_parser_that_panics_leaves_forwarding_intact_and_settle_prompt() {
        if !alone() {
            return run_alone(
                "a_parser_that_panics_leaves_forwarding_intact_and_settle_prompt",
                &[],
            );
        }
        // Arrange: stdout's parser panics on its first copy.
        fn ignore(_: Vec<TelemetryLog>) {}
        let dir = crate::config::user::log_tee_dir();
        let arrived = capture_original(Channel::Stdout);
        PANIC_PARSER.store(true, Ordering::SeqCst);
        spawn_tee(&dir, ignore);
        let output = runtime_output();

        // Act
        let written = write_like_the_runtime(dir.join("out"), output.clone());
        let written = written.recv_timeout(Duration::from_secs(10));
        let mut settles = Vec::new();
        for _ in 0..10 {
            let started = Instant::now();
            let settled = settle(Duration::from_millis(500));
            settles.push((settled, started.elapsed()));
        }

        // Assert: the runtime's bytes all arrive; settle no longer waits
        // for a parser that is gone.
        assert!(matches!(written, Ok(Ok(()))), "runtime write: {written:?}");
        wait_for_bytes(&arrived, output.len());
        let arrived = arrived.lock();
        assert!(
            *arrived == output,
            "{} of {} bytes arrived intact",
            arrived.len(),
            output.len()
        );
        assert!(
            settles
                .iter()
                .all(|&(settled, took)| settled && took < Duration::from_millis(50)),
            "{settles:?}"
        );
    }

    /// The records the tee stored, as they are exported to Dash0.
    fn exported_records() -> Vec<opentelemetry_proto::tonic::logs::v1::LogRecord> {
        crate::otlp::log_mutations::map_logs_to_otlp(
            &crate::state::invocation_entry::take_all_telemetry_logs(None),
        )
    }

    fn attribute(
        record: &opentelemetry_proto::tonic::logs::v1::LogRecord,
        key: &str,
    ) -> Option<opentelemetry_proto::tonic::common::v1::any_value::Value> {
        record
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.clone()?.value)
    }

    fn string(value: &str) -> Option<opentelemetry_proto::tonic::common::v1::any_value::Value> {
        Some(opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(value.into()))
    }

    /// Peak resident memory of this process, in bytes.
    fn peak_memory() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        line.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<usize>()
            .unwrap()
            * 1024
    }

    #[test]
    fn a_flood_of_empty_lines_takes_no_more_memory_than_the_buffer_allows() {
        if !alone() {
            return run_alone(
                "a_flood_of_empty_lines_takes_no_more_memory_than_the_buffer_allows",
                &[
                    ("AWS_LAMBDA_FUNCTION_MEMORY_SIZE", "256"),
                    // The mimalloc options opt/entrypoint sets on Lambda. With
                    // mimalloc's defaults this flood peaks near 70 MB.
                    ("MIMALLOC_ALLOW_THP", "0"),
                    ("MIMALLOC_ARENA_EAGER_COMMIT", "0"),
                    ("MIMALLOC_PURGE_DELAY", "0"),
                    ("MIMALLOC_PAGE_COMMIT_ON_DEMAND", "1"),
                ],
            );
        }
        // Arrange: a 256 MB function (a 25.6 MB buffer), and 1 MiB of empty
        // lines, a record each, read like the parser reads them.
        let id = Some("8d1c2a4e-1111-4222-8333-944455556666".to_string());
        let flood = vec![b'\n'; 1024 * 1024];
        let mut parser = Parser::default();
        let before = peak_memory();

        // Act
        for read in flood.chunks(CHUNK) {
            push_in_pieces(&mut parser, Channel::Stdout, read, &id, Vec::new(), store);
        }

        // Assert: what was admitted fills the buffer, and memory grew by not
        // much more than that.
        let limit = crate::config::user::max_buffer_bytes();
        assert!(crate::otlp::flusher::buffered_bytes() > limit * 9 / 10);
        let grown = peak_memory() - before;
        assert!(
            grown < limit * 3 / 2,
            "grew {grown} bytes for a {limit}-byte buffer"
        );
    }

    #[test]
    fn lines_dropped_because_the_buffer_is_full_are_reported_with_their_bytes() {
        if !alone() {
            return run_alone(
                "lines_dropped_because_the_buffer_is_full_are_reported_with_their_bytes",
                &[("DASH0_MAX_BUFFER_SIZE", "1")],
            );
        }
        // Arrange: a 1 KiB buffer, and a parsed 2000-byte line of req-1.
        crate::state::invocation_data::store_current_invocation_id("req-1");
        let line = format!("{}\n", "x".repeat(2000));
        let records =
            Parser::default().push(Channel::Stdout, line.as_bytes(), Some("req-1".into()));

        // Act
        store(records);
        report_losses();

        // Assert: the line is gone, and one WARN record names its bytes.
        let records = exported_records();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].severity_text, "WARN");
        assert_eq!(
            attribute(
                &records[0],
                crate::otlp::attributes::DASH0_FAAS_LOG_DROPPED_BYTES
            ),
            Some(opentelemetry_proto::tonic::common::v1::any_value::Value::IntValue(2000))
        );
    }

    #[test]
    fn a_drain_thread_that_stops_is_reported_to_dash0_once_with_its_channel() {
        if !alone() {
            return run_alone(
                "a_drain_thread_that_stops_is_reported_to_dash0_once_with_its_channel",
                &[],
            );
        }
        // Arrange: stdout's drain thread panics on its first chunk, during req-1.
        fn ignore(_: Vec<TelemetryLog>) {}
        let dir = crate::config::user::log_tee_dir();
        let arrived = capture_original(Channel::Stdout);
        PANIC_DRAIN_AT.store(0, Ordering::SeqCst);
        spawn_tee(&dir, ignore);
        crate::state::invocation_data::store_current_invocation_id("req-1");
        let written = write_like_the_runtime(dir.join("out"), b"line\n".to_vec());
        let written = written.recv_timeout(Duration::from_secs(10));
        assert!(matches!(written, Ok(Ok(()))), "runtime write: {written:?}");
        wait_for_bytes(&arrived, 5);

        // Act: req-1 and two more invocations end.
        for id in ["req-1", "req-2", "req-3"] {
            crate::state::invocation_data::store_current_invocation_id(id);
            report_losses();
        }

        // Assert: one ERROR record, with req-1, naming the channel.
        let records = exported_records();
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.severity_text, "ERROR");
        assert_eq!(record.severity_number, 17);
        assert_eq!(
            record.body.clone().and_then(|b| b.value),
            string(
                "Log tee stopped copying stdout: function logs from this channel are missing from Dash0 until the execution environment is recycled"
            )
        );
        assert_eq!(
            attribute(record, crate::otlp::attributes::DASH0_FAAS_LOG_CHANNEL),
            string("stdout")
        );
        assert_eq!(
            attribute(record, crate::otlp::attributes::FAAS_INVOCATION_ID),
            string("req-1")
        );
    }

    #[test]
    fn a_blocked_extension_log_does_not_block_the_runtime() {
        if !alone() {
            return run_alone("a_blocked_extension_log_does_not_block_the_runtime", &[]);
        }
        // Arrange: the extension's own log output never accepts a byte, as
        // when nothing reads its stdout, and a parser stuck long enough that
        // the copies overflow and the drain thread has a warning to log.
        struct Stuck;
        impl Write for Stuck {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                loop {
                    std::thread::park();
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        tracing_subscriber::fmt().with_writer(|| Stuck).init();
        fn stall(_: Vec<TelemetryLog>) {
            std::thread::sleep(Duration::from_secs(2));
        }
        let dir = crate::config::user::log_tee_dir();
        let arrived = capture_original(Channel::Stdout);
        spawn_tee(&dir, stall);
        let output = runtime_output();

        // Act
        let written = write_like_the_runtime(dir.join("out"), output.clone());

        // Assert: the runtime wrote everything and the original got it all.
        let written = written.recv_timeout(Duration::from_secs(10));
        assert!(matches!(written, Ok(Ok(()))), "runtime write: {written:?}");
        wait_for_bytes(&arrived, output.len());
        assert!(DROPPED_COPY_BYTES.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn copies_dropped_during_an_invocation_are_reported_once_with_their_bytes() {
        if !alone() {
            return run_alone(
                "copies_dropped_during_an_invocation_are_reported_once_with_their_bytes",
                &[],
            );
        }
        // Arrange: a parser stuck in its first store for 500 ms, so the copies
        // of 8 MiB written meanwhile overflow its pipe during req-1.
        static STALLED: AtomicBool = AtomicBool::new(false);
        fn stall_once(_: Vec<TelemetryLog>) {
            if !STALLED.swap(true, Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        let dir = crate::config::user::log_tee_dir();
        let arrived = capture_original(Channel::Stdout);
        spawn_tee(&dir, stall_once);
        crate::state::invocation_data::store_current_invocation_id("req-1");
        let output = runtime_output();
        let written = write_like_the_runtime(dir.join("out"), output.clone());
        let written = written.recv_timeout(Duration::from_secs(10));
        assert!(matches!(written, Ok(Ok(()))), "runtime write: {written:?}");
        wait_for_bytes(&arrived, output.len());
        assert!(settle(Duration::from_secs(5)));
        let parsed = PROGRESS[Channel::Stdout.index()].lock().parsed;
        let dropped = output.len() as u64 - parsed;
        assert!(dropped > 0, "nothing was dropped");

        // Act: req-1 ends; req-2 writes a line without drops and ends.
        report_losses();
        crate::state::invocation_data::store_current_invocation_id("req-2");
        let quiet = write_like_the_runtime(dir.join("out"), b"quiet\n".to_vec());
        assert!(matches!(
            quiet.recv_timeout(Duration::from_secs(10)),
            Ok(Ok(()))
        ));
        assert!(settle(Duration::from_secs(5)));
        report_losses();

        // Assert: one WARN record, with req-1 and the bytes it lost.
        let records = exported_records();
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.severity_text, "WARN");
        assert_eq!(record.severity_number, 13);
        assert_eq!(
            record.body.clone().and_then(|b| b.value),
            string(&format!(
                "{dropped} bytes of function logs were not exported to Dash0 because the extension fell behind; CloudWatch has them"
            ))
        );
        assert_eq!(
            attribute(
                record,
                crate::otlp::attributes::DASH0_FAAS_LOG_DROPPED_BYTES
            ),
            Some(
                opentelemetry_proto::tonic::common::v1::any_value::Value::IntValue(dropped as i64)
            )
        );
        assert_eq!(
            attribute(record, crate::otlp::attributes::FAAS_INVOCATION_ID),
            string("req-1")
        );
    }

    #[test]
    fn a_line_is_timed_when_the_tee_copies_it_not_when_it_is_parsed() {
        if !alone() {
            return run_alone(
                "a_line_is_timed_when_the_tee_copies_it_not_when_it_is_parsed",
                &[],
            );
        }
        // Arrange: a store that takes 200 ms per batch, so parsing lags.
        static STORED: Mutex<Vec<(String, String)>> = parking_lot::const_mutex(Vec::new());
        fn slow_store(records: Vec<TelemetryLog>) {
            std::thread::sleep(Duration::from_millis(200));
            STORED.lock().extend(
                records
                    .into_iter()
                    .map(|r| (r.record.as_str().unwrap().to_string(), r.time)),
            );
        }
        let dir = crate::config::user::log_tee_dir();
        spawn_tee(&dir, slow_store);
        let mut stdout = OpenOptions::new()
            .write(true)
            .open(dir.join("out"))
            .unwrap();
        stdout.write_all(b"first\n").unwrap();
        std::thread::sleep(Duration::from_millis(20));

        // Act
        let written_at = chrono::Utc::now();
        stdout.write_all(b"second\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !STORED.lock().iter().any(|(text, _)| text == "second") {
            assert!(Instant::now() < deadline, "the line was not stored");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Assert
        let time = STORED
            .lock()
            .iter()
            .find(|(t, _)| t == "second")
            .unwrap()
            .1
            .clone();
        let time = chrono::DateTime::parse_from_rfc3339(&time).unwrap();
        let late = time.signed_duration_since(written_at).num_milliseconds();
        assert!((-5..50).contains(&late), "timed {late} ms after the write");
    }

    #[test]
    fn a_read_of_empty_lines_is_admitted_at_the_size_it_takes_in_the_buffer() {
        if !alone() {
            return run_alone(
                "a_read_of_empty_lines_is_admitted_at_the_size_it_takes_in_the_buffer",
                &[("DASH0_MAX_BUFFER_SIZE", "1024")],
            );
        }
        // Arrange: a 1 MiB buffer, and one read of 256 KiB of newlines.
        let records = Parser::default().push(
            Channel::Stdout,
            &vec![b'\n'; 256 * 1024],
            Some("req-1".into()),
        );

        // Act
        store(records);

        // Assert
        let buffered = crate::otlp::flusher::buffered_bytes();
        assert!(buffered <= 1024 * 1024, "{buffered} bytes buffered");
    }

    #[test]
    fn a_dropped_copy_after_a_frame_header_does_not_garble_the_frames_after_it() {
        // Arrange: Node writes a frame's header and body as two writes; the
        // copy of the body was dropped.
        let mut later = Vec::new();
        for i in 0..3 {
            later.extend(frame(
                0xa55a_0003,
                1_700_000_000_000_000,
                &format!("message {i}\n"),
            ));
        }
        let header = &frame(0xa55a_0003, 1_700_000_000_000_000, "lost body")[..FRAME_HEADER];
        let mut parser = Parser::default();

        // Act
        let mut records = parser.push(Channel::TelemetryLogFd, header, None);
        records.extend(parser.gap(Channel::TelemetryLogFd, 0, &None));
        records.extend(parser.push(Channel::TelemetryLogFd, &later, None));

        // Assert
        assert_eq!(texts(&records), vec!["message 0", "message 1", "message 2"]);
    }

    #[test]
    fn a_long_run_is_cut_between_characters() {
        // Arrange: 3-byte characters, so MAX_LINE falls inside one.
        let output = "€".repeat(MAX_LINE / 3 + 10);
        let mut parser = Parser::default();

        // Act
        let records = parser.push(Channel::Stdout, output.as_bytes(), None);

        // Assert
        assert_eq!(records.len(), 1);
        assert!(!texts(&records)[0].contains('\u{fffd}'));
        assert!(std::str::from_utf8(&parser.partial).is_ok());
    }

    #[test]
    fn json_and_text_frames_export_like_the_telemetry_api_delivered_them() {
        // Arrange: a Python JSON record (frame type JSON | INFO) and a Node
        // text record, and the records the Telemetry API delivers for them
        // under the 2022-07-01 schema the extension subscribes with: the
        // frame body as a string.
        let json = r#"{"timestamp":"2026-12-11T10:00:00Z","level":"INFO","message":"hi","logger":"root","requestId":"req-1"}"#;
        let text = "2026-12-11T10:00:00.000Z\t8d1c2a4e-1111-4222-8333-944455556666\tWARN\tcareful";
        let mut teed = Vec::new();
        for (frame_type, body) in [
            (0xa55a_000e, format!("{json}\n")),
            (0xa55a_0013, format!("{text}\n")),
        ] {
            teed.extend(Parser::default().push(
                Channel::TelemetryLogFd,
                &frame(frame_type, 1_700_000_000_000_000, &body),
                Some("req-1".into()),
            ));
        }
        let delivered: Vec<TelemetryLog> = [json, text]
            .iter()
            .map(|record| TelemetryLog {
                record: serde_json::Value::String(record.to_string()),
                ..teed[0].clone()
            })
            .collect();

        // Act
        let from_tee = crate::otlp::log_mutations::map_logs_to_otlp(&teed);
        let from_telemetry = crate::otlp::log_mutations::map_logs_to_otlp(&delivered);

        // Assert: same body and severity either way.
        let summary = |records: &[opentelemetry_proto::tonic::logs::v1::LogRecord]| {
            records
                .iter()
                .map(|r| (r.body.clone(), r.severity_number, r.severity_text.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(summary(&from_tee), summary(&from_telemetry));
        assert_eq!(from_tee[1].severity_text, "WARN");
    }

    #[test]
    fn bytes_that_are_not_frames_are_kept_as_text() {
        // Arrange
        let mut parser = Parser::default();

        // Act
        let records = parser.push(
            Channel::TelemetryLogFd,
            b"plain text written to the log fd",
            None,
        );

        // Assert
        assert_eq!(texts(&records), vec!["plain text written to the log fd"]);
    }
}
