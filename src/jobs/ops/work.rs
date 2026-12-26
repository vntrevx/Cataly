//! Shared work-session summaries and the owner-only stop control on proof cards and the panel.

use super::status::{cut, t};
use crate::config::Language;
use crate::lanes::ThreadStatus;
use serde_json::{Value, json};

const STOP: &str = "ops:stop:";
#[cfg(feature = "ops")]
pub(super) const LIST: &str = "ops:work:";

#[derive(Clone, Copy)]
pub(crate) enum Action<'a> {
    Stop {
        run: &'a str,
        key: &'a str,
    },
    #[cfg(feature = "ops")]
    Page(usize),
    InvalidStop,
    #[cfg(feature = "ops")]
    InvalidPage,
}

impl<'a> Action<'a> {
    pub(crate) fn parse(id: &'a str) -> Option<Self> {
        if let Some(target) = id.strip_prefix(STOP) {
            return Some(match target.split_once(':') {
                Some((run, key)) if !run.is_empty() && !key.is_empty() => Self::Stop { run, key },
                _ => Self::InvalidStop,
            });
        }
        #[cfg(feature = "ops")]
        if let Some(offset) = id.strip_prefix(LIST) {
            return Some(offset.parse().map_or(Self::InvalidPage, Self::Page));
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) key: String,
    pub(crate) run: String,
    pub(crate) title: String,
    pub(crate) status: ThreadStatus,
    /// Finished and total TODOs, when the live OMP session reports a list.
    pub(crate) todo_counts: Option<(usize, usize)>,
    pub(crate) context_percent: Option<u64>,
}

pub(crate) fn stop(key: &str, run: &str, lang: Language) -> Value {
    button(
        t(lang, "중지", "Stop"),
        "⏹",
        &format!("{STOP}{run}:{key}"),
        4,
    )
}

/// The same title and state shown in the owner panel and `status lanes`.
pub(crate) fn summary(title: &str, status: ThreadStatus, lang: Language) -> String {
    let title = cut(&crate::sys::secrets::mask(title), 100);
    let title = title.replace(char::is_control, " ");
    format!("{title} · {}", status.word(lang))
}

pub(super) fn button(label: &str, emoji: &str, id: &str, style: u8) -> Value {
    json!({ "type": 2, "style": style, "label": cut(label, 80), "emoji": { "name": emoji }, "custom_id": id })
}
