//! Read external SQLite databases without initializing a WAL in the source
//! directory. Never use immutable mode on a live WAL or ignore pending frames.
use rusqlite::{Connection, OpenFlags};
use std::fs::File;
use std::io::{self, Read};
use std::ops::Deref;
use std::path::{Path, PathBuf};

pub(crate) struct ExternalDb {
    db: Connection,
    // Keep the standalone file protected from writers until SQLite closes.
    _standalone: Option<File>,
    _isolated: Option<tempfile::TempDir>,
}

impl Deref for ExternalDb {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        &self.db
    }
}

impl ExternalDb {
    /// Never retain an immutable handle, an exclusive sharing guard or
    /// an isolated copy to observe changes in a live source.
    pub(crate) fn is_shared(&self) -> bool {
        self._standalone.is_none() && self._isolated.is_none()
    }
}

fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn standalone(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

fn unavailable(_: io::Error) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
        None,
    )
}

pub(crate) fn open(path: &Path) -> rusqlite::Result<ExternalDb> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE;
    let wal = companion(path, "-wal");
    let shm = companion(path, "-shm");
    let mut header = [0u8; 20];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(unavailable)?;
    if header[18..] != [2, 2] || (wal.is_file() && shm.is_file()) {
        // Normal locking and snapshot semantics for rollback journals and
        // active WALs, including data not checkpointed into the main file.
        return Ok(ExternalDb {
            db: Connection::open_with_flags(path, flags)?,
            _standalone: None,
            _isolated: None,
        });
    }
    let mut input = standalone(path).map_err(unavailable)?;
    if companion(path, "-journal")
        .try_exists()
        .map_err(unavailable)?
    {
        return Err(unavailable(io::ErrorKind::WouldBlock.into()));
    }
    if wal.try_exists().map_err(unavailable)? {
        // A transported / crash-recovered WAL may not have a shared-memory
        // index. Let SQLite rebuild it only in a private temporary directory.
        let mut frames = standalone(&wal).map_err(unavailable)?;
        let dir = tempfile::tempdir().map_err(unavailable)?;
        let snapshot = dir.path().join("snapshot.db");
        let copy = |f: &mut File, path: &Path| -> io::Result<()> {
            io::copy(f, &mut File::create_new(path)?)?;
            Ok(())
        };
        copy(&mut input, &snapshot).map_err(unavailable)?;
        copy(&mut frames, &companion(&snapshot, "-wal")).map_err(unavailable)?;
        return Ok(ExternalDb {
            db: Connection::open_with_flags(snapshot, flags)?,
            _standalone: None,
            _isolated: Some(dir),
        });
    }
    // Percent-encode the entire filename, including separators, so even
    // literal '?' or '%' characters cannot supply URI options.
    use std::fmt::Write;
    let mut uri = String::from("file:");
    for byte in path
        .to_str()
        .ok_or_else(|| rusqlite::Error::InvalidPath(path.into()))?
        .bytes()
    {
        write!(&mut uri, "%{byte:02X}").unwrap();
    }
    uri.push_str("?immutable=1");
    Ok(ExternalDb {
        db: Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)?,
        _standalone: Some(input),
        _isolated: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_wal_without_a_shared_index_stays_intact_and_visible() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live.db");
        let db = Connection::open(&live).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE messages(id INTEGER); INSERT INTO messages VALUES (11);",
        )
        .unwrap();
        let offline = temp.path().join("副本 sample.db");
        for suffix in ["", "-wal"] {
            std::fs::copy(companion(&live, suffix), companion(&offline, suffix)).unwrap();
        }
        let frames = std::fs::read(companion(&offline, "-wal")).unwrap();
        let copy = open(&offline).unwrap();
        assert_eq!(
            copy.query_row("SELECT id FROM messages", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            11
        );
        assert!(
            copy.execute("INSERT INTO messages VALUES (12)", [])
                .is_err()
        );
        drop(copy);
        assert_eq!(std::fs::read(companion(&offline, "-wal")).unwrap(), frames);
        assert!(!companion(&offline, "-shm").exists());
    }
}
