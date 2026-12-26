//! Session state shared by CLI status, Discord presence, quota scheduling and the live panel.

use super::work;
use crate::config::Language;
use crate::lanes::ThreadStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeadState {
    Working,
    Idle,
    /// Waiting for an answer or an approval.
    Blocked,
    Error,
    Starting,
    /// Its start passed the 15 s notice or waits for a retry; the conversation is kept.
    Recovering,
    Stopped,
    Held,
    /// Its OMP stopped after a long idle; a normal state that wakes on the next message.
    Asleep,
    Off,
}

impl LeadState {
    /// The lead's state from its running session (if any), its phase and whether its start is
    /// recovering: one rule for the panel, `cataly status` and the Discord presence.
    pub(crate) fn of(
        session: Option<&crate::host::Snapshot>,
        phase: crate::host::lead::Phase,
        recovering: bool,
    ) -> Self {
        use crate::host::Status;
        use crate::host::lead::Phase;
        match (session, phase) {
            (Some(s), _) if s.quota_blocked.is_some() => Self::Held,
            (Some(s), _) => match s.status {
                Status::Working => Self::Working,
                Status::Blocked => Self::Blocked,
                Status::Error => Self::Error,
                Status::Idle | Status::Unknown => Self::Idle,
            },
            (None, Phase::Starting | Phase::Stopped) if recovering => Self::Recovering,
            (None, Phase::Starting) => Self::Starting,
            (None, Phase::Stopped) => Self::Stopped,
            (None, Phase::Held) => Self::Held,
            (None, Phase::Asleep) => Self::Asleep,
            (None, Phase::NotStarted | Phase::Live) => Self::Off,
        }
    }

    /// The state in the owner's words, as the panel shows it.
    pub(crate) fn word(self, lang: Language) -> &'static str {
        match self {
            Self::Working => t(lang, "작업 중", "working"),
            Self::Idle => t(lang, "대기", "idle"),
            Self::Blocked => t(lang, "답 기다림", "waiting for you"),
            Self::Error => t(lang, "오류", "error"),
            Self::Starting => t(lang, "시작 중", "starting"),
            Self::Recovering => t(lang, "복구 중(대화 보존)", "recovering, conversation kept"),
            Self::Stopped => t(lang, "멈춤", "stopped"),
            Self::Held => t(lang, "보류", "held"),
            Self::Asleep => t(lang, "쉬는 중", "asleep"),
            Self::Off => t(lang, "꺼짐", "off"),
        }
    }
}

/// The lead and the lanes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct People {
    pub(crate) lead: LeadState,
    /// The lead's configured model while it runs on a fallback, else the model it runs.
    pub(crate) model: Option<String>,
    /// The fallback the lead runs on instead of its configured model.
    pub(crate) fallback: Option<crate::host::OnFallback>,
    pub(crate) running: usize,
    pub(crate) waiting: usize,
    /// The model (`provider/id`, or the requested selector until OMP names one) of every live
    /// session the hub runs, the lead's first. Its length is the count the session cap holds.
    pub(crate) models: Vec<String>,
    /// Every configured worker (docs/design/workers.md 3).
    pub(crate) workers: Vec<WorkerLine>,
    pub(crate) work: Vec<work::Line>,
    pub(crate) work_error: Option<String>,
    /// Open decisions on the decisions board; `None` while the board is off.
    pub(crate) decisions: Option<usize>,
}

/// One worker on the panel: what the hub knows of it, and its lanes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerLine {
    pub(crate) view: crate::worker::link::View,
    /// Its open lanes, lost ones included.
    pub(crate) lanes: usize,
    /// Lanes lost with its connection; they resume when it answers again.
    pub(crate) lost: usize,
}

/// Characters of a fallback's cause on the panel.
const FALLBACK_CAUSE: usize = 40;

impl Default for People {
    fn default() -> Self {
        Self {
            lead: LeadState::Off,
            model: None,
            fallback: None,
            running: 0,
            waiting: 0,
            models: Vec::new(),
            workers: Vec::new(),
            work: Vec::new(),
            work_error: None,
            decisions: None,
        }
    }
}

impl People {
    /// Whether the hub rests: the lead asleep or stopped, no work session open and no session
    /// live. An unreadable work list counts as open.
    pub(crate) fn resting(&self) -> bool {
        matches!(self.lead, LeadState::Asleep | LeadState::Stopped)
            && self.work.is_empty()
            && self.work_error.is_none()
            && self.models.is_empty()
    }
}

/// Korean or English.
pub(super) fn t(lang: Language, ko: &'static str, en: &'static str) -> &'static str {
    match lang {
        Language::Korean => ko,
        Language::English => en,
    }
}

/// Cuts to `max` characters, ending a cut with an ellipsis.
pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Plain text for inside an embed: markdown characters are escaped, control characters flattened.
pub(super) fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '`' | '*' | '_' | '~' | '|' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn people_value(p: &People, unanswered: Option<i64>, lang: Language) -> String {
    let lead = p.lead.word(lang);
    let name = |m: &str| plain(m.rsplit('/').next().unwrap_or(m));
    let model = p
        .model
        .as_deref()
        .map_or_default(|m| format!(" · {}", name(m)));
    // The configured model leads; the fallback and its cause follow.
    let fallback = p.fallback.as_ref().map_or_default(|f| {
        let cause = if f.limit {
            t(lang, "한도", "limit").to_string()
        } else {
            plain(&cut(crate::host::fallback_cause(&f.reason), FALLBACK_CAUSE))
        };
        let on = t(lang, "대체 중", "on fallback");
        format!(" ({on}: {}, {cause})", name(&f.model))
    });
    // The lanes in the words their threads show.
    let working = ThreadStatus::Working.word(lang);
    let needs = ThreadStatus::NeedsYou.word(lang);
    let unanswered = unanswered.map_or_else(|| "?".to_string(), |n| n.to_string());
    let decisions = p
        .decisions
        .map_or_default(|n| format!(" · {} {n}", t(lang, "결정 대기", "Open decisions")));
    format!(
        "Cataly: {lead}{model}{fallback}\n{}: {working} {} · {needs} {}\n{} {unanswered}{decisions}",
        t(lang, "작업 세션", "Work sessions"),
        p.running,
        p.waiting,
        t(lang, "답 안 한 메시지", "Unanswered messages")
    )
}
