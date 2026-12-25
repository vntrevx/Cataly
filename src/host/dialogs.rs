//! Pure parsers over OMP rpc-ui frames (HOST-12 to HOST-14, HOST-18): goal and model readback,
//! `get_state`, dialogs (`extension_ui_request`), output-ring entries, `extension_ui_response` answers,
//! the status precedence, and the spend-offer test of DESIGN 9.2.

use std::collections::VecDeque;
use std::ops::Deref;
use std::sync::Arc;

use omp_rpc::{
    AnswersUiResponse, AskAnswer, CancelUiResponse, ConfirmUiResponse, DataUiResponse,
    ExtensionUiResponse, LitTrue, ValueUiResponse,
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use super::model::ModelState;

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn string(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum GoalStatus {
    None,
    Active,
    Paused,
    Complete,
    Dropped,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Goal {
    pub(crate) status: GoalStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) objective: Option<String>,
}

/// Read the goal from the same verified state as the rest of the session.
pub(super) async fn refresh_goal(session: &impl super::Control) -> Result<Goal, String> {
    session.refresh().await?;
    session
        .snapshot()
        .goal
        .clone()
        .ok_or_else(|| "the goal was not reported".into())
}

/// OMP's goal readback: `Some(&Value::Null)` is "no goal"; an absent value is unreadable.
pub(crate) fn goal_of(value: Option<&Value>) -> Option<Goal> {
    if value.is_some_and(Value::is_null) {
        return Some(Goal {
            status: GoalStatus::None,
            objective: None,
        });
    }
    goal_mode(object(value)?.get("goal")?)
}

/// Both rpc-ui and the Tern bridge expose the same OMP session mode.
pub(super) fn goal_mode(value: &Value) -> Option<Goal> {
    use omp_rpc::GoalStatus as Reported;
    let status = match string(value.get("status"))? {
        "inactive" | "none" => GoalStatus::None,
        s if s == Reported::Active.as_str() => GoalStatus::Active,
        s if s == Reported::Paused.as_str() => GoalStatus::Paused,
        s if s == Reported::Complete.as_str() => GoalStatus::Complete,
        s if s == Reported::Dropped.as_str() => GoalStatus::Dropped,
        s if s == Reported::BudgetLimited.as_str() => GoalStatus::Blocked,
        _ => return None,
    };
    let objective = string(value.get("objective"))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(Goal { status, objective })
}

/// `provider/id` from OMP's model object; a provider containing `/` is ambiguous and unreadable.
pub(crate) fn model_of(value: Option<&Value>) -> Option<String> {
    let model = object(value)?;
    let provider = string(model.get("provider"))?;
    let id = string(model.get("id"))?;
    (!provider.is_empty() && !provider.contains('/') && !id.is_empty())
        .then(|| format!("{provider}/{id}"))
}

fn upstream_of(value: Option<&Value>) -> Option<&str> {
    let model = object(value)?;
    let provider = string(model.get("provider"))?;
    let compat = object(model.get("compat"))?;
    let url = string(model.get("baseUrl"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let routing = if provider == "vercel-ai-gateway" || url.contains("ai-gateway.vercel.sh") {
        compat.get("vercelGatewayRouting")
    } else if provider == "openrouter" || url.contains("openrouter.ai") {
        compat.get("openRouterRouting")
    } else {
        None
    }?;
    let [only] = routing.get("only")?.as_array()?.as_slice() else {
        return None;
    };
    only.as_str().filter(|pin| !pin.is_empty())
}

/// Provider exact, model ID case-insensitive (HOST req. 27).
pub(crate) fn same_model(a: &str, b: &str) -> bool {
    match (a.split_once('/'), b.split_once('/')) {
        (Some((pa, ia)), Some((pb, ib))) => pa == pb && ia.eq_ignore_ascii_case(ib),
        _ => false,
    }
}

/// The identity, goal, settlement, model and limit state read back from `get_state`.
// Independent facts OMP reports; none implies another.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReadState {
    pub(crate) session_id: String,
    pub(crate) session_file: String,
    pub(crate) goal: Goal,
    pub(crate) settled: bool,
    /// Wake sources are not proof that the current turn yielded. Older replies can omit this.
    pub(crate) async_pending: Option<bool>,
    /// Streaming or compacting.
    pub(crate) foreground: bool,
    pub(crate) streaming: bool,
    /// OMP's `queuedMessageCount`: steers and follow-ups it holds until it takes them in. A session
    /// that holds any is not idle, so a batch OMP still holds never meets the idle doubt rule.
    pub(crate) queued: u64,
    pub(crate) model: Option<String>,
    pub(crate) thinking: Option<String>,
    pub(crate) upstream: Option<String>,
    pub(crate) configured_thinking: Option<String>,
    /// `usageLimit` says the next request would bill extra usage (DESIGN 9.2).
    pub(crate) extra_usage: bool,
    /// The todo progress and context use OMP reports; `None` when it reports neither.
    pub(crate) progress: Option<Progress>,
}

/// Work progress as OMP reports it in `get_state`: its todo list and how full the context is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Progress {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) todos: Option<Todos>,
    /// The share of the context window in use, in whole percent; over 100 when it overflows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) context_percent: Option<u64>,
}

/// The todo list in a few numbers, counted as OMP counts a phase's progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Todos {
    /// Tasks completed or abandoned.
    pub(crate) done: usize,
    pub(crate) total: usize,
    /// The first task in progress, when one is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) current: Option<String>,
}

/// Reads `todoPhases` and `contextUsage`; a list without tasks or a context window OMP does not
/// know (it then reports 0 %) is unknown, not zero.
fn progress_of(data: &Map<String, Value>) -> Option<Progress> {
    let todos = todos_of(data.get("todoPhases"));
    let context_percent = object(data.get("contextUsage")).and_then(|usage| {
        let tokens = usage.get("tokens")?.as_u64()?;
        let window = usage.get("contextWindow")?.as_u64()?;
        tokens
            .checked_mul(100)?
            .checked_add(window / 2)?
            .checked_div(window)
    });
    (todos.is_some() || context_percent.is_some()).then_some(Progress {
        todos,
        context_percent,
    })
}

/// Characters kept of the task in progress.
const CURRENT_CHARS: usize = 80;

fn todos_of(phases: Option<&Value>) -> Option<Todos> {
    let mut todos = Todos {
        done: 0,
        total: 0,
        current: None,
    };
    let tasks = phases?
        .as_array()?
        .iter()
        .filter_map(|phase| phase.get("tasks")?.as_array())
        .flatten()
        .filter_map(|task| Some((task, string(task.get("status"))?)));
    for (task, status) in tasks {
        use omp_rpc::TodoStatus;
        todos.total += 1;
        if status == TodoStatus::Completed.as_str() || status == TodoStatus::Abandoned.as_str() {
            todos.done += 1;
        } else if todos.current.is_none() && status == TodoStatus::InProgress.as_str() {
            todos.current =
                string(task.get("content")).map(|c| c.chars().take(CURRENT_CHARS).collect());
        }
    }
    (todos.total > 0).then_some(todos)
}

impl ReadState {
    /// A turn ended by our interrupt can be quiet before OMP reports settlement.
    pub(super) fn activity(&self, interrupted: bool) -> Status {
        Status::activity(
            Some(&self.goal),
            self.quiet() && (self.settled || interrupted),
        )
    }
    /// Idle means no streaming, no compaction, nothing queued and settled (HOST req. 37).
    pub(crate) fn idle(&self) -> bool {
        self.settled && self.quiet()
    }

    /// Nothing runs and nothing waits in OMP's queues; only `isSettled` could still say otherwise,
    /// as it does while OMP waits for background work.
    pub(crate) fn quiet(&self) -> bool {
        !self.foreground && self.queued == 0
    }

    pub(crate) fn model_state(&self) -> ModelState<'_> {
        ModelState {
            model: self.model.as_deref(),
            upstream: self.upstream.as_deref(),
            effective: self.thinking.as_deref(),
            configured: self.configured_thinking.as_deref(),
        }
    }
}

/// The SDK defaults missing `goal`, `isSettled` and `hasPendingAsyncWork`. Binding
/// needs the first two explicitly and distinguishes unknown async work from none.
/// Older model and goal records can omit fields outside this projection.
pub(crate) fn read_state(data: Option<&Value>) -> Option<ReadState> {
    let data = object(data)?;
    let session_id = string(data.get("sessionId")).filter(|id| !id.is_empty())?;
    let session_file = string(data.get("sessionFile")).filter(|file| !file.is_empty())?;
    let goal = goal_of(data.get("goal"))?;
    let settled = data.get("isSettled")?.as_bool()?;
    let streaming = data.get("isStreaming") == Some(&Value::Bool(true));
    let model = data.get("model");
    let extra_usage = object(data.get("usageLimit"))
        .is_some_and(|limit| limit.get("extraUsage") == Some(&Value::Bool(true)));
    Some(ReadState {
        session_id: session_id.to_owned(),
        session_file: session_file.to_owned(),
        goal,
        settled,
        async_pending: data.get("hasPendingAsyncWork").and_then(Value::as_bool),
        foreground: streaming || data.get("isCompacting") == Some(&Value::Bool(true)),
        streaming,
        queued: data
            .get("queuedMessageCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        model: model_of(model),
        thinking: string(data.get("thinkingLevel")).map(str::to_owned),
        upstream: upstream_of(model).map(str::to_owned),
        configured_thinking: string(data.get("configuredThinkingLevel")).map(str::to_owned),
        extra_usage,
        progress: progress_of(data),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Question {
    pub(crate) id: String,
    #[serde(rename = "question")]
    pub(crate) text: String,
    pub(crate) options: Vec<String>,
    pub(crate) multi: bool,
    /// Index into `options` of the recommended choice, when the asker named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recommended: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DialogKind {
    Approval,
    Confirm,
    Select,
    Input,
    Editor,
    Ask,
    /// An HTML form (the `ask` tool); answered with `data` or cancelled.
    Form,
    Unsupported,
}

/// A pending dialog; no kind carries both `options` and `secret`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Dialog {
    pub(crate) id: String,
    /// The opening event in this child. OMP can reuse an ID, even within one session.
    #[serde(skip)]
    pub(crate) opened: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) message: Option<String>,
    pub(crate) kind: DialogKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) options: Option<Vec<String>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) secret: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) questions: Option<Vec<Question>>,
    /// The form's HTML, for the relay that renders it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) html: Option<String>,
}

impl Dialog {
    const fn bare(id: String, kind: DialogKind) -> Self {
        Self {
            id,
            opened: 0,
            title: None,
            message: None,
            kind,
            options: None,
            secret: false,
            questions: None,
            html: None,
        }
    }

    /// An approval OMP asks before an `eval` call (its prompt's `Allow tool: eval` line).
    pub(crate) fn asks_eval(&self) -> bool {
        self.kind == DialogKind::Approval
            && [&self.title, &self.message]
                .into_iter()
                .flatten()
                .flat_map(|text| text.lines())
                .filter_map(|line| line.trim().strip_prefix("Allow tool:"))
                .any(|tool| tool.trim().trim_matches('`') == "eval")
    }

    /// Owner-configured phrases deliberately apply to all dialog kinds (DESIGN 9.2).
    fn matches_owner_phrase(&self, phrases: &[String]) -> bool {
        !phrases.is_empty()
            && self
                .title
                .iter()
                .chain(&self.message)
                .chain(&self.html)
                .chain(self.options.iter().flatten())
                .chain(
                    self.questions
                        .iter()
                        .flatten()
                        .flat_map(|q| std::iter::once(&q.text).chain(&q.options)),
                )
                .any(|field| {
                    let text = field.to_lowercase();
                    phrases.iter().any(|p| !p.is_empty() && text.contains(p))
                })
    }
}

/// A direct spend request. "Redeem" and "spend" imply consumption; "use" and "apply"
/// need a specific resource. In particular, a reset by itself is not a usage reset.
/// Bare "add credits" is an offer, but a destination needs billing context: the
/// credits can be acknowledgements added to a document.
fn spend_action(text: &str) -> bool {
    static ACTION: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix)
            (?:^|[.!?\n])\s*
            (?:(?:would\s+you\s+like\s+to|(?:do\s+you\s+)?want\s+to|should\s+(?:i|we)|
                this\s+will|confirm|yes,)\s+)?
            (?:
              add\s+credits
              (?:\s*$|[.!?](?:\s|$)|\s*[(\[—]|\s+(?:now|and|with)\b
                |\s+(?:to|for|at)\s+
                  (?:(?:my|your|our|the|this|an?)\s+)?
                  (?:continue|resume|unlock|enable|keep|pay|more|usage|[$€£¥₩]?\d+
                    |(?:(?:team|billing|api)\s+)?(?:account|balance|plan|wallet|subscription))\b)
            | (?:
                redeem
              | (?:redeem|spend)\s+(?:(?:a|an|one(?:\s+of)?|your|1)\s+)*(?:resets?|coupons?)
              | (?:redeem|use|apply|spend)\s+(?:(?:a|an|one(?:\s+of)?|your|1)\s+)*
                (?:(?:saved|usage|rate[\s-]limit|5h|5[\s-]hour|weekly)\s+)+(?:resets?|coupons?)
              | (?:buy|purchase|activate|spend)\s+(?:(?:more|your|additional|\d+)\s+)?credits
              | (?:add|use)\s+(?:more|your|additional|\d+)\s+credits
              | (?:enable|turn\s+on|allow|continue\s+with)\s+(?:paid\s+)?(?:overage|extra\s+usage)
              | use\s+paid\s+(?:overage|extra\s+usage)
              | (?:(?:enable|turn\s+on)\s+)?pay[\s-]as[\s-]you[\s-]go
              | top[\s-]up(?:\s+(?:your\s+)?(?:credits|balance|account))?
              | upgrade\s+(?:your\s+)?plan
              | (?:use|apply)\s+(?:(?:a|an|one(?:\s+of)?|your|1)\s+)*coupons?
              | use\s+(?:credits|extra\s+usage|overage)(?:\s+(?:now|to\s+continue))?[\s.!?]*$
            )
            (?:\s*$|[.!?](?:\s|$)|\s*[(\[—]|\s+(?:now|for|to|and|with|at)\b)
            )",
        )
        .ok()
    });
    ACTION.as_ref().is_none_or(|action| action.is_match(text))
}

/// Short labels only describe a spend when OMP is asking how to handle an exhausted limit.
fn limit_prompt(text: &str) -> bool {
    static LIMIT: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix) ^\s*
            (?:
                (?:your\s+)?(?:(?:usage|rate)[\s-]limit|quota)\s+
                (?:(?:has\s+been|is)\s+)?(?:reached|exceeded|exhausted)
              | you(?:['’]ve|\s+have)?\s+(?:hit|reached|exceeded|exhausted)\s+your\s+
                (?:(?:usage|rate)[\s-]limit|quota)
            )\s*(?:$|[.!?:\n—])",
        )
        .ok()
    });
    LIMIT.as_ref().is_none_or(|limit| limit.is_match(text))
}

fn limit_choice(text: &str) -> bool {
    static CHOICE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix) (?:^|[.!?:\n—])\s*
            (?:(?:would\s+you\s+like\s+to|(?:do\s+you\s+)?want\s+to)\s+)?
            (?:(?:use|apply)\s+(?:(?:a|one|your|1)\s+)*)?
            (?:(?:(?:saved|usage)\s+)?resets?|coupons?|credits|extra\s+usage|(?:paid\s+)?overage)
            (?:\s+(?:now|to\s+continue))?[\s.!?]*$",
        )
        .ok()
    });
    CHOICE.as_ref().is_none_or(|choice| choice.is_match(text))
}

/// OMP presents offers as confirmations or selections. An ask, HTML form, text field or
/// tool approval is not a billing decision, even when its content quotes an entire offer.
pub(crate) fn spend_offer(dialog: &Dialog, owner_phrases: &[String]) -> bool {
    if dialog.matches_owner_phrase(owner_phrases) {
        return true;
    }
    let choices = match dialog.kind {
        DialogKind::Confirm => dialog.message.as_slice(),
        DialogKind::Select => dialog.options.as_deref().unwrap_or_default(),
        _ => return false,
    };
    let mut actions = dialog.title.iter().chain(choices);
    actions.clone().any(|text| spend_action(text))
        || (dialog
            .title
            .iter()
            .chain(&dialog.message)
            .any(|text| limit_prompt(text))
            && actions.any(|text| limit_choice(text)))
}

pub(crate) fn question_of(item: &Value) -> Option<Question> {
    let question = item.as_object()?;
    let id = string(question.get("id")).filter(|id| !id.is_empty())?;
    let text = string(question.get("question"))?;
    let options = question
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|choice| string(choice.get("label")).map(str::to_owned))
        .collect::<Vec<String>>();
    let recommended = question
        .get("recommended")
        .and_then(Value::as_u64)
        .and_then(|i| usize::try_from(i).ok())
        .filter(|i| *i < options.len());
    Some(Question {
        id: id.to_owned(),
        text: text.to_owned(),
        options,
        multi: question.get("multi") == Some(&Value::Bool(true)),
        recommended,
    })
}

/// What one `extension_ui_request` frame means for the pending dialogs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UiFrame {
    Open(Dialog),
    /// OMP closed the dialog with this ID.
    Cancel(String),
    /// A notice for the output ring.
    Notice(Entry),
    /// Presentation only.
    Ignore,
}

/// Classifies an `extension_ui_request` frame (HOST req. 42). Unknown methods (including `open_url`) are
/// `unsupported`: they block the session, but their content is not exposed and they cannot be answered.
pub(crate) fn ui_frame(frame: &Value) -> UiFrame {
    match string(frame.get("method")) {
        Some("cancel") => {
            return string(frame.get("targetId"))
                .or_else(|| string(frame.get("id")))
                .map_or(UiFrame::Ignore, |id| UiFrame::Cancel(id.to_owned()));
        }
        Some("notify") => {
            return string(frame.get("message"))
                .and_then(|message| ring_entry(EntryKind::Notice, message))
                .map_or(UiFrame::Ignore, UiFrame::Notice);
        }
        Some("setStatus" | "setWidget" | "setTitle" | "set_editor_text") => return UiFrame::Ignore,
        _ => {}
    }
    dialog_of(frame).map_or(UiFrame::Ignore, UiFrame::Open)
}

/// Builds the dialog of an `extension_ui_request` frame; `None` for non-dialog methods.
pub(crate) fn dialog_of(frame: &Value) -> Option<Dialog> {
    let id = string(frame.get("id")).filter(|id| !id.is_empty())?;
    let bare = |kind| Dialog::bare(id.to_owned(), kind);
    let summary = |kind| Dialog {
        title: string(frame.get("title")).map(str::to_owned),
        message: string(frame.get("message")).map(str::to_owned),
        ..bare(kind)
    };
    match string(frame.get("method")) {
        Some("select") => {
            let options: Vec<String> = frame
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| option.as_str().map(str::to_owned))
                .collect();
            let has = |label: &str| options.iter().any(|option| option == label);
            // OMP presents tool approval as a select with Deny and a single-call approval.
            let approval = has("Deny") && (has("Approve") || has("Approve Once"));
            let kind = if approval {
                DialogKind::Approval
            } else {
                DialogKind::Select
            };
            Some(Dialog {
                options: Some(options),
                ..summary(kind)
            })
        }
        Some("confirm") => Some(summary(DialogKind::Confirm)),
        Some("input") => Some(Dialog {
            secret: frame.get("secret") == Some(&Value::Bool(true)),
            ..summary(DialogKind::Input)
        }),
        Some("editor") => Some(summary(DialogKind::Editor)),
        Some("ask") => {
            let questions: Vec<Question> = frame
                .get("questions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(question_of)
                .collect();
            Some(if questions.is_empty() {
                bare(DialogKind::Unsupported)
            } else {
                Dialog {
                    questions: Some(questions),
                    ..bare(DialogKind::Ask)
                }
            })
        }
        Some("form") => Some(match string(frame.get("html")) {
            Some(html) => Dialog {
                html: Some(html.to_owned()),
                ..summary(DialogKind::Form)
            },
            None => bare(DialogKind::Unsupported),
        }),
        Some("cancel" | "notify" | "setStatus" | "setWidget" | "setTitle" | "set_editor_text") => {
            None
        }
        _ => Some(bare(DialogKind::Unsupported)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EntryKind {
    Assistant,
    Output,
    Notice,
}

/// One output-ring entry (HOST req. 40).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Entry {
    pub(crate) kind: EntryKind,
    pub(crate) text: String,
}

/// Output ring entries (HOST req. 40).
const RING: usize = 40;

/// A session's output ring (HOST req. 40): its last [`RING`] entries. Snapshots share one copy of
/// it, made again only after the ring changed, and every copy shares the entries.
#[derive(Debug, Default)]
pub(crate) struct Ring {
    entries: VecDeque<Arc<Entry>>,
    shared: Option<RecentOutput>,
}

impl Ring {
    pub(crate) fn push(&mut self, entry: Entry) {
        self.entries.push_back(Arc::new(entry));
        while self.entries.len() > RING {
            self.entries.pop_front();
        }
        self.shared = None;
    }

    /// The ring as a snapshot shows it.
    pub(crate) fn recent(&mut self) -> RecentOutput {
        self.shared
            .get_or_insert_with(|| RecentOutput(self.entries.iter().cloned().collect()))
            .clone()
    }
}

/// A snapshot's output ring, oldest entry first. It serialises as the list of entries.
#[derive(Clone, Debug, Default)]
pub(crate) struct RecentOutput(Arc<[Arc<Entry>]>);

impl Deref for RecentOutput {
    type Target = [Arc<Entry>];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for RecentOutput {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|entry| &**entry))
    }
}

const ENTRY_UNITS: usize = 2_000;

/// The last `limit` UTF-16 code units of `text`, never splitting a character.
pub(crate) fn last_units(text: &str, limit: usize) -> &str {
    tail(text, limit, false)
}

fn visible(c: char) -> bool {
    c == '\n' || c == '\t' || !c.is_control()
}

fn tail(text: &str, limit: usize, skip_controls: bool) -> &str {
    let mut units = 0;
    for (at, c) in text.char_indices().rev() {
        if skip_controls && !visible(c) {
            continue;
        }
        units += c.len_utf16();
        if units > limit {
            return text.get(at + c.len_utf8()..).unwrap_or_default();
        }
    }
    text
}

/// Control characters other than newline and tab removed.
pub(crate) fn clean(text: &str) -> String {
    text.chars().filter(|&c| visible(c)).collect()
}

/// The text parts of a message's content.
pub(crate) fn message_text(message: &Value) -> Option<String> {
    match message.get("content") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(content)) => Some(
            content
                .iter()
                .filter(|part| string(part.get("type")) == Some("text"))
                .filter_map(|part| string(part.get("text")))
                .collect(),
        ),
        _ => None,
    }
}

pub(super) fn ring_entry(kind: EntryKind, text: &str) -> Option<Entry> {
    if text.trim().is_empty() {
        return None;
    }
    // Bound the allocation itself, not just the length retained in the ring.
    Some(Entry {
        kind,
        text: clean(tail(text, ENTRY_UNITS, true)),
    })
}

pub(super) fn cancel(id: &str) -> ExtensionUiResponse {
    ExtensionUiResponse::CancelUiResponse(CancelUiResponse {
        id: id.to_owned(),
        cancelled: LitTrue,
        timed_out: None,
    })
}

fn answer_item(question: &Question, answer: &Value) -> Option<AskAnswer> {
    // Explicit null is not an answer; the SDK treats it as an omitted optional field.
    if !answer.is_object() || answer.get("customInput").is_some_and(Value::is_null) {
        return None;
    }
    let item = AskAnswer::deserialize(answer).ok()?;
    let selected = &item.selected_options;
    let filled = item
        .custom_input
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if item.id != question.id
        || (!question.multi && selected.len() + usize::from(filled) > 1)
        || (selected.is_empty() && !filled)
        || selected.iter().enumerate().any(|(at, option)| {
            !question.options.contains(option)
                || selected
                    .get(..at)
                    .is_some_and(|before| before.contains(option))
        })
    {
        return None;
    }
    Some(item)
}

fn form_value(value: &Value) -> bool {
    match value {
        Value::String(_) | Value::Number(_) => true,
        Value::Array(items) => items.iter().all(Value::is_string),
        _ => false,
    }
}

/// Exactly one recognized answer field for the dialog's kind (HOST req. 45-47). Unrecognized fields
/// (notably `timedOut`, which may submit recommended answers) are never forwarded, secrets are never
/// answered, and approvals grant one call only: no session or global grants.
pub(crate) fn answer_frame(dialog: &Dialog, answer: &Value) -> Option<ExtensionUiResponse> {
    let response = answer.as_object().filter(|response| response.len() == 1)?;
    if response.get("cancelled") == Some(&Value::Bool(true)) {
        return (dialog.kind != DialogKind::Unsupported).then(|| cancel(&dialog.id));
    }
    if dialog.secret {
        return None;
    }
    let id = || dialog.id.clone();
    match dialog.kind {
        DialogKind::Confirm => Some(ExtensionUiResponse::ConfirmUiResponse(ConfirmUiResponse {
            confirmed: response.get("confirmed")?.as_bool()?,
            id: id(),
        })),
        DialogKind::Form => {
            let data = response.get("data")?.as_object()?;
            data.values().all(form_value).then(|| {
                ExtensionUiResponse::DataUiResponse(DataUiResponse {
                    id: id(),
                    data: data.clone(),
                })
            })
        }
        DialogKind::Ask => {
            let answers = response.get("answers")?.as_array()?;
            let questions = dialog.questions.as_ref()?;
            if answers.len() != questions.len() {
                return None;
            }
            let answers = questions
                .iter()
                .zip(answers)
                .map(|(question, answer)| answer_item(question, answer))
                .collect::<Option<_>>()?;
            Some(ExtensionUiResponse::AnswersUiResponse(AnswersUiResponse {
                id: id(),
                answers,
            }))
        }
        DialogKind::Input | DialogKind::Editor | DialogKind::Approval | DialogKind::Select => {
            let value = string(response.get("value"))?;
            if matches!(dialog.kind, DialogKind::Approval | DialogKind::Select)
                && !dialog.options.as_ref()?.iter().any(|o| o == value)
            {
                return None;
            }
            if dialog.kind == DialogKind::Approval
                && !matches!(value, "Deny" | "Approve Once" | "Approve")
            {
                return None;
            }
            Some(ExtensionUiResponse::ValueUiResponse(ValueUiResponse {
                id: id(),
                value: value.to_owned(),
            }))
        }
        DialogKind::Unsupported => None,
    }
}

/// A session's status (HOST req. 36).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    Idle,
    Working,
    Blocked,
    Error,
    Unknown,
}

impl Status {
    pub(super) fn activity(goal: Option<&Goal>, idle: bool) -> Self {
        if goal.is_some_and(|g| g.status == GoalStatus::Blocked) {
            Self::Blocked
        } else if idle {
            Self::Idle
        } else {
            Self::Working
        }
    }
}

/// Fresh session observations, without copying model, path or transcript state.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Facts {
    /// The identity is bound.
    pub(crate) bound: bool,
    /// The last readback, when it is fresh.
    pub(crate) state: Option<Status>,
    pub(crate) fault: bool,
    /// Held: model mismatch or another reason the owner must clear.
    pub(crate) held: bool,
    pub(crate) stopping: bool,
    pub(crate) dialogs: bool,
}

/// Status precedence is error, blocked, unknown, idle, working (HOST req. 36); input is blocked on a
/// dialog, fault, stopping, hold, no binding or no fresh readback (HOST req. 38).
pub(crate) fn status(f: Facts) -> (Status, bool) {
    let blocked_input =
        f.dialogs || f.fault || f.stopping || f.held || !f.bound || f.state.is_none();
    let status = if f.fault {
        Status::Error
    } else if f.dialogs || f.state == Some(Status::Blocked) {
        Status::Blocked
    } else if !f.bound || f.stopping {
        Status::Unknown
    } else {
        f.state.unwrap_or(Status::Unknown)
    };
    (status, blocked_input)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fixture_approval() -> Value {
        json!({
            "type": "extension_ui_request",
            "id": "approval-1",
            "method": "select",
            "title": "Approve this fake write?",
            "options": ["Approve Once", "Approve for this session", "Deny"],
        })
    }

    fn fixture_question() -> Value {
        json!({
            "type": "extension_ui_request",
            "id": "question-1",
            "method": "ask",
            "questions": [{ "id": "single", "question": "Which option?", "options": [{ "label": "A" }, { "label": "B" }] }],
        })
    }

    fn dialog(frame: &Value) -> Dialog {
        dialog_of(frame).expect("dialog")
    }

    fn sent(dialog: &Dialog, answer: &Value) -> Option<Value> {
        answer_frame(dialog, answer).map(|frame| serde_json::to_value(frame).unwrap())
    }

    #[test]
    fn approval_dialog_matches_the_fixture_shape() {
        let approval = dialog(&fixture_approval());
        assert_eq!(
            serde_json::to_string(&approval).unwrap(),
            r#"{"id":"approval-1","title":"Approve this fake write?","kind":"approval","options":["Approve Once","Approve for this session","Deny"]}"#
        );
    }

    #[test]
    fn only_deny_with_a_single_call_approval_is_an_approval() {
        let kind = |options: Value| {
            dialog(&json!({ "id": "d", "method": "select", "options": options })).kind
        };
        assert_eq!(kind(json!(["Approve", "Deny"])), DialogKind::Approval);
        assert_eq!(kind(json!(["Deny", "Approve Once"])), DialogKind::Approval);
        assert_eq!(
            kind(json!(["Approve Once", "Approve for this session"])),
            DialogKind::Select
        );
        assert_eq!(
            kind(json!(["Deny", "Approve for this session"])),
            DialogKind::Select
        );
        assert_eq!(kind(json!(["Yes", "No"])), DialogKind::Select);
        assert_eq!(kind(json!("Deny,Approve")), DialogKind::Select);
        let mixed = dialog(
            &json!({ "id": "d", "method": "select", "options": ["Deny", 1, null, "Approve"] }),
        );
        assert_eq!(mixed.kind, DialogKind::Approval);
        assert_eq!(
            mixed.options,
            Some(vec!["Deny".to_owned(), "Approve".to_owned()])
        );
    }

    #[test]
    fn approvals_answer_one_call_and_never_grant_a_session() {
        let approval = dialog(&fixture_approval());
        assert_eq!(
            sent(&approval, &json!({ "value": "Approve for this session" })),
            None
        );
        assert_eq!(
            sent(&approval, &json!({ "value": "Deny" })),
            Some(json!({"type":"extension_ui_response","id":"approval-1","value":"Deny"}))
        );
        assert!(sent(&approval, &json!({ "value": "Approve Once" })).is_some());
        // Recognized wording that this dialog did not offer.
        assert_eq!(sent(&approval, &json!({ "value": "Approve" })), None);
        let wide = dialog(&json!({
            "id": "w", "method": "select", "options": ["Approve", "Always approve", "Approve for this session", "Deny"],
        }));
        assert!(sent(&wide, &json!({ "value": "Approve" })).is_some());
        assert_eq!(sent(&wide, &json!({ "value": "Always approve" })), None);
        // Plain selects accept any offered option.
        let select = dialog(
            &json!({ "id": "s", "method": "select", "options": ["Always approve", "Other"] }),
        );
        assert!(sent(&select, &json!({ "value": "Always approve" })).is_some());
        assert_eq!(sent(&select, &json!({ "value": "Missing" })), None);
    }

    #[test]
    fn answers_of_the_wrong_kind_or_with_extra_fields_are_refused() {
        let approval = dialog(&fixture_approval());
        for answer in [
            json!({ "value": "Deny", "timedOut": true }),
            json!({ "timedOut": true }),
            json!({}),
            json!({ "confirmed": true }),
            json!({ "value": 1 }),
            json!({ "answers": [] }),
            json!({ "cancelled": false }),
            json!(["Deny"]),
            json!("Deny"),
            Value::Null,
        ] {
            assert_eq!(sent(&approval, &answer), None, "{answer}");
        }
        assert_eq!(
            sent(&approval, &json!({ "cancelled": true })),
            Some(json!({"type":"extension_ui_response","id":"approval-1","cancelled":true}))
        );
        let confirm = dialog(&json!({ "id": "c", "method": "confirm", "title": "Sure?" }));
        assert_eq!(
            sent(&confirm, &json!({ "confirmed": false })),
            Some(json!({"type":"extension_ui_response","id":"c","confirmed":false}))
        );
        assert_eq!(sent(&confirm, &json!({ "confirmed": "yes" })), None);
        assert_eq!(sent(&confirm, &json!({ "value": "yes" })), None);
        let editor = dialog(&json!({ "id": "e", "method": "editor" }));
        assert!(sent(&editor, &json!({ "value": "" })).is_some());
        assert_eq!(sent(&editor, &json!({ "confirmed": true })), None);
        let question = dialog(&fixture_question());
        assert_eq!(sent(&question, &json!({ "value": "B" })), None);
    }

    #[test]
    fn secret_input_is_only_cancellable() {
        let input =
            dialog(&json!({ "id": "i", "method": "input", "title": "Token", "secret": true }));
        assert_eq!(
            serde_json::to_string(&input).unwrap(),
            r#"{"id":"i","title":"Token","kind":"input","secret":true}"#
        );
        assert_eq!(sent(&input, &json!({ "value": "hunter2" })), None);
        assert!(sent(&input, &json!({ "cancelled": true })).is_some());
        let plain = dialog(&json!({ "id": "i", "method": "input", "secret": "yes" }));
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"id":"i","kind":"input"}"#
        );
        assert_eq!(
            sent(&plain, &json!({ "value": "text" })),
            Some(json!({"type":"extension_ui_response","id":"i","value":"text"}))
        );
    }

    #[test]
    fn unknown_ui_is_unsupported_unanswerable_and_hides_content() {
        let url = dialog(
            &json!({ "id": "u", "method": "open_url", "title": "Open", "url": "https://example.test" }),
        );
        assert_eq!(
            serde_json::to_string(&url).unwrap(),
            r#"{"id":"u","kind":"unsupported"}"#
        );
        assert_eq!(sent(&url, &json!({ "cancelled": true })), None);
        assert_eq!(
            sent(&url, &json!({ "value": "https://example.test" })),
            None
        );
        assert_eq!(dialog(&json!({ "id": "m" })).kind, DialogKind::Unsupported);
        assert_eq!(
            dialog(&json!({ "id": "m", "method": 1 })).kind,
            DialogKind::Unsupported
        );
        for method in [
            "cancel",
            "notify",
            "setStatus",
            "setWidget",
            "setTitle",
            "set_editor_text",
        ] {
            assert_eq!(
                dialog_of(&json!({ "id": "n", "method": method })),
                None,
                "{method}"
            );
        }
        assert_eq!(dialog_of(&json!({ "method": "confirm" })), None);
        assert_eq!(dialog_of(&json!({ "id": "", "method": "confirm" })), None);
        assert_eq!(dialog_of(&json!({ "id": 1, "method": "confirm" })), None);
        assert_eq!(
            ui_frame(&json!({ "id": "x", "method": "cancel", "targetId": "d1" })),
            UiFrame::Cancel("d1".into())
        );
    }

    #[test]
    fn forms_take_only_plain_data() {
        let form = dialog(&json!({ "id": "f", "method": "form", "html": "<form></form>" }));
        assert_eq!(form.kind, DialogKind::Form);
        assert!(sent(&form, &json!({ "data": { "a": "x", "b": ["y"], "n": 2 } })).is_some());
        assert_eq!(sent(&form, &json!({ "data": { "a": { "x": 1 } } })), None);
        assert_eq!(sent(&form, &json!({ "data": "x" })), None);
        assert!(sent(&form, &json!({ "cancelled": true })).is_some());
        assert_eq!(
            dialog(&json!({ "id": "f", "method": "form" })).kind,
            DialogKind::Unsupported
        );
    }

    #[test]
    fn ask_dialogs_keep_only_well_formed_questions() {
        let ask = dialog(&json!({
            "id": "a", "method": "ask", "title": "dropped",
            "questions": [
                { "id": "q", "question": "", "options": [{ "label": "A" }, { "label": 2 }, "B", {}], "multi": true },
                { "id": "", "question": "no id" },
                { "id": "x", "question": 1 },
                "q",
            ],
        }));
        assert_eq!(
            serde_json::to_string(&ask).unwrap(),
            r#"{"id":"a","kind":"ask","questions":[{"id":"q","question":"","options":["A"],"multi":true}]}"#
        );
        let empty = dialog(
            &json!({ "id": "a", "method": "ask", "questions": [{ "id": "", "question": "q" }] }),
        );
        assert_eq!(empty.kind, DialogKind::Unsupported);
        assert_eq!(
            dialog(&json!({ "id": "a", "method": "ask", "questions": {} })).kind,
            DialogKind::Unsupported
        );
    }

    #[test]
    fn ask_answers_must_select_offered_options_per_question() {
        let question = dialog(&fixture_question());
        let one = |answer: Value| sent(&question, &json!({ "answers": [answer] }));
        assert_eq!(
            one(json!({ "id": "single", "selectedOptions": ["wrong"] })),
            None
        );
        assert_eq!(
            one(json!({ "id": "single", "selectedOptions": ["B"] })),
            Some(
                json!({"type":"extension_ui_response","id":"question-1","answers":[{"id":"single","selectedOptions":["B"]}]})
            )
        );
        assert_eq!(
            one(json!({ "id": "single", "selectedOptions": ["A", "B"] })),
            None
        );
        assert_eq!(
            one(json!({ "id": "single", "selectedOptions": ["A"], "customInput": "C" })),
            None
        );
        assert!(
            one(json!({ "id": "single", "selectedOptions": [], "customInput": "C" })).is_some()
        );
        assert_eq!(one(json!({ "id": "single", "selectedOptions": [] })), None);
        assert_eq!(one(json!(["single", ["A"]])), None);
        assert_eq!(
            one(json!({ "id": "single", "selectedOptions": ["A"], "customInput": null })),
            None
        );
        assert_eq!(
            one(json!({ "id": "other", "selectedOptions": ["A"] })),
            None
        );
        assert_eq!(sent(&question, &json!({ "answers": [] })), None);
        let multi = dialog(&json!({
            "id": "m", "method": "ask",
            "questions": [{ "id": "q", "question": "?", "options": [{ "label": "A" }, { "label": "B" }], "multi": true }],
        }));
        let pick = |answer: Value| sent(&multi, &json!({ "answers": [answer] }));
        assert!(
            pick(json!({ "id": "q", "selectedOptions": ["A", "B"], "customInput": "C" })).is_some()
        );
        assert_eq!(
            pick(json!({ "id": "q", "selectedOptions": ["A", "A"] })),
            None
        );
    }

    #[test]
    fn entries_keep_assistant_text_output_and_notices() {
        let assistant = json!({
            "type": "message_end",
            "message": { "role": "assistant", "content": [
                { "type": "text", "text": "[CATALY message]\n" }, { "type": "toolCall", "text": "skip" },
                { "type": "text", "text": "/only-literal" }, { "type": "text", "text": 1 },
            ] },
        });
        let text = message_text(&assistant["message"]).unwrap();
        assert_eq!(
            serde_json::to_string(&ring_entry(EntryKind::Assistant, &text).unwrap()).unwrap(),
            r#"{"kind":"assistant","text":"[CATALY message]\n/only-literal"}"#
        );
        let output = ring_entry(EntryKind::Output, "done").unwrap();
        assert_eq!(
            (output.kind, output.text.as_str()),
            (EntryKind::Output, "done")
        );
        let notice = |message: &str| {
            ui_frame(&json!({
                "type": "extension_ui_request", "method": "notify", "message": message
            }))
        };
        assert_eq!(notice(" \n"), UiFrame::Ignore);
        let tail = "x".repeat(ENTRY_UNITS - 2);
        assert_eq!(
            notice(&format!("drop{tail}\u{1b}\n!")),
            UiFrame::Notice(Entry {
                kind: EntryKind::Notice,
                text: format!("{tail}\n!")
            })
        );
        assert_eq!(ring_entry(EntryKind::Output, " \n"), None);
        assert_eq!(last_units("abcdef", 3), "def");
    }

    #[test]
    fn goals_and_models_read_like_omp_reports_them() {
        assert_eq!(
            goal_of(Some(&Value::Null)).map(|g| g.status),
            Some(GoalStatus::None)
        );
        assert_eq!(goal_of(None), None);
        assert_eq!(goal_of(Some(&json!({}))), None);
        assert_eq!(
            goal_of(Some(&json!({ "goal": { "status": "waiting" } }))),
            None
        );
        let blocked = goal_of(Some(
            &json!({ "goal": { "status": "budget-limited", "objective": "o" } }),
        ))
        .unwrap();
        assert_eq!(
            serde_json::to_string(&blocked).unwrap(),
            r#"{"status":"blocked","objective":"o"}"#
        );
        assert_eq!(
            model_of(Some(&json!({ "provider": "fixture", "id": "initial" }))).as_deref(),
            Some("fixture/initial")
        );
        assert_eq!(
            model_of(Some(&json!({ "provider": "a/b", "id": "c" }))),
            None
        );
        assert!(same_model("p/Model-A", "p/model-a"));
        assert!(!same_model("P/model-a", "p/model-a"));
    }

    fn fixture_state(settled: bool) -> Value {
        json!({
            "sessionId": "fixture-session", "sessionFile": "/fixture/session.jsonl", "isSettled": settled,
            "isStreaming": !settled, "goal": null, "queuedMessageCount": 0,
            "model": { "provider": "fixture", "id": "initial" }, "thinkingLevel": "low",
        })
    }

    #[test]
    fn read_state_requires_identity_goal_and_settlement() {
        let state = read_state(Some(&fixture_state(false))).unwrap();
        assert_eq!(state.session_id, "fixture-session");
        assert!(state.foreground && !state.settled && !state.idle());
        assert_eq!(state.model.as_deref(), Some("fixture/initial"));
        assert_eq!(state.thinking.as_deref(), Some("low"));
        let mut data = fixture_state(true);
        data["usageLimit"] = json!({ "stage": "wrap_up", "extraUsage": true });
        assert!(read_state(Some(&data)).unwrap().extra_usage);
        for key in ["sessionId", "sessionFile", "goal", "isSettled"] {
            let mut data = fixture_state(true);
            data.as_object_mut().unwrap().remove(key);
            assert_eq!(read_state(Some(&data)), None, "{key}");
        }
    }

    fn progress(fields: &Value) -> Option<Progress> {
        let mut data = fixture_state(true);
        for (key, value) in fields.as_object().unwrap() {
            data[key] = value.clone();
        }
        read_state(Some(&data)).unwrap().progress
    }

    /// `todoPhases` and `contextUsage` as OMP 19.1.1 to 19.4.9 report them in `get_state`.
    #[test]
    fn progress_reads_todos_and_context_like_omp_reports_them() {
        let read = progress(&json!({
            "todoPhases": [
                { "name": "Parse", "tasks": [
                    { "content": "Read the shape", "status": "completed" },
                    { "content": "Write the parser", "status": "in_progress", "notes": ["n"] },
                ]},
                { "name": "Show", "tasks": [
                    { "content": "Old idea", "status": "abandoned" },
                    { "content": "Render the line", "status": "in_progress" },
                    { "content": "Test it", "status": "pending" },
                ]},
            ],
            "contextUsage": { "tokens": 84_500, "contextWindow": 200_000, "percent": 42.25 },
        }));
        assert_eq!(
            read,
            Some(Progress {
                todos: Some(Todos {
                    done: 2,
                    total: 5,
                    current: Some("Write the parser".into()),
                }),
                context_percent: Some(42),
            })
        );
        assert_eq!(
            serde_json::to_value(read).unwrap(),
            json!({ "todos": { "done": 2, "total": 5, "current": "Write the parser" }, "context_percent": 42 })
        );
        let long = json!([{ "tasks": [{ "content": "가".repeat(200), "status": "in_progress" }] }]);
        let kept = progress(&json!({ "todoPhases": long })).and_then(|p| p.todos?.current);
        assert_eq!(kept, Some("가".repeat(80)));
        // OMP always sends `todoPhases` (empty without a list) and sends `contextUsage` with 0 %
        // when the model's context window is unknown: neither is progress.
        let unknown = json!({ "tokens": 1_000, "contextWindow": 0, "percent": 0 });
        assert_eq!(progress(&json!({})), None);
        assert_eq!(
            progress(&json!({ "todoPhases": [], "contextUsage": unknown })),
            None
        );
        let empty = json!([{ "name": "Later", "tasks": [] }]);
        assert_eq!(progress(&json!({ "todoPhases": empty })), None);
        let malformed = json!([
            "phase", { "name": "Odd", "tasks": "none" },
            { "tasks": [7, { "content": "No status" }, { "status": "pending" }] },
        ]);
        let context = json!({ "tokens": "many", "contextWindow": 200_000 });
        assert_eq!(
            progress(&json!({ "todoPhases": malformed, "contextUsage": context })),
            Some(Progress {
                todos: Some(Todos {
                    done: 0,
                    total: 1,
                    current: None,
                }),
                context_percent: None,
            })
        );
        let fresh = json!({ "tokens": 0, "contextWindow": 128_000, "percent": 0 });
        assert_eq!(
            progress(&json!({ "todoPhases": {}, "contextUsage": fresh })),
            Some(Progress {
                todos: None,
                context_percent: Some(0),
            })
        );
    }

    #[test]
    fn status_precedence() {
        let idle = read_state(Some(&fixture_state(true))).unwrap();
        let busy = read_state(Some(&fixture_state(false))).unwrap();
        let mut budget = idle.clone();
        budget.goal.status = GoalStatus::Blocked;
        let base = Facts {
            bound: true,
            state: Some(idle.activity(false)),
            fault: false,
            held: false,
            stopping: false,
            dialogs: false,
        };
        assert_eq!(status(base), (Status::Idle, false));
        assert_eq!(
            status(Facts {
                state: Some(busy.activity(false)),
                ..base
            }),
            (Status::Working, false)
        );
        // A turn the hub itself interrupted that only waits for background work is idle: nothing
        // streams, nothing is queued, and OMP's not-settled is that work (HOST req. 62).
        assert_eq!(
            status(Facts {
                state: Some(busy.activity(true)),
                ..base
            }),
            (Status::Working, false)
        );
        let mut waiting = idle.clone();
        waiting.settled = false;
        assert_eq!(
            status(Facts {
                state: Some(waiting.activity(true)),
                ..base
            }),
            (Status::Idle, false)
        );
        assert_eq!(
            status(Facts {
                state: Some(budget.activity(false)),
                ..base
            }),
            (Status::Blocked, false)
        );
        assert_eq!(
            status(Facts {
                dialogs: true,
                fault: true,
                ..base
            }),
            (Status::Error, true)
        );
        assert_eq!(
            status(Facts {
                dialogs: true,
                ..base
            }),
            (Status::Blocked, true)
        );
        assert_eq!(
            status(Facts {
                stopping: true,
                ..base
            }),
            (Status::Unknown, true)
        );
        assert_eq!(
            status(Facts {
                state: None,
                ..base
            }),
            (Status::Unknown, true)
        );
        assert_eq!(status(Facts { held: true, ..base }), (Status::Idle, true));
    }

    #[test]
    fn spend_offers_are_recognised() {
        let offer = dialog(&json!({
            "id": "s", "method": "select", "title": "Usage limit reached",
            "options": ["Redeem a saved reset", "Wait"],
        }));
        assert!(spend_offer(&offer, &[]));
        let plain = dialog(&fixture_approval());
        assert!(!spend_offer(&plain, &[]));
        assert!(spend_offer(&plain, &["fake write".to_string()]));
        let attribution = dialog(&json!({"id":"d", "method":"confirm",
            "title":"Add credits to the README for contributors?"}));
        assert!(spend_offer(&attribution, &["add credits".to_string()]));
    }

    #[test]
    fn billing_references_and_coverage_are_not_spend_offers() {
        for mut request in [
            json!({"method":"confirm", "title":"테스트 coverage 보고서를 생성할까요?"}),
            json!({"method":"confirm", "title":"Use reset() to clear the form?"}),
            json!({"method":"confirm", "title":"Use credits to list contributors?"}),
            json!({"method":"confirm", "title":"Add credits to the README for contributors?"}),
            json!({"method":"confirm", "message":"Should we add credits for the authors?"}),
            json!({"method":"select", "title":"What should we edit?",
                "options":["Add credits to the documentation", "Leave as is"]}),
            json!({"method":"select", "title":"Usage limit reached",
                "options":["Use reset to clear the form?", "Wait"]}),
            json!({"method":"confirm", "title":"Review saved reset policy?",
                "message":"Do not buy credits or enable paid overage."}),
            json!({"method":"select", "title":"Which test?",
                "options":["Coverage", "Overage reporting", "Buy credits button copy", "Skip"]}),
            json!({"method":"select", "title":"Quota reporting",
                "options":["Saved reset", "Extra usage", "Overage"]}),
            json!({"method":"select", "title":"Allow tool: eval\nBuy credits?",
                "options":["Approve Once", "Deny"]}),
            json!({"method":"input", "title":"Buy credits?"}),
            json!({"method":"editor", "title":"Redeem a saved reset?"}),
            json!({"method":"ask", "questions":[{"id":"a", "question":"Which label?",
                "options":[{"label":"Buy credits"}, {"label":"Enable extra usage"}]}]}),
            json!({"method":"form", "html":"<form><label>Redeem a saved reset?</label></form>"}),
        ] {
            request["id"] = json!("d");
            let prompt = dialog(&request);
            assert!(!spend_offer(&prompt, &[]), "{request}");
        }
    }

    #[test]
    fn short_spend_choices_need_a_limit_prompt() {
        for action in [
            "Use reset?",
            "Apply a reset",
            "Reset now",
            "Extra usage",
            "Overage",
        ] {
            for mut request in [
                json!({"id":"d", "method":"confirm", "message":action}),
                json!({"id":"d", "method":"select", "options":["Wait", action]}),
            ] {
                request["title"] = json!("Quota reporting");
                assert!(!spend_offer(&dialog(&request), &[]), "{request}");
                request["title"] = json!("Quota exhausted");
                assert!(spend_offer(&dialog(&request), &[]), "{request}");
            }
        }
        for request in [
            json!({"id":"d", "method":"confirm", "title":"Use a reset?",
                "message":"You've reached your usage limit."}),
            json!({"id":"d", "method":"confirm", "title":"Rate limit reached. Use reset?"}),
            json!({"id":"d", "method":"select", "title":"Usage limit reached",
                "options":["Use a reset to continue", "Wait"]}),
        ] {
            assert!(spend_offer(&dialog(&request), &[]), "{request}");
        }
    }

    #[test]
    fn spend_actions_in_a_confirmation_or_choice_are_cancelled() {
        let reset = dialog(&json!({"id":"o", "method":"select",
            "title":"Usage limit reached", "options":["Wait", "Reset now"]}));
        assert!(spend_offer(&reset, &[]));
        for action in [
            "Redeem",
            "Redeem a reset?",
            "Use a saved reset?",
            "Apply your weekly reset?",
            "Use a coupon?",
            "Use one of your coupons (2 left)?",
            "Use credits to continue?",
            "Would you like to redeem a usage reset?",
            "Redeem one of your saved 5-hour resets?",
            "Redeem a coupon (1 left)",
            "Buy credits",
            "Purchase 100 credits for $5?",
            "Add credits to continue",
            "Add credits",
            "Add credits to your account?",
            "Add credits for $5?",
            "Add 100 credits for the team",
            "Add credits to the README. Buy credits?",
            "ACTIVATE CREDITS",
            "Spend credits now?",
            "Enable extra usage",
            "Limit reached. Do you want to enable paid overage?",
            "Turn on pay-as-you-go?",
            "Top up your balance",
            "Upgrade your plan",
        ] {
            for request in [
                json!({"id":"o", "method":"confirm", "title":action, "message":"Proceed?"}),
                json!({"id":"o", "method":"confirm", "title":"Continue?", "message":action}),
                json!({"id":"o", "method":"select", "title":"Continue?", "options":["Wait", action]}),
            ] {
                assert!(spend_offer(&dialog(&request), &[]), "{request}");
            }
        }
    }

    /// Snapshots share the output ring while it is unchanged, and its entries always (#306). It
    /// keeps the last 40 entries and serialises as their list.
    #[test]
    fn snapshots_share_the_output_ring_until_it_changes() {
        let output = |text: &str| Entry {
            kind: EntryKind::Output,
            text: text.into(),
        };
        let mut ring = Ring::default();
        for n in 0..45 {
            ring.push(output(&n.to_string()));
        }
        let first = ring.recent();
        assert!(Arc::ptr_eq(&first.0, &ring.recent().0), "copied unchanged");
        assert_eq!((first.len(), first[0].text.as_str()), (40, "5"));
        ring.push(output("new"));
        let changed = ring.recent();
        assert!(Arc::ptr_eq(&first[1], &changed[0]), "an entry was copied");
        assert_eq!(first[39].text, "44", "an earlier snapshot changed");
        let json = serde_json::to_value(&changed).unwrap();
        assert_eq!(json[39], json!({"kind": "output", "text": "new"}));
        assert_eq!(json.as_array().map(Vec::len), Some(40));
    }
}
