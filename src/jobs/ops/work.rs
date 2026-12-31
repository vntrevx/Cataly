//! Shared work-session summaries and the owner-only stop control on proof cards and the panel.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::status::{cut, t};
use crate::config::Language;
use crate::lanes::ThreadStatus;
use serde_json::{Value, json};

const STOP: &str = "ops:stop:";
pub(super) const LIST: &str = "ops:work:";

/// A linked command can register and be retired between the two reads of the
/// stream table. Remember that registration only for the overlapping Stop.
#[derive(Default)]
pub(crate) struct Stops(Mutex<Vec<Arc<Observation>>>);

struct Observation {
    key: String,
    run: String,
    registered: AtomicBool,
}

pub(crate) struct Stop<'a> {
    stops: &'a Stops,
    observation: Arc<Observation>,
}

impl Stops {
    pub(crate) fn observe(&self, key: &str, run: &str) -> Stop<'_> {
        let observation = Arc::new(Observation {
            key: key.into(),
            run: run.into(),
            registered: AtomicBool::new(false),
        });
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&observation));
        Stop {
            stops: self,
            observation,
        }
    }

    pub(crate) fn registered(&self, key: &str, run: &str) {
        for stop in self.0.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            if stop.key == key && stop.run == run {
                stop.registered.store(true, Ordering::Relaxed);
            }
        }
    }
}

impl Stop<'_> {
    pub(crate) fn saw_registration(&self) -> bool {
        self.observation.registered.load(Ordering::Relaxed)
    }
}

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.stops
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|stop| !Arc::ptr_eq(stop, &self.observation));
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Action<'a> {
    Stop { run: &'a str, key: &'a str },
    Page(usize),
    InvalidStop,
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
