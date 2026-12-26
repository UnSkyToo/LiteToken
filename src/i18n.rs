//! Each desktop/file worker uses one language for the duration of an operation.
use serde::{Deserialize, Serialize};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum Language {
    #[serde(rename = "en")]
    English,
    #[default]
    #[serde(rename = "zh-CN", other)]
    SimplifiedChinese,
}

thread_local! {
    static CURRENT: Cell<Language> = const { Cell::new(Language::SimplifiedChinese) };
}

impl Language {
    pub fn current() -> Self {
        CURRENT.get()
    }

    pub fn activate(self) {
        CURRENT.set(self);
    }
}

pub mod t {
    include!(concat!(env!("OUT_DIR"), "/strings.rs"));
}
