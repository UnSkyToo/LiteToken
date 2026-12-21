//! User-initiated file operations run separately from both report and import work.
use super::{Backend, DATABASE_NAME, Update};
use crate::domain::{Query, ReportVersion};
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
        unpriced_only: Option<bool>,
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
                Some(path) => format!("恢复完成。原库已保存在 {}", path.display()),
                None => "用量库已恢复。".to_owned(),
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
            return Err("正在处理另一项数据操作，请稍后再试。".into());
        }
        let db = self.data.directory.join(DATABASE_NAME);
        let updates = self.preferences.updates.clone();
        self.data.active = Some(
            thread::Builder::new()
                .name("litetoken-files".to_owned())
                .spawn(move || {
                    let result = match job {
                        DataJob::ReviewDirectory { version, review } => {
                            let result = crate::store::Store::open(&db)
                                .and_then(|mut store| store.review_directory(version, &review))
                                .map_err(|_| "无法保存目录确认，请稍后重试。".to_owned());
                            updates.publish(Update::DirectoryReviewed(result));
                            return;
                        }
                        DataJob::Backup(path) => backup::create(&db, &path)
                            .map(|()| format!("备份已保存至 {}", path.display())),
                        DataJob::Restore(path) => backup::stage_restore(&db, &path).map(|()| {
                            "备份已验证。请从托盘退出后重新启动，恢复将在启动时完成。".into()
                        }),
                        DataJob::CancelRestore => {
                            backup::cancel(&db).map(|()| "已取消恢复，当前用量库保持不变。".into())
                        }
                        DataJob::Export {
                            destination,
                            query,
                            version,
                            unpriced_only,
                        } => export::csv(&db, &destination, &query, version, unpriced_only)
                            .map(|rows| format!("已导出 {rows} 行至 {}", destination.display())),
                    };
                    updates.publish(Update::DataFinished(result));
                })
                .map_err(|_| "无法启动数据处理线程。".to_owned())?,
        );
        Ok(())
    }
}
