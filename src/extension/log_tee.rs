//! DASH0_NEXT live log tee.
//!
//! The extension creates three FIFOs before it registers, so they exist when
//! Lambda starts the runtime. The wrapper (`setup_log_tee` in `opt/shared.sh`)
//! moves the runtime's log channels to free fds and points the runtime at the
//! FIFOs instead, and writes the fds it moved the originals to into
//! `runtime.pid`:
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
use std::io::Write;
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
/// Longest line kept whole; a longer run without a newline (progress bars,
/// binary output) is cut into records of this size. CloudWatch itself cuts
/// lines at 256 KB.
const MAX_LINE: usize = 256 * 1024;
/// Larger frame lengths are corrupt; the bytes are kept as text instead.
const MAX_FRAME: usize = 16 * 1024 * 1024;

/// The FIFOs `start` creates.
const FIFOS: [&str; 3] = ["tl", "out", "err"];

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

    fn index(self) -> usize {
        self as usize
    }
}

/// Bytes read before the original channel was open.
#[derive(Default)]
struct Target {
    pending: Vec<u8>,
}

static TARGETS: Lazy<[Mutex<Target>; 3]> = Lazy::new(Default::default);
/// The runtime's original channels. Set once, then read without a lock.
static ORIGINALS: [std::sync::OnceLock<File>; 3] = [
    std::sync::OnceLock::new(),
    std::sync::OnceLock::new(),
    std::sync::OnceLock::new(),
];
static ACTIVE: AtomicBool = AtomicBool::new(false);
static DROPPED_BYTES: AtomicUsize = AtomicUsize::new(0);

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
    if let Some(mb) = crate::config::user::function_memory_mb().filter(|&mb| mb < MIN_MEMORY_MB) {
        tracing::warn!(
            "[{}] DASH0_NEXT needs at least {} MB of function memory; with {} MB, logging adds to the function's duration",
            crate::log_prefix(),
            MIN_MEMORY_MB,
            mb
        );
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

/// Where the wrapper moved the runtime's original channels, from its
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
/// channels through `/proc/<pid>/fd` and forwards what was held so far.
fn open_originals(dir: &Path) {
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
    ACTIVE.store(true, Ordering::Relaxed);
    for channel in Channel::ALL {
        // No log fd on runtimes without one (provided.*): nothing writes that FIFO.
        let Some(fd) = originals.fds[channel.index()] else {
            continue;
        };
        let path: PathBuf = format!("/proc/{}/fd/{fd}", originals.pid).into();
        match OpenOptions::new().write(true).open(&path) {
            Ok(mut file) => {
                let mut target = TARGETS[channel.index()].lock();
                let pending = std::mem::take(&mut target.pending);
                if let Err(e) = file.write_all(&pending) {
                    forward_failed(channel, e);
                }
                // splice gives every write its own slot of the original
                // pipe, and a default pipe has 16: without room, a lagging
                // reader blocks the function after 16 lines. Fails harmlessly
                // when the original is not a pipe.
                // SAFETY: fcntl on an fd this File owns.
                unsafe {
                    let fd = file.as_raw_fd();
                    if libc::fcntl(fd, libc::F_GETPIPE_SZ) < PIPE_SIZE {
                        libc::fcntl(fd, libc::F_SETPIPE_SZ, PIPE_SIZE);
                    }
                }
                let _ = ORIGINALS[channel.index()].set(file);
            }
            Err(e) => tracing::error!(
                "[{}] Log tee cannot open the runtime's original {}: {}",
                crate::log_prefix(),
                channel.fifo(),
                e
            ),
        }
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
/// Where in each copy stream the current invocation changed: (offset, id).
type Segments = Mutex<std::collections::VecDeque<(u64, Option<String>)>>;
static SEGMENTS: [Segments; 3] = [
    parking_lot::const_mutex(std::collections::VecDeque::new()),
    parking_lot::const_mutex(std::collections::VecDeque::new()),
    parking_lot::const_mutex(std::collections::VecDeque::new()),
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
/// This thread only moves bytes: once the original channel is open, `tee(2)`
/// puts a copy into the parser's pipe and `splice(2)` moves the bytes to the
/// original, both inside the kernel. It takes no lock and allocates nothing
/// on that path. When the parser's pipe is full the copy is dropped and
/// counted, never the forwarded bytes. Where the kernel refuses `splice`, or
/// before the original is open, it reads and writes instead.
///
/// It waits on the FIFO and on a wake-up pipe. A wake-up from `settle` makes
/// it empty the FIFO, then tell the parser which copied offset settles.
/// `store` takes the parsed records (`store` below, outside tests).
fn drain(channel: Channel, reader: File, store: fn(Vec<TelemetryLog>)) {
    let copy = match copy_pipe() {
        Ok(copy) => copy,
        Err(e) => return drain_stopped(channel, e),
    };
    std::thread::spawn(move || parse_copies(channel, copy[0], store));
    let wake = match wake_pipe() {
        Ok(wake) => wake,
        Err(e) => return drain_stopped(channel, e),
    };
    WAKE[channel.index()].store(wake[1], Ordering::SeqCst);
    let fifo = reader.as_raw_fd();
    // SAFETY: the reader's fd stays open for the life of this thread.
    let size = unsafe {
        let flags = libc::fcntl(fifo, libc::F_GETFL);
        libc::fcntl(fifo, libc::F_SETFL, flags | libc::O_NONBLOCK);
        libc::fcntl(fifo, libc::F_SETPIPE_SZ, PIPE_SIZE)
    };
    tracing::info!(
        "[{}] Log tee {} buffers {} bytes",
        crate::log_prefix(),
        channel.fifo(),
        size
    );
    let mut tee = Tee {
        channel,
        fifo,
        copy: copy[1],
        buf: vec![0u8; CHUNK],
        zero_copy: true,
        seq: u64::MAX,
    };
    loop {
        let mut fds = [
            libc::pollfd {
                fd: fifo,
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
            match tee.step() {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => return drain_stopped(channel, e),
            }
        }
        if let Some(barrier) = barrier {
            request_settle(channel, barrier);
        }
    }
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
}

impl Tee {
    /// Moves one chunk. Returns false once the FIFO is empty.
    fn step(&mut self) -> std::io::Result<bool> {
        self.note_invocation();
        match ORIGINALS[self.channel.index()].get() {
            Some(original) if self.zero_copy => self.tee_and_splice(original.as_raw_fd()),
            _ => self.read_and_copy(),
        }
    }

    /// Records where the copies of a new invocation start.
    fn note_invocation(&mut self) {
        let seq = crate::state::invocation_data::CURRENT_INVOCATION_SEQ.load(Ordering::SeqCst);
        if seq != self.seq {
            self.seq = seq;
            let id = crate::state::invocation_data::get_current_invocation_id();
            let at = COPIED[self.channel.index()].load(Ordering::SeqCst);
            SEGMENTS[self.channel.index()].lock().push_back((at, id));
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
                continue;
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                _ if n == 0 => break,
                Some(libc::EAGAIN) if copied == 0 => {
                    if moved == 0 {
                        wait_writable(original);
                    }
                    break;
                }
                // The FIFO is non-blocking, which makes splice non-blocking
                // too: the original is full for now, so wait for room.
                Some(libc::EAGAIN) => wait_writable(original),
                _ => {
                    // The rest is copied already; forward it by hand.
                    self.fall_back("splice");
                    self.forward_without_copy(copied.saturating_sub(moved))?;
                    break;
                }
            }
        }
        if copied == 0 {
            dropped_copy(moved);
        }
        Ok(true)
    }

    fn fall_back(&mut self, call: &str) {
        let e = std::io::Error::last_os_error();
        self.zero_copy = false;
        tracing::info!(
            "[{}] Log tee {}: {} unsupported, reading and writing instead: {}",
            crate::log_prefix(),
            self.channel.fifo(),
            call,
            e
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
        dropped_copy(n - written);
        Ok(true)
    }

    /// Reads at most `limit` bytes into buf; 0 when the FIFO is empty.
    fn read(&mut self, limit: usize) -> std::io::Result<usize> {
        let len = self.buf.len().min(limit);
        loop {
            // SAFETY: fifo is open; buf has room for len bytes.
            let n = unsafe { libc::read(self.fifo, self.buf.as_mut_ptr().cast(), len) };
            if n >= 0 {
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
}

fn wait_writable(fd: i32) {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: pfd is one valid pollfd. EINTR just retries the splice.
    unsafe { libc::poll(&mut pfd, 1, -1) };
}

fn fifo_len(fd: i32) -> libc::c_int {
    let mut len: libc::c_int = 0;
    // SAFETY: FIONREAD writes one int.
    unsafe { libc::ioctl(fd, libc::FIONREAD, &mut len) };
    len
}

fn dropped_copy(bytes: usize) {
    if bytes > 0 && DROPPED_COPY_BYTES.fetch_add(bytes, Ordering::Relaxed) == 0 {
        tracing::warn!(
            "[{}] Log tee is behind; dropping copies of function logs (they still reach CloudWatch)",
            crate::log_prefix()
        );
    }
}

/// The FIFO is empty: the barrier settles once the parser consumed every
/// byte copied so far.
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
    let index = channel.index();
    let mut parser = Parser::default();
    let mut buf = vec![0u8; CHUNK];
    let mut offset = 0u64;
    let mut invocation_id = None;
    loop {
        // SAFETY: copies is a blocking pipe read end; buf is writable.
        let n = unsafe { libc::read(copies, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            let e = std::io::Error::last_os_error();
            if n < 0 && e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return drain_stopped(channel, e);
        }
        let n = n as usize;
        let mut start = 0;
        while start < n {
            let mut end = n;
            {
                let mut segments = SEGMENTS[index].lock();
                while let Some(&(at, _)) = segments.front() {
                    if at <= offset + start as u64 {
                        invocation_id = segments.pop_front().and_then(|(_, id)| id);
                    } else {
                        end = end.min((at - offset) as usize);
                        break;
                    }
                }
            }
            store(parser.push(channel, &buf[start..end], invocation_id.clone()));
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
    let write = |mut file: &File| {
        if let Err(e) = file.write_all(bytes) {
            forward_failed(channel, e);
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
/// Each push scans only bytes it has not scanned before.
#[derive(Default)]
struct Parser {
    partial: Vec<u8>,
    /// Bytes of `partial` already searched for a newline.
    scanned: usize,
}

impl Parser {
    fn push(
        &mut self,
        channel: Channel,
        bytes: &[u8],
        invocation_id: Option<String>,
    ) -> Vec<TelemetryLog> {
        self.partial.extend_from_slice(bytes);
        let mut records = Vec::new();
        let mut record = |text: &str, micros| {
            records.push(function_log(text, micros, invocation_id.clone()));
        };
        let mut start = 0;
        match channel {
            Channel::TelemetryLogFd => {
                while self.partial.len() - start >= FRAME_HEADER {
                    let header = &self.partial[start..start + FRAME_HEADER];
                    let frame_type = u32::from_be_bytes(header[0..4].try_into().unwrap());
                    let len = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
                    let micros = u64::from_be_bytes(header[8..16].try_into().unwrap());
                    if frame_type & 0xffff_0000 != FRAME_MAGIC || len > MAX_FRAME {
                        // Not a frame: keep the bytes as text rather than lose them.
                        for chunk in self.partial[start..].chunks(MAX_LINE) {
                            record(&String::from_utf8_lossy(chunk), None);
                        }
                        start = self.partial.len();
                        break;
                    }
                    if self.partial.len() - start < FRAME_HEADER + len {
                        break;
                    }
                    let body = &self.partial[start + FRAME_HEADER..start + FRAME_HEADER + len];
                    let text = String::from_utf8_lossy(body);
                    record(text.strip_suffix('\n').unwrap_or(&text), Some(micros));
                    start += FRAME_HEADER + len;
                }
            }
            Channel::Stdout | Channel::Stderr => {
                let mut from = self.scanned;
                while let Some(i) = self.partial[from..].iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&self.partial[start..from + i]);
                    record(line.strip_suffix('\r').unwrap_or(&line), None);
                    start = from + i + 1;
                    from = start;
                }
                while self.partial.len() - start >= MAX_LINE {
                    record(
                        &String::from_utf8_lossy(&self.partial[start..start + MAX_LINE]),
                        None,
                    );
                    start += MAX_LINE;
                }
            }
        }
        self.partial.drain(..start);
        self.scanned = self.partial.len();
        records
    }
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
    fn a_long_run_without_newline_is_cut_into_capped_records_instead_of_held() {
        // Arrange: 1 MiB of progress-bar output (carriage returns, no newline),
        // written in 64 KiB reads.
        let output = b"progress 42%\r".repeat(1024 * 1024 / 13 + 1);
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
        for (channel, reader) in open_fifos(dir).unwrap() {
            std::thread::spawn(move || drain(channel, reader, store));
        }
        while WAKE.iter().any(|w| w.load(Ordering::SeqCst) < 0) {
            std::thread::sleep(Duration::from_millis(1));
        }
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
