//! Normalized batches only. A full batch can leave RAM without holding the
//! usage writer lock or publishing a partial cursor. Unnamed files close on
//! every error path. No original log lines, titles or working paths.
use super::{File, ScanError};
use std::io::{self, BufReader, BufWriter, Seek, Write};

#[derive(Default)]
pub(super) struct Spool {
    writer: Option<BufWriter<File>>,
    chunks: usize,
}

impl Spool {
    pub fn push(&mut self, chunk: &(impl serde::Serialize + ?Sized)) -> Result<(), ScanError> {
        if self.writer.is_none() {
            self.writer = Some(BufWriter::new(tempfile::tempfile()?));
        }
        let writer = self.writer.as_mut().unwrap();
        serde_json::to_writer(&mut *writer, chunk).map_err(io::Error::other)?;
        writer.write_all(b"\n")?;
        self.chunks += 1;
        Ok(())
    }

    pub fn replay<T: serde::de::DeserializeOwned>(
        self,
        mut write: impl FnMut(T) -> rusqlite::Result<()>,
    ) -> Result<(), ScanError> {
        self.try_replay(|chunk| Ok(write(chunk)?))
    }

    pub fn try_replay<T: serde::de::DeserializeOwned>(
        self,
        mut write: impl FnMut(T) -> Result<(), ScanError>,
    ) -> Result<(), ScanError> {
        let Some(writer) = self.writer else {
            return Ok(());
        };
        let mut file = writer.into_inner().map_err(|e| e.into_error())?;
        file.rewind()?;
        let mut count = 0;
        for chunk in serde_json::Deserializer::from_reader(BufReader::new(file)).into_iter::<T>() {
            write(chunk.map_err(io::Error::other)?)?;
            count += 1;
        }
        if count != self.chunks {
            return Err(ScanError::File);
        }
        Ok(())
    }
}
