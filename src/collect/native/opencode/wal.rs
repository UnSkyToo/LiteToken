//! Narrow fast path for OpenCode bookkeeping commits. SQLite remains the
//! authority for the snapshot. If a WAL boundary, identity or page owner
//! cannot be proved, fall back to checking the message stream.
//! https://sqlite.org/walformat.html and https://sqlite.org/fileformat2.html#walformat
use super::{Connection, File, Path, Read, Seek, version};
use std::io::SeekFrom;

const MAX_FRAMES: u32 = 128;
const MAX_LEAVES: usize = 4096;

fn sidecar(path: &Path, suffix: &str) -> Option<File> {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    File::open(name).ok()
}

#[derive(PartialEq)]
pub(super) struct Identity {
    base: String,
    shm: String,
    wal: String,
    change: String,
}

pub(super) fn identity(path: &Path) -> Option<Identity> {
    let shm = super::super::file_id(&sidecar(path, "-shm")?)?;
    let wal = sidecar(path, "-wal")?;
    Some(Identity {
        shm,
        wal: super::super::file_id(&wal)?,
        change: super::super::change_stamp(&wal)?,
        base: super::super::change_stamp(&File::open(path).ok()?)?,
    })
}

impl Identity {
    pub(super) fn same_files(&self, other: &Self) -> bool {
        self.base == other.base && self.wal == other.wal && self.shm == other.shm
    }
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

// WAL frame words are big-endian. The rolling checksum's input order
// depends on the magic number, while the shared index uses native order.
fn checksum(bytes: &[u8], big: bool, mut s: [u32; 2]) -> [u32; 2] {
    let read = if big {
        u32::from_be_bytes
    } else {
        u32::from_le_bytes
    };
    for pair in bytes.as_chunks::<8>().0 {
        s[0] = s[0]
            .wrapping_add(read(pair[..4].try_into().unwrap()))
            .wrapping_add(s[1]);
        s[1] = s[1]
            .wrapping_add(read(pair[4..].try_into().unwrap()))
            .wrapping_add(s[0]);
    }
    s
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Boundary {
    page_size: u32,
    frames: u32,
    pages: u32,
    salts: [u8; 8],
    sum: [u32; 2],
}

impl Boundary {
    pub(super) fn read(path: &Path) -> Option<Self> {
        let mut h = [0; 96];
        sidecar(path, "-shm")?.read_exact(&mut h).ok()?;
        let native = |i: usize| u32::from_ne_bytes(h[i..i + 4].try_into().unwrap());
        if h[..48] != h[48..]
            || native(0) != 3_007_000
            || h[12] != 1
            || checksum(&h[..40], cfg!(target_endian = "big"), [0; 2]) != [native(40), native(44)]
        {
            return None;
        }
        let page_size = match u16::from_ne_bytes([h[14], h[15]]) {
            1 => 65536,
            n if n >= 512 && n.is_power_of_two() => u32::from(n),
            _ => return None,
        };
        Some(Self {
            page_size,
            frames: native(16),
            pages: native(20),
            salts: h[32..40].try_into().unwrap(),
            sum: [native(24), native(28)],
        })
    }

    // Check the contiguous suffix, including every intermediate commit.
    // An uncommitted tail is never used as a new boundary.
    fn only_leaves(self, path: &Path, next: Self, leaves: &[u32]) -> Option<()> {
        if self.frames == 0
            || !(1..=MAX_FRAMES).contains(&next.frames.checked_sub(self.frames)?)
            || self.salts != next.salts
            || self.page_size != next.page_size
            || self.pages != next.pages
        {
            return None;
        }
        let mut wal = sidecar(path, "-wal")?;
        let mut h = [0; 32];
        wal.read_exact(&mut h).ok()?;
        let big = match word(&h) {
            0x377f0682 => false,
            0x377f0683 => true,
            _ => return None,
        };
        if word(&h[4..]) != 3_007_000
            || word(&h[8..]) != self.page_size
            || h[16..24] != self.salts
            || checksum(&h[..24], big, [0; 2]) != [word(&h[24..]), word(&h[28..])]
        {
            return None;
        }
        let offset = 32 + u64::from(self.frames - 1) * (24 + u64::from(self.page_size));
        wal.seek(SeekFrom::Start(offset)).ok()?;
        let mut frame = [0; 24];
        wal.read_exact(&mut frame).ok()?;
        if frame[8..16] != self.salts
            || word(&frame[4..]) != self.pages
            || [word(&frame[16..]), word(&frame[20..])] != self.sum
        {
            return None;
        }
        wal.seek(SeekFrom::Current(i64::from(self.page_size)))
            .ok()?;
        let mut page = vec![0; self.page_size as usize];
        let mut sum = self.sum;
        for _ in self.frames..next.frames {
            wal.read_exact(&mut frame).ok()?;
            let size = word(&frame[4..]);
            let number = word(&frame);
            if number <= 1
                || number > self.pages
                || frame[8..16] != self.salts
                || (size != 0 && size != self.pages)
                || leaves.binary_search(&number).is_err()
            {
                return None;
            }
            wal.read_exact(&mut page).ok()?;
            sum = checksum(&frame[..8], big, sum);
            sum = checksum(&page, big, sum);
            if sum != [word(&frame[16..]), word(&frame[20..])] {
                return None;
            }
        }
        (sum == next.sum && word(&frame[4..]) == self.pages).then_some(())
    }
}

fn kv_leaves(db: &Connection) -> Option<Vec<u32>> {
    let mut stmt = db
        .prepare(
            "SELECT pageno FROM dbstat('main')
        WHERE name='kv' AND pagetype='leaf'
          AND EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='kv')
          AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='dbstat' COLLATE NOCASE)
        LIMIT ?1",
        )
        .ok()?;
    let mut leaves = stmt
        .query_map([MAX_LEAVES as i64 + 1], |r| r.get::<_, u32>(0))
        .ok()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .ok()?;
    if leaves.is_empty() || leaves.len() > MAX_LEAVES {
        return None;
    }
    leaves.sort_unstable();
    Some(leaves)
}

pub(super) struct KvProof {
    boundary: Boundary,
    leaves: Vec<u32>,
}

impl KvProof {
    pub(super) fn capture(db: &Connection, path: &Path, before: Option<Boundary>) -> Option<Self> {
        let boundary = before?;
        let leaves = kv_leaves(db)?;
        (Boundary::read(path) == before).then_some(Self { boundary, leaves })
    }

    pub(super) fn advance(&mut self, db: &Connection, path: &Path, expected: i64) -> Option<()> {
        let next = Boundary::read(path)?;
        self.boundary.only_leaves(path, next, &self.leaves)?;
        if kv_leaves(db)? != self.leaves
            || Boundary::read(path)? != next
            || version(db)? != expected
        {
            return None;
        }
        self.boundary = next;
        Some(())
    }
}
