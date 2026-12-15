//! A cheap reason to reuse a previously verified prefix. A timestamp alone
//! cannot distinguish an in-place rewrite followed by a restored mtime.
use std::fs::File;
use std::time::{SystemTime, UNIX_EPOCH};

// Memory-mapped writes can escape both ChangeTime and the file USN.
// Bound trust across restarts; a manual check always bypasses this shortcut.
const MAX_AGE: u64 = 24 * 60 * 60;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn verified(stamp: &str) -> String {
    format!("{}@{stamp}", now())
}

pub(super) fn reusable(saved: &str, stamp: &str) -> bool {
    reusable_at(saved, stamp, now())
}

fn reusable_at(saved: &str, stamp: &str, time: u64) -> bool {
    let Some((verified, old)) = saved.split_once('@') else {
        return false;
    };
    old == stamp
        && verified
            .parse::<u64>()
            .ok()
            .and_then(|start| time.checked_sub(start))
            .is_some_and(|age| age < MAX_AGE)
}

#[cfg(windows)]
pub(super) fn stamp(file: &File) -> Option<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    use windows_sys::Win32::System::{
        IO::DeviceIoControl,
        Ioctl::{FSCTL_READ_FILE_USN_DATA, READ_FILE_USN_DATA, USN_RECORD_V2},
    };

    let handle = file.as_raw_handle();
    let mut basic = FILE_BASIC_INFO::default();
    let mut record = [0u64; 128];
    let mut length = 0;
    let versions = READ_FILE_USN_DATA {
        MinMajorVersion: 2,
        MaxMajorVersion: 2,
    };
    // Query just this open, read-only file. No volume handle or journal
    // management is needed. Unsupported filesystems use content validation.
    // SAFETY: the handle is borrowed from file. Both calls are synchronous
    // and the writable buffers have the exact sizes supplied to Windows.
    unsafe {
        if GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic).cast(),
            size_of_val(&basic) as u32,
        ) == 0
            || basic.ChangeTime <= 0
            || DeviceIoControl(
                handle,
                FSCTL_READ_FILE_USN_DATA,
                (&raw const versions).cast(),
                size_of_val(&versions) as u32,
                record.as_mut_ptr().cast(),
                size_of_val(&record) as u32,
                &mut length,
                std::ptr::null_mut(),
            ) == 0
            || (length as usize) < std::mem::offset_of!(USN_RECORD_V2, FileName)
        {
            return None;
        }
    }
    // SAFETY: the initialized u64 array is aligned and large enough for
    // the fixed header. No variable-length path information is retained.
    let header = unsafe { &*record.as_ptr().cast::<USN_RECORD_V2>() };
    if header.MajorVersion != 2 || header.Usn <= 0 {
        return None;
    }
    Some(format!(
        "w1:{}:{:x}:{:x}:{:x}:{:x}",
        super::rollouts::file_id(file)?,
        file.metadata().ok()?.len(),
        basic.LastWriteTime,
        basic.ChangeTime,
        header.Usn
    ))
}

#[cfg(unix)]
pub(super) fn stamp(file: &File) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    // Coarse clocks may report the same change time for adjacent edits.
    if meta.ctime_nsec() == 0 {
        return None;
    }
    Some(format!(
        "u1:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    ))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn stamp(_: &File) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_or_future_stamps_cannot_hide_unreported_writes() {
        assert!(reusable_at("100@a", "a", 100 + MAX_AGE - 1));
        assert!(!reusable_at("100@a", "a", 100 + MAX_AGE));
        assert!(!reusable_at("100@a", "a", 99));
        assert!(!reusable_at("100@a", "b", 100));
        assert!(!reusable_at("a", "a", 100));
    }

    #[test]
    fn equal_size_rewrite_with_restored_mtime_never_reuses_a_trusted_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("变更 时间.txt");
        std::fs::write(&path, b"same - OLD - ends").unwrap();
        let original = File::open(&path).unwrap();
        let mtime = original.metadata().unwrap().modified().unwrap();
        let before = stamp(&original);
        assert_eq!(before, stamp(&original));
        std::fs::write(&path, b"same - NEW - ends").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let after = stamp(&File::open(&path).unwrap());
        eprintln!(
            "change marker available: {}",
            before.is_some() && after.is_some()
        );
        if let Some(before) = before {
            assert_ne!(after, Some(before));
        }
    }
}
