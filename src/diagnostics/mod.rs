//! Best-effort, process-local instrumentation for the optional trial build.
//! The queue accepts only typed, bounded events, never application objects,
//! paths, identifiers from logs, query text or error messages.
mod observations;
mod resources;
mod storage;

use serde::Serialize;
use std::path::Path;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed},
    mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::app::ReportTarget;
pub(crate) use observations::{Read, Sync, cache_hit, maintained, source};

const SAMPLE: Duration = Duration::from_secs(60);
const FLUSH: Duration = Duration::from_secs(5);

static SENDER: OnceLock<SyncSender<Record>> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(false);
static WINDOWS: AtomicU8 = AtomicU8::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Start {
        version: &'static str,
        previous_unclosed: bool,
    },
    Exit {
        dropped: u64,
    },
    Resource {
        sample: resources::Sample,
    },
    Window {
        surface: &'static str,
        open: bool,
    },
    Ui {
        activity: UiActivity,
        us: u64,
        request: Option<u64>,
    },
    Fault {
        area: &'static str,
    },
    SyncStart {
        sync: u64,
        mode: &'static str,
    },
    UsageReady {
        sync: u64,
        elapsed_us: u64,
    },
    Source {
        sync: u64,
        source: &'static str,
        elapsed_us: u64,
        found: bool,
        files: u64,
        compressed: u64,
        changes: usize,
        skipped: u64,
        io_errors: u64,
        conflicts: u64,
    },
    Maintenance {
        sync: u64,
        elapsed_us: u64,
        hours: Option<usize>,
        rebuilt_utc_hours: Option<(i64, i64)>,
    },
    SyncEnd {
        sync: u64,
        full: bool,
        elapsed_us: u64,
        outcome: &'static str,
        changes: Option<usize>,
    },
    Query {
        read: Read,
    },
    Totals {
        point: observations::Point,
    },
    CacheReleased,
    #[cfg(windows)]
    IdleTrim {
        before: Option<(usize, usize)>,
        after: Option<(usize, usize)>,
    },
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UiActivity {
    MainOpen,
    TrayOpen,
    Overview,
    Analysis,
    Composition,
    Comparison,
    Details,
    Settings,
    MainResults,
    TrayResults,
    TrayFresh,
    ManualMain,
    ManualTray,
}

#[derive(Serialize)]
struct Record {
    at_ms: u64,
    #[serde(flatten)]
    event: Event,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn active() -> bool {
    ENABLED.load(Relaxed)
}

fn send(event: Event) {
    if active()
        && let Some(sender) = SENDER.get()
    {
        match sender.try_send(Record {
            at_ms: now_ms(),
            event,
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                DROPPED.fetch_add(1, Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => ENABLED.store(false, Relaxed),
        }
    }
}

pub fn window(target: ReportTarget, open: bool) {
    if !active() {
        return;
    }
    let (bit, surface) = match target {
        ReportTarget::Main => (1, "main"),
        ReportTarget::Quick => (2, "tray"),
    };
    if open {
        WINDOWS.fetch_or(bit, Relaxed);
    } else {
        WINDOWS.fetch_and(!bit, Relaxed);
    }
    send(Event::Window { surface, open });
}

pub fn ui(activity: UiActivity, since: Instant, request: Option<u64>) {
    send(Event::Ui {
        activity,
        us: since.elapsed().as_micros() as u64,
        request,
    });
}

pub(crate) fn fault(area: &'static str) {
    send(Event::Fault { area });
}

pub fn cache_released() {
    send(Event::CacheReleased);
}

#[cfg(windows)]
pub fn trim(action: impl FnOnce()) {
    if !active() {
        action();
        return;
    }
    let before = resources::memory();
    action();
    send(Event::IdleTrim {
        before,
        after: resources::memory(),
    });
}

/// Only the desktop instance that acquired the instance lock owns a trial.
/// Neither the UI thread nor the database workers wait for a file write.
pub struct Guard(Receiver<()>);

pub fn start(directory: &Path) -> Option<Guard> {
    let (tx, rx) = mpsc::sync_channel(64);
    let (done, completion) = mpsc::sync_channel(1);
    SENDER.set(tx).ok()?;
    let root = directory.to_owned();
    let started = now_ms();
    ENABLED.store(true, Relaxed);
    let spawned = std::thread::Builder::new()
        .name("litetoken-diagnostics".into())
        .spawn(move || {
            if let Ok(Some(log)) = storage::Log::open(&root, started) {
                let _ = record_loop(log, started, &rx);
            }
            ENABLED.store(false, Relaxed);
            let _ = done.try_send(());
        });
    if spawned.is_err() {
        ENABLED.store(false, Relaxed);
        return None;
    }
    Some(Guard(completion))
}

impl Drop for Guard {
    fn drop(&mut self) {
        if ENABLED.swap(false, Relaxed) {
            // Wake an idle writer. A full channel will wake it on its own.
            if let Some(sender) = SENDER.get() {
                let _ = sender.try_send(Record {
                    at_ms: now_ms(),
                    event: Event::Exit { dropped: 0 },
                });
            }
            let _ = self.0.recv_timeout(Duration::from_millis(300));
        }
    }
}

fn record_loop(mut log: storage::Log, started: u64, rx: &Receiver<Record>) -> std::io::Result<()> {
    let mut sampler = resources::Sampler::default();
    let mut recent = observations::Recent::default();
    let initial = Record {
        at_ms: started,
        event: Event::Start {
            version: env!("CARGO_PKG_VERSION"),
            previous_unclosed: log.unclean,
        },
    };
    log.append(started, &initial)?;
    let mut sample_at = Instant::now();
    let mut flush_at = None;
    while let Some(left) = log.remaining(now_ms()) {
        let now = Instant::now();
        if now >= sample_at {
            let at_ms = now_ms();
            let sample = sampler.sample(WINDOWS.load(Relaxed), at_ms.saturating_sub(started));
            log.append(
                at_ms,
                &Record {
                    at_ms,
                    event: Event::Resource { sample },
                },
            )?;
            sample_at = now + SAMPLE;
            flush_at = Some(now);
        }
        if log.full_batch() || flush_at.is_some_and(|at| at <= now) {
            log.flush(now_ms())?;
            flush_at = None;
        }
        let next = flush_at.unwrap_or(sample_at).min(sample_at);
        let delay = if active() {
            left.min(next.saturating_duration_since(Instant::now()))
        } else {
            Duration::ZERO
        };
        match rx.recv_timeout(delay) {
            Ok(Record {
                event: Event::Exit { .. },
                ..
            })
            | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) if !active() => break,
            Err(RecvTimeoutError::Timeout) => continue,
            Ok(record) => {
                if let Event::Totals { point } = &record.event
                    && !recent.changed(point)
                {
                    continue;
                }
                log.append(record.at_ms, &record)?;
                flush_at.get_or_insert_with(|| Instant::now() + FLUSH);
            }
        }
    }
    let at_ms = now_ms();
    if log.remaining(at_ms).is_some() {
        log.append(
            at_ms,
            &Record {
                at_ms,
                event: Event::Exit {
                    dropped: DROPPED.load(Relaxed),
                },
            },
        )?;
        log.flush(at_ms)?;
    }
    Ok(())
}
