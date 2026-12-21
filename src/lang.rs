// The two languages of the program. Both texts stand side by side where they are used, so
// one can't be changed without seeing the other.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
pub enum Lang {
    #[default]
    English,
    Korean,
}

static KOREAN: AtomicBool = AtomicBool::new(false);

pub fn set(l: Lang) {
    KOREAN.store(l == Lang::Korean, Ordering::Relaxed);
}

pub fn korean() -> bool {
    KOREAN.load(Ordering::Relaxed)
}

/// The text in the chosen language.
pub fn t(en: &'static str, ko: &'static str) -> &'static str {
    if korean() { ko } else { en }
}

/// Like `format!`, with the pattern in both languages.
macro_rules! tr {
    ($en:literal, $ko:literal $($arg:tt)*) => {
        if $crate::lang::korean() { format!($ko $($arg)*) } else { format!($en $($arg)*) }
    };
}
pub(crate) use tr;
