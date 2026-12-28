//! User-initiated file operations run separately from both report and import work.
use super::{Backend, DATABASE_NAME, Update};
use crate::domain::{ExportKind, Query, ReportVersion};
use crate::i18n::t;
use crate::store::{backup, export};
use std::{
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
};

pub enum DataJob {
    ReviewDirectory {
        version: ReportVersion,
        review: crate::store::analysis::DirectoryReview,
    },
    Backup(PathBuf),
    Restore(PathBuf),
    CancelRestore,
    Export {
        destination: PathBuf,
        query: Query,
        version: ReportVersion,
        kind: ExportKind,
    },
}

pub(super) struct Files {
    directory: PathBuf,
    restore: Option<Result<String, String>>,
    active: Option<JoinHandle<()>>,
}

impl Files {
    pub(super) fn open(directory: PathBuf) -> Self {
        let db = directory.join(DATABASE_NAME);
        // The desktop already owns the single-instance lock. No live
        // connections, readers or sync workers have been started at this point.
        let restore = backup::pending(&db).then(|| {
            backup::apply_pending(&db).map(|original| match original {
                Some(path) => t::restore_original(path.display()),
                None => t::restored().to_owned(),
            })
        });
        Self {
            directory,
            restore,
            active: None,
        }
    }

    pub(super) fn restored(&self) -> bool {
        matches!(self.restore, Some(Ok(_)))
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        // Never abandon a snapshot publication because the last window closed.
        if let Some(handle) = self.active.take() {
            let _ = handle.join();
        }
    }
}

impl Backend {
    pub fn data_directory(&self) -> &Path {
        &self.data.directory
    }
    pub fn restore_status(&self) -> Option<&Result<String, String>> {
        self.data.restore.as_ref()
    }
    pub fn restore_pending(&self) -> bool {
        backup::pending(&self.data.directory.join(DATABASE_NAME))
    }
    pub fn database_bytes(&self) -> u64 {
        [DATABASE_NAME, &format!("{DATABASE_NAME}-wal")]
            .iter()
            .filter_map(|name| {
                self.data
                    .directory
                    .join(name)
                    .metadata()
                    .ok()
                    .map(|m| m.len())
            })
            .sum()
    }

    pub fn run_data_job(&mut self, job: DataJob) -> Result<(), String> {
        if self
            .data
            .active
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return Err(t::job_busy().into());
        }
        if let DataJob::ReviewDirectory { version, review } = job {
            return self.requests.review(version, review);
        }
        let db = self.data.directory.join(DATABASE_NAME);
        let updates = self.preferences.updates.clone();
        let language = self.language();
        self.data.active = Some(
            thread::Builder::new()
                .name("litetoken-files".to_owned())
                .spawn(move || {
                    language.activate();
                    let result = match job {
                        DataJob::ReviewDirectory { .. } => unreachable!(),
                        DataJob::Backup(path) => {
                            backup::create(&db, &path).map(|()| t::backup_saved(path.display()))
                        }
                        DataJob::Restore(path) => {
                            backup::stage_restore(&db, &path).map(|()| t::restore_ready().into())
                        }
                        DataJob::CancelRestore => {
                            backup::cancel(&db).map(|()| t::restore_cancelled().into())
                        }
                        DataJob::Export {
                            destination,
                            query,
                            version,
                            kind,
                        } => export::csv(&db, &destination, &query, version, kind).map(|rows| {
                            t::exported(t::export_rows(&rows.to_string()), destination.display())
                        }),
                    };
                    updates.publish(Update::DataFinished(result));
                })
                .map_err(|_| t::job_error().to_owned())?,
        );
        Ok(())
    }
}
