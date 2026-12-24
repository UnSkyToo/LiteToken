//! Storage belongs exclusively to the diagnostic worker. The consent window
//! survives restarts and removing the log folder never extends it.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

const LIMIT: u64 = 20 * 1024 * 1024;
const LIFETIME_MS: u64 = 14 * 24 * 60 * 60 * 1000;
const TRIAL: &str = "diagnostics-trial.json";
const RUNNING: &str = ".running";

#[derive(Serialize, Deserialize)]
struct Trial {
    started_at_ms: u64,
    expires_at_ms: u64,
}

impl Trial {
    fn open(root: &Path, now: u64) -> io::Result<Self> {
        let marker = root.join(TRIAL);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
        {
            Ok(mut file) => {
                let trial = Self {
                    started_at_ms: now,
                    expires_at_ms: now
                        .checked_add(LIFETIME_MS)
                        .ok_or(io::ErrorKind::InvalidData)?,
                };
                serde_json::to_writer(&mut file, &trial)?;
                file.sync_all()?;
                Ok(trial)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                check_path(&marker)?;
                // Truncated or edited markers fail closed. Never create a new
                // start time on a read error.
                let file = File::open(marker)?;
                if file.metadata()?.len() > 512 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let trial: Self = serde_json::from_reader(file.take(513))?;
                if trial.expires_at_ms.checked_sub(trial.started_at_ms) != Some(LIFETIME_MS) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(trial)
            }
            Err(e) => Err(e),
        }
    }

    fn remaining(&self, now: u64) -> Option<Duration> {
        (self.started_at_ms..self.expires_at_ms)
            .contains(&now)
            .then(|| Duration::from_millis(self.expires_at_ms - now))
    }
}

fn check_path(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    if meta.is_symlink() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

// Reject UNC paths, mapped network volumes, junctions and symbolic links.
fn local_directory(root: &Path) -> io::Result<()> {
    if !root.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let Some(Component::Prefix(prefix)) = root.components().next() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let Prefix::Disk(drive) = prefix.kind() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let volume = [u16::from(drive), 58, 92, 0];
        // SAFETY: volume is a NUL-terminated drive root. Removable, fixed and RAM drives only.
        if !matches!(unsafe { GetDriveTypeW(volume.as_ptr()) }, 2 | 3 | 6) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    for path in root.ancestors() {
        check_path(path)?;
    }
    Ok(())
}

pub(super) struct Log {
    folder: PathBuf,
    trial: Trial,
    deadline: Instant,
    written: u64,
    day: Option<chrono::NaiveDate>,
    pending: Vec<u8>,
    pub(super) unclean: bool,
}

impl Log {
    pub(super) fn open(root: &Path, now: u64) -> io::Result<Option<Self>> {
        local_directory(root)?;
        let folder = root.join("diagnostics");
        if folder.try_exists()? {
            check_path(&folder)?;
            if folder.join("STOP").try_exists()? || !root.join(TRIAL).try_exists()? {
                return Ok(None);
            }
        }
        let trial = Trial::open(root, now)?;
        let Some(left) = trial.remaining(now) else {
            return Ok(None);
        };
        let deadline = Instant::now() + left;
        if !folder.try_exists()? {
            fs::create_dir(&folder)?;
        }
        check_path(&folder)?;
        let mut written = root.join(TRIAL).metadata()?.len();
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            written = written.saturating_add(entry.metadata()?.len());
            if written >= LIMIT {
                return Ok(None);
            }
        }
        let running = folder.join(RUNNING);
        let unclean = running.try_exists()?;
        if unclean {
            check_path(&running)?;
        } else {
            File::create_new(&running)?;
        }
        Ok(Some(Self {
            folder,
            trial,
            deadline,
            written,
            day: None,
            pending: Vec::with_capacity(8192),
            unclean,
        }))
    }

    pub(super) fn remaining(&self, now: u64) -> Option<Duration> {
        let left = self.deadline.checked_duration_since(Instant::now())?;
        Some(left.min(self.trial.remaining(now)?))
    }

    pub(super) fn append(&mut self, at: u64, record: &impl Serialize) -> io::Result<()> {
        let day = DateTime::from_timestamp_millis(at as i64)
            .ok_or(io::ErrorKind::InvalidData)?
            .with_timezone(&Local)
            .date_naive();
        if self.day != Some(day) {
            self.flush(super::now_ms())?;
            self.day = Some(day);
        }
        let start = self.pending.len();
        serde_json::to_writer(&mut self.pending, record)?;
        self.pending.push(b'\n');
        if self.written.saturating_add(self.pending.len() as u64) > LIMIT {
            self.pending.truncate(start);
            self.flush(super::now_ms())?;
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(())
    }

    pub(super) fn full_batch(&self) -> bool {
        self.pending.len() >= 8192
    }

    pub(super) fn flush(&mut self, now: u64) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        check_path(&self.folder)?;
        if self.remaining(now).is_none() || self.folder.join("STOP").try_exists()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let day = self.day.ok_or(io::ErrorKind::InvalidData)?;
        let path = self.folder.join(format!("{day}.jsonl"));
        if path.try_exists()? {
            check_path(&path)?;
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let mut file = options.open(path)?;
        file.write_all(&self.pending)?;
        self.written += self.pending.len() as u64;
        self.pending.clear();
        Ok(())
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        if check_path(&self.folder).is_ok() {
            let _ = fs::remove_file(self.folder.join(RUNNING));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::now_ms;
    use super::*;

    #[test]
    fn deadline_survives_restart_and_discarded_logs_and_stops_mid_run() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = now_ms();
        let mut log = Log::open(root, now).unwrap().unwrap();
        let marker = fs::read(root.join(TRIAL)).unwrap();
        let end = now + LIFETIME_MS;
        assert_eq!(log.trial.expires_at_ms, end);
        assert!(log.remaining(now - 1).is_none());
        assert!(log.remaining(end - 1).is_some());
        log.append(now, &1).unwrap();
        log.flush(now).unwrap();
        let bytes = log.written;
        log.append(now, &2).unwrap();
        assert!(log.flush(end).is_err());
        assert_eq!(log.written, bytes);
        drop(log);
        let earlier = Log::open(root, end - 1).unwrap().unwrap();
        assert_eq!(earlier.trial.started_at_ms, now);
        drop(earlier);
        fs::remove_dir_all(root.join("diagnostics")).unwrap();
        assert!(Log::open(root, end).unwrap().is_none());
        assert!(Log::open(root, end + 1).unwrap().is_none());
        assert_eq!(fs::read(root.join(TRIAL)).unwrap(), marker);
        assert!(!root.join("diagnostics").exists());
    }

    #[test]
    fn full_or_invalid_storage_cannot_restart_or_extend_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = now_ms();
        let mut log = Log::open(root, now).unwrap().unwrap();
        let folder = log.folder.clone();
        let bytes = LIMIT - log.written - 2;
        File::create(folder.join("old.jsonl"))
            .unwrap()
            .set_len(bytes)
            .unwrap();
        log.written += bytes;
        log.append(now, &1).unwrap();
        assert!(log.append(now, &2).is_err());
        assert_eq!(log.written, LIMIT);
        drop(log);
        assert!(Log::open(root, now).unwrap().is_none());
        fs::write(root.join(TRIAL), b"{}").unwrap();
        assert!(Log::open(root, now).is_err());
        assert_eq!(fs::read(root.join(TRIAL)).unwrap(), b"{}");
    }

    #[test]
    fn stop_marker_and_io_failure_prevent_pending_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = now_ms();
        let mut log = Log::open(root, now).unwrap().unwrap();
        log.append(now, &42).unwrap();
        let stop = log.folder.join("STOP");
        fs::write(&stop, b"").unwrap();
        assert!(log.flush(now).is_err());
        drop(log);
        assert!(Log::open(root, now).unwrap().is_none());
        fs::remove_file(stop).unwrap();
        let mut log = Log::open(root, now).unwrap().unwrap();
        log.append(now, &42).unwrap();
        fs::create_dir(log.folder.join(format!("{}.jsonl", log.day.unwrap()))).unwrap();
        assert!(log.flush(now).is_err());
    }

    #[test]
    fn rotates_daily_and_preserves_an_interrupted_sessions_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("中文 路径");
        fs::create_dir(&root).unwrap();
        let now = now_ms();
        let mut log = Log::open(&root, now).unwrap().unwrap();
        assert!(!log.unclean);
        log.append(now, &1).unwrap();
        let first = log.day.unwrap();
        log.append(now + 48 * 3600 * 1000, &2).unwrap();
        log.flush(now).unwrap();
        let second = log.day.unwrap();
        assert_ne!(first, second);
        let folder = log.folder.clone();
        drop(log);
        assert_eq!(
            fs::read(folder.join(format!("{first}.jsonl"))).unwrap(),
            b"1\n"
        );
        assert_eq!(
            fs::read(folder.join(format!("{second}.jsonl"))).unwrap(),
            b"2\n"
        );
        assert!(!folder.join(RUNNING).exists());
        fs::write(folder.join(RUNNING), b"").unwrap();
        assert!(Log::open(&root, now).unwrap().unwrap().unclean);
    }
}
