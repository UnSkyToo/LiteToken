use crate::app::{Backend, SyncStatus};
use crate::collect::ScanStage;
use crate::i18n::t;
use rusqlite::{Error, ErrorCode};

// Only fixed categories cross the worker boundary. In particular, SQLite
// messages, conversion payloads and column names can contain private data.
#[derive(Clone, Copy)]
pub(in crate::app) enum SyncIssue {
    Open(Category),
    Scan(ScanStage, Category),
    Rollups(Category),
    SaveState,
}

#[derive(Clone, Copy)]
pub(in crate::app) enum Category {
    Busy,
    Access,
    CannotOpen,
    Full,
    Io,
    Corrupt,
    Constraint,
    LegacyCodexModel,
    InvalidValue,
    Other,
}

impl From<Error> for Category {
    fn from(error: Error) -> Self {
        use ErrorCode::*;
        match error {
            Error::FromSqlConversionFailure(_, _, ref cause)
                if cause.is::<crate::store::LegacyCodexModel>() =>
            {
                Self::LegacyCodexModel
            }
            Error::InvalidColumnType(..)
            | Error::FromSqlConversionFailure(..)
            | Error::IntegralValueOutOfRange(..) => Self::InvalidValue,
            _ => match error.sqlite_error_code() {
                Some(DatabaseBusy | DatabaseLocked) => Self::Busy,
                Some(PermissionDenied | ReadOnly | AuthorizationForStatementDenied) => Self::Access,
                Some(CannotOpen) => Self::CannotOpen,
                Some(DiskFull) => Self::Full,
                Some(SystemIoFailure) => Self::Io,
                Some(DatabaseCorrupt | NotADatabase) => Self::Corrupt,
                Some(ConstraintViolation) => Self::Constraint,
                Some(TypeMismatch) => Self::InvalidValue,
                _ => Self::Other,
            },
        }
    }
}

impl Category {
    fn label(self) -> &'static str {
        match self {
            Self::Busy => t::sync_db_busy(),
            Self::Access => t::sync_db_access(),
            Self::CannotOpen => t::sync_db_unavailable(),
            Self::Full => t::sync_db_full(),
            Self::Io => t::sync_db_io(),
            Self::Corrupt => t::sync_db_corrupt(),
            Self::Constraint => t::sync_db_constraint(),
            Self::LegacyCodexModel => t::sync_db_legacy_codex(),
            Self::InvalidValue => t::sync_db_value(),
            Self::Other => t::sync_db_other(),
        }
    }
}

impl Backend {
    // Internal desktop bridge. Translate at display time so switching the
    // language also updates the current failure without repeating the sync.
    pub(crate) fn sync_issue_text(&self, status: &SyncStatus) -> String {
        let state = self.settings.lock().unwrap();
        let Some((generation, issue)) = state.sync_issue else {
            return String::new();
        };
        if generation != state.paths_generation {
            return String::new();
        }
        drop(state);
        let (stage, category) = match (status, issue) {
            (SyncStatus::Finished(_), SyncIssue::SaveState) => return t::sync_state_write().into(),
            (SyncStatus::Failed, SyncIssue::Open(category)) => (t::sync_open().into(), category),
            (SyncStatus::Failed, SyncIssue::Rollups(category)) => (t::rollups().into(), category),
            (SyncStatus::Failed, SyncIssue::Scan(stage, category)) => (
                match stage {
                    ScanStage::OpenCodePrefetch => t::sync_prefetch().into(),
                    ScanStage::Reading(source) => t::check_source(source.label()),
                    ScanStage::CodexLinks => t::check_codex().into(),
                },
                category,
            ),
            _ => return String::new(),
        };
        format!("{stage} · {}", category.label())
    }
}
