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
    #[cfg(test)]
    pub(super) before_export_publish: Option<Box<dyn FnOnce() + Send>>,
}

impl Files {
    pub(super) fn open(directory: PathBuf) -> Self {
        let db = directory.join(DATABASE_NAME);
        // The desktop already owns the single-instance lock. No live
        // connections, readers or sync workers have been started at this point.
        let restore = backup::pending(&db).then(|| {
            // An older backup may share the current database_id. Retire the
            // receipt before switching, even if we exit before the first sync.
            let state = directory.join(super::settings::SYNC_STATE_NAME);
            let previous = if state.is_file() {
                let temp = tempfile::NamedTempFile::new_in(&directory)
                    .map_err(t::backup_io)?
                    .into_temp_path();
                std::fs::rename(&state, &temp).map_err(t::backup_io)?;
                Some(temp)
            } else {
                None
            };
            let result = backup::apply_pending(&db);
            if result.is_err()
                && let Some(temp) = previous
            {
                let path = temp.keep().map_err(|error| t::backup_io(error.error))?;
                std::fs::rename(path, state).map_err(t::backup_io)?;
            }
            result.map(|original| match original {
                Some(path) => t::restore_original(path.display()),
                None => t::restored().to_owned(),
            })
        });
        Self {
            directory,
            restore,
            active: None,
            #[cfg(test)]
            before_export_publish: None,
        }
    }

    pub(super) fn restored(&self) -> bool {
        matches!(self.restore, Some(Ok(_)))
    }

    pub(super) fn wait_for_job(&mut self) {
        if let Some(handle) = self.active.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        // Never abandon a snapshot publication because the last window closed.
        self.wait_for_job();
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
        let (language, stale_export) = {
            let settings = self.settings.lock().unwrap();
            let stale = matches!(&job, DataJob::Export { version, .. }
                if version.review_luna != settings.preferences.codex_review_luna);
            (settings.preferences.language, stale)
        };
        let settings = self.settings.clone();
        let pricing_commit = self.preferences.pricing_commit.clone();
        #[cfg(test)]
        let mut before_publish = self.data.before_export_publish.take();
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
                        DataJob::Export { .. } if stale_export => Err(t::export_stale().into()),
                        DataJob::Export {
                            destination,
                            query,
                            version,
                            kind,
                        } => export::csv_with_publish_guard(
                            &db,
                            &destination,
                            &query,
                            version,
                            kind,
                            || {
                                #[cfg(test)]
                                if let Some(pause) = before_publish.take() {
                                    pause();
                                }
                                let commit = pricing_commit.lock().unwrap();
                                if settings.lock().unwrap().preferences.codex_review_luna
                                    != version.review_luna
                                {
                                    return Err(t::export_stale().into());
                                }
                                Ok(commit)
                            },
                        )
                        .map(|rows| {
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
