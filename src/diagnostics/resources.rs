//! Sample only this process. Null means the OS counter was unavailable.
use serde::Serialize;
use std::time::Instant;

#[derive(Serialize, Default)]
pub(super) struct Sample {
    working_bytes: Option<usize>,
    private_bytes: Option<usize>,
    handles: Option<u32>,
    threads: Option<u32>,
    cpu_us: Option<u64>,
    interval_ms: Option<u64>,
    cpu_percent: Option<f64>,
    main_open: bool,
    tray_open: bool,
    uptime_ms: u64,
}

#[derive(Default)]
pub(super) struct Sampler(Option<(Instant, u64)>);

impl Sampler {
    pub(super) fn sample(&mut self, windows: u8, uptime_ms: u64) -> Sample {
        let mut sample = Sample {
            uptime_ms,
            main_open: windows & 1 != 0,
            tray_open: windows & 2 != 0,
            ..Default::default()
        };
        #[cfg(windows)]
        read_process(&mut sample);
        if let Some(cpu) = sample.cpu_us {
            let now = Instant::now();
            if let Some((at, previous)) = self.0.replace((now, cpu))
                && let Some(delta) = cpu.checked_sub(previous)
            {
                let interval = now.duration_since(at);
                sample.interval_ms = Some(interval.as_millis() as u64);
                if interval.as_micros() > 0 {
                    sample.cpu_percent =
                        Some((delta as f64 * 1e6 / interval.as_micros() as f64).round() / 1e4);
                }
            }
        }
        sample
    }
}

#[cfg(windows)]
pub(super) fn memory() -> Option<(usize, usize)> {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::GetCurrentProcess,
    };
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of_val(&counters) as u32;
    counters.cb = size;
    // SAFETY: counters is an initialized extended buffer; only our own process is read.
    let ok =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut counters).cast(), size) };
    (ok != 0).then_some((counters.WorkingSetSize, counters.PrivateUsage))
}

#[cfg(windows)]
fn read_process(sample: &mut Sample) {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            Diagnostics::ProcessSnapshotting::*,
            Threading::{GetCurrentProcess, GetProcessHandleCount, GetProcessTimes},
        },
    };
    // SAFETY: all buffers are local, initialized and correctly sized. The
    // process pseudo-handle is borrowed. No thread contexts or memory copies.
    unsafe {
        let process = GetCurrentProcess();
        if let Some((working, private)) = memory() {
            sample.working_bytes = Some(working);
            sample.private_bytes = Some(private);
        }
        let mut handles = 0;
        if GetProcessHandleCount(process, &mut handles) != 0 {
            sample.handles = Some(handles);
        }
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        if GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) != 0 {
            let ticks =
                |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
            sample.cpu_us = Some(ticks(kernel).saturating_add(ticks(user)) / 10);
        }
        let mut snapshot = std::ptr::null_mut();
        if PssCaptureSnapshot(process, PSS_CAPTURE_THREADS, 0, &mut snapshot) == 0 {
            let mut info = PSS_THREAD_INFORMATION::default();
            let result = PssQuerySnapshot(
                snapshot,
                PSS_QUERY_THREAD_INFORMATION,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
            );
            PssFreeSnapshot(process, snapshot);
            if result == 0 {
                sample.threads = Some(info.ThreadsCaptured);
            }
        }
    }
}
