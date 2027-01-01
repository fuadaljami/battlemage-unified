//! One tracing setup for every binary.
//!
//! Filter with `LARP_LOG` (falls back to `RUST_LOG`), e.g.
//! `LARP_LOG=larp_loader=trace,info`. A plain release build logs info
//! and above whatever the filter asks for; a build with the `diagnostics`
//! feature can log every level and by default logs the layer's own debug
//! lines too.
//!
//! # Levels
//!
//! - `error`: something failed and has consequences the layer cannot
//!   cover (the device is removed, a call with no fallback fails).
//! - `warn`: something went wrong or is not supported and the layer fell
//!   back in a way that may show (a feature refused, a file missing, a view
//!   left null). Once per kind, with a count if it repeats; never for an
//!   expected event.
//! - `info`, what a release build shows: what is running (build, console,
//!   title, device, the settings and switches in effect, the upscaler),
//!   milestones (the world is running, the title exited), and the periodic
//!   frame line with the presents' timing. A few dozen lines at the start,
//!   then a few lines each report.
//! - `debug`, what a diagnostics build shows: the periodic reports of
//!   counters, once-per-kind notes, the debugging switches' states, and
//!   events that come at most a few hundred times a run.
//! - `trace`: one line per object, call or frame beyond that; shown only
//!   when `LARP_LOG` asks for it.
//!
//! # Form
//!
//! - A message starts with its subject and a colon (`copy queue: ...`,
//!   `pipelines: ...`): the thing it is about, in plain words, not the
//!   module, which the target already names.
//! - Then what happened, in plain words. A report says what it counts and
//!   over what (`per frame`, `since the last line`).
//! - Every number has a label and a unit (`sent 12.3 MB/frame`,
//!   `waited 0.4 ms`); identifiers are fields (`hash=...`).
//! - No history and no commentary: no "as before", run names, or why the
//!   code is as it is. That is for comments.
//! - A count that shows a wrong premise when it is not 0 says `expected 0`.
//! - A long report continues on lines indented two spaces; no line much
//!   past 200 characters.

use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};

use tracing::Level;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Maximum buffered async log lines before new non-error lines are dropped.
const MAX_QUEUED_LINES: usize = 1024;
/// Maximum buffered async log payload bytes (2 MiB) before dropping.
const MAX_QUEUED_BYTES: usize = 2 << 20;

struct StderrSink;

impl Write for StderrSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::io::stderr().write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        std::io::stderr().write_all(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

struct QueueState {
    lines: VecDeque<Vec<u8>>,
    bytes: usize,
    dropped: u64,
    #[cfg(test)]
    shutdown: bool,
}

impl QueueState {
    const fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
            dropped: 0,
            #[cfg(test)]
            shutdown: false,
        }
    }
}

/// Crash-safe swap-batch async log core.
///
/// Strict lock order: ALWAYS acquire `sink` (`STDERR_LOCK`) BEFORE `queue`
/// (`QUEUE`). Producers touch `queue` only; the background drainer drops
/// `queue` after waking from `ready` before calling [`Self::drain_and_flush`],
/// which locks `sink -> queue`, swaps out the `VecDeque` in O(1), releases
/// `queue`, and writes + flushes one contiguous batch under `sink`.
struct AsyncLogCore<S> {
    sink: Mutex<S>,
    queue: Mutex<QueueState>,
    ready: Condvar,
    worker_alive: AtomicBool,
}

impl<S: Write + Send + 'static> AsyncLogCore<S> {
    fn new(sink: S) -> Arc<Self> {
        Arc::new(Self {
            sink: Mutex::new(sink),
            queue: Mutex::new(QueueState::new()),
            ready: Condvar::new(),
            worker_alive: AtomicBool::new(false),
        })
    }

    fn start_worker(self: &Arc<Self>) -> Option<std::thread::JoinHandle<()>> {
        self.worker_alive.store(true, Ordering::Release);
        let worker = Arc::clone(self);
        match std::thread::Builder::new()
            .name("larp-log".into())
            .spawn(move || worker.drain_loop())
        {
            Ok(handle) => Some(handle),
            Err(_) => {
                self.worker_alive.store(false, Ordering::Release);
                None
            }
        }
    }

    fn enqueue(&self, line: Vec<u8>) {
        if !self.worker_alive.load(Ordering::Acquire) {
            self.drain_and_flush(Some(&line));
            return;
        }
        let notify = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let was_idle = q.lines.is_empty() && q.dropped == 0;
            if q.lines.len() >= MAX_QUEUED_LINES
                || q.bytes.saturating_add(line.len()) > MAX_QUEUED_BYTES
            {
                q.dropped += 1;
            } else {
                q.bytes += line.len();
                q.lines.push_back(line);
            }
            was_idle
        };
        if notify {
            self.ready.notify_one();
        }
    }

    fn drain_and_flush(&self, sync_line: Option<&[u8]>) {
        let mut sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        let (batch, dropped) = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let batch = std::mem::take(&mut q.lines);
            q.bytes = 0;
            let dropped = std::mem::replace(&mut q.dropped, 0);
            (batch, dropped)
        };
        if batch.is_empty() && dropped == 0 && sync_line.is_none() {
            return;
        }
        let mut total = sync_line.map_or(0, <[u8]>::len);
        for line in &batch {
            total += line.len();
        }
        let mut combined = Vec::with_capacity(total + if dropped > 0 { 96 } else { 0 });
        for line in &batch {
            combined.extend_from_slice(line);
        }
        if dropped > 0 {
            let _ = writeln!(
                combined,
                "WARN larp_core::logging: async log queue dropped {dropped} line(s)"
            );
        }
        if let Some(line) = sync_line {
            combined.extend_from_slice(line);
        }
        let _ = sink.write_all(&combined);
        let _ = sink.flush();
    }

    fn drain_loop(&self) {
        loop {
            {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if !q.lines.is_empty() || q.dropped > 0 {
                        break;
                    }
                    #[cfg(test)]
                    if q.shutdown {
                        return;
                    }
                    q = self.ready.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            }
            self.drain_and_flush(None);
        }
    }
}

struct AsyncMakeWriter<S> {
    core: Arc<AsyncLogCore<S>>,
}

struct LineWriter<'a, S: Write + Send + 'static> {
    core: &'a AsyncLogCore<S>,
    buf: Vec<u8>,
    sync: bool,
}

impl<S: Write + Send + 'static> Write for LineWriter<'_, S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<S: Write + Send + 'static> Drop for LineWriter<'_, S> {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        if self.sync {
            self.core.drain_and_flush(Some(&self.buf));
        } else {
            self.core.enqueue(std::mem::take(&mut self.buf));
        }
    }
}

impl<'a, S: Write + Send + 'static> MakeWriter<'a> for AsyncMakeWriter<S> {
    type Writer = LineWriter<'a, S>;

    fn make_writer(&'a self) -> Self::Writer {
        LineWriter { core: &self.core, buf: Vec::new(), sync: false }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        LineWriter {
            core: &self.core,
            buf: Vec::new(),
            sync: *meta.level() == Level::ERROR,
        }
    }
}

static GLOBAL_LOG: OnceLock<Arc<AsyncLogCore<StderrSink>>> = OnceLock::new();
static HOOKS_INSTALLED: Once = Once::new();

/// Synchronously drains and flushes any queued async log lines to stderr.
/// Safe to invoke from panic hooks and process-exit handlers (never joins the
/// background drainer thread).
pub fn flush() {
    if let Some(core) = GLOBAL_LOG.get() {
        core.drain_and_flush(None);
    }
}

extern "C" fn flush_on_exit() {
    let _ = std::panic::catch_unwind(flush);
}

fn install_flush_hooks() {
    HOOKS_INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            flush();
            prev(info);
            flush();
        }));
        unsafe extern "C" {
            fn atexit(cb: extern "C" fn()) -> std::ffi::c_int;
        }
        // SAFETY: `flush_on_exit` is a plain `extern "C" fn()` that catches
        // panics and never joins worker threads (safe during normal exit / detach).
        unsafe {
            let _ = atexit(flush_on_exit);
        }
    });
}

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// The filter without `LARP_LOG`: info, and in a diagnostics build the
/// debug lines of the layer's own crates (every target starting `larp`).
const DEFAULT: &str = if cfg!(feature = "diagnostics") {
    "info,larp=debug"
} else {
    "info"
};

fn ansi_enabled(stderr_is_terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    stderr_is_terminal && no_color.is_none_or(|v| v.is_empty())
}

pub fn init() {
    let filter = filter(
        std::env::var("LARP_LOG").ok(),
        std::env::var("RUST_LOG").ok(),
    );
    let core = GLOBAL_LOG
        .get_or_init(|| {
            let core = AsyncLogCore::new(StderrSink);
            let _ = core.start_worker();
            core
        })
        .clone();
    let writer = AsyncMakeWriter { core };
    let use_ansi = ansi_enabled(
        std::io::stderr().is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
    );
    if tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(use_ansi)
                .with_writer(writer),
        )
        .try_init()
        .is_ok()
    {
        install_flush_hooks();
    }
}

/// The filter `LARP_LOG`'s value asks for, else `RUST_LOG`'s, else
/// [`DEFAULT`]. Surrounding whitespace goes, as cmd keeps it (`set
/// LARP_LOG=info && ...` stores `"info "`, which the filter would read as a
/// target named `info `), and an empty value is as unset (the filter reads
/// it as no level at all, not even errors).
fn filter(larp: Option<String>, rust: Option<String>) -> EnvFilter {
    [larp, rust]
        .into_iter()
        .flatten()
        .map(|v| v.trim().to_owned())
        .find(|v| !v.is_empty())
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT))
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT, filter};
    use tracing_subscriber::filter::LevelFilter;

    fn read(larp: Option<&str>, rust: Option<&str>) -> String {
        filter(larp.map(str::to_owned), rust.map(str::to_owned)).to_string()
    }

    #[test]
    fn an_empty_value_is_as_unset() {
        assert_eq!(read(Some(""), None), DEFAULT);
        assert_eq!(read(Some("  "), None), DEFAULT);
        assert_eq!(read(Some(""), Some("warn")), "warn");
        let off = filter(Some(String::new()), None).max_level_hint();
        assert_ne!(
            off,
            Some(LevelFilter::OFF),
            "an empty LARP_LOG must not silence every line"
        );
    }

    #[test]
    fn the_spaces_cmd_keeps_are_not_part_of_the_filter() {
        assert_eq!(read(Some("info "), None), "info");
        assert_eq!(
            read(Some("larp_loader=trace,info "), None),
            "larp_loader=trace,info"
        );
        assert_eq!(read(None, Some(" debug\r")), "debug");
    }

    #[test]
    fn larp_log_wins_over_rust_log() {
        assert_eq!(read(Some("warn"), Some("trace")), "warn");
        assert_eq!(read(None, Some("trace")), "trace");
        assert_eq!(read(None, None), DEFAULT);
    }

    #[derive(Clone, Default)]
    struct CaptureSink {
        data: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        flushes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl CaptureSink {
        fn text(&self) -> String {
            String::from_utf8(self.data.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for CaptureSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.data.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn async_queue_enforces_line_and_byte_caps_and_batches_flush() {
        use super::{AsyncLogCore, MAX_QUEUED_BYTES, MAX_QUEUED_LINES};
        use std::sync::atomic::Ordering;

        let sink = CaptureSink::default();
        let core = AsyncLogCore::new(sink.clone());
        // Pretend worker is active without spawning it so lines accumulate deterministically.
        core.worker_alive.store(true, Ordering::Release);

        for i in 0..(MAX_QUEUED_LINES + 6) {
            core.enqueue(format!("line-{i}\n").into_bytes());
        }
        assert_eq!(sink.writes.load(Ordering::Relaxed), 0, "enqueue must not perform sink I/O");

        core.drain_and_flush(None);
        assert_eq!(sink.writes.load(Ordering::Relaxed), 1, "batch should flush in a single write");
        assert_eq!(sink.flushes.load(Ordering::Relaxed), 1);
        let out = sink.text();
        assert!(out.contains("line-0\n"));
        assert!(out.contains(&format!("line-{}\n", MAX_QUEUED_LINES - 1)));
        assert!(!out.contains(&format!("line-{MAX_QUEUED_LINES}\n")));
        assert!(out.contains("dropped 6 line(s)"));

        // Byte cap (2 MiB): two 1 MiB lines fit, the third is dropped and reported.
        let sink2 = CaptureSink::default();
        let core2 = AsyncLogCore::new(sink2.clone());
        core2.worker_alive.store(true, Ordering::Release);
        let half = vec![b'X'; MAX_QUEUED_BYTES / 2];
        core2.enqueue(half.clone());
        core2.enqueue(half.clone());
        core2.enqueue(vec![b'Y'; 16]);
        core2.drain_and_flush(None);
        let out2 = sink2.text();
        assert_eq!(out2.matches('X').count(), MAX_QUEUED_BYTES);
        assert!(!out2.contains('Y'));
        assert!(out2.contains("dropped 1 line(s)"));
    }

    #[test]
    fn error_events_drain_pending_queue_and_flush_synchronously_in_order() {
        use super::{AsyncLogCore, AsyncMakeWriter};
        use std::sync::atomic::Ordering;
        use tracing_subscriber::layer::SubscriberExt;

        let sink = CaptureSink::default();
        let core = AsyncLogCore::new(sink.clone());
        // No worker thread started: async INFO/WARN stay queued until ERROR triggers sync flush.
        core.worker_alive.store(true, Ordering::Release);
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_target(true)
                .with_writer(AsyncMakeWriter { core: core.clone() }),
        );

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("queued info before error");
            tracing::warn!("queued warn before error");
            assert!(
                sink.text().is_empty(),
                "info and warn must remain buffered in async queue"
            );
            tracing::error!("fatal crash line");
        });

        let out = sink.text();
        let p_info = out.find("queued info before error").expect("info drained before error");
        let p_warn = out.find("queued warn before error").expect("warn drained before error");
        let p_err = out.find("fatal crash line").expect("error flushed synchronously");
        assert!(p_info < p_warn && p_warn < p_err, "chronological order must be preserved: {out}");
        assert_eq!(sink.flushes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn background_worker_drains_concurrent_producers_cleanly() {
        use super::AsyncLogCore;

        let sink = CaptureSink::default();
        let core = AsyncLogCore::new(sink.clone());
        let handle = core.start_worker().expect("worker thread spawned");

        std::thread::scope(|s| {
            for t in 0..4 {
                let core = core.clone();
                s.spawn(move || {
                    for i in 0..50 {
                        core.enqueue(format!("t{t}-m{i}\n").into_bytes());
                    }
                });
            }
        });

        {
            let mut q = core.queue.lock().unwrap();
            q.shutdown = true;
            core.ready.notify_one();
        }
        handle.join().expect("worker exits cleanly");

        let out = sink.text();
        assert_eq!(out.lines().count(), 200);
        assert!(out.contains("t0-m0"));
        assert!(out.contains("t3-m49"));
    }

    #[test]
    fn ansi_gating_respects_terminal_and_no_color() {
        use super::ansi_enabled;
        use std::ffi::OsStr;

        assert!(ansi_enabled(true, None));
        assert!(ansi_enabled(true, Some(OsStr::new(""))));
        assert!(!ansi_enabled(true, Some(OsStr::new("1"))));
        assert!(!ansi_enabled(false, None));
        assert!(!ansi_enabled(false, Some(OsStr::new("1"))));
    }

    #[test]
    fn redirected_logs_emit_zero_ansi_escape_bytes() {
        use super::{AsyncLogCore, AsyncMakeWriter, ansi_enabled};
        use tracing_subscriber::layer::SubscriberExt;

        let sink = CaptureSink::default();
        let core = AsyncLogCore::new(sink.clone());
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(ansi_enabled(false, None))
                .with_writer(AsyncMakeWriter { core }),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("redirected info message");
            tracing::warn!("redirected warn message");
            tracing::error!("redirected error message");
        });
        let out = sink.text();
        assert!(out.contains("redirected info message"));
        assert!(out.contains("redirected error message"));
        assert!(
            !out.as_bytes().contains(&0x1B),
            "redirected logs must emit zero ANSI escape bytes: {out:?}"
        );
    }
}
