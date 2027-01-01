//! An owner chooses a model; OMP resolves it and proves the live change.

use std::borrow::Cow;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use super::record::{self, Record, State};
use super::{Caller, InboxGate, Lanes, status};
use crate::config::session::thinking_suffix;
use crate::host::Snapshot;
use crate::host::inbox::{LEAD, Message};
use crate::host::model::{ChangeTarget, CheckedChange, Choices, ModelState, Recovery};
use crate::host::{Control, Runtime};
use crate::hub::owner;
use crate::params as p;
use crate::store::lanes::{LaneWrite, MOVED_ON, Revision};

/// One desired selection per run, not an OMP mutation journal. Only the named
/// turn can be interrupted. After a confirmed interruption the next pin save
/// also admits the continuation, even if the hub restarts in between.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Request {
    pub(super) selector: String,
    pub(super) immediate: bool,
    #[serde(default)]
    effort_only: bool,
    interrupt: Option<(String, i64)>,
}

impl Request {
    fn pending(
        snap: &Snapshot,
        previous: Option<&Self>,
        selector: String,
        effort_only: bool,
        immediate: bool,
    ) -> Result<Self, String> {
        // A replacement keeps any continuation the earlier interruption is owed.
        let interrupted = previous.is_some_and(|r| r.immediate && r.interrupt.is_none());
        let interrupt = if immediate && snap.in_turn() && !interrupted {
            let token =
                crate::host::running_turn(snap).ok_or("the active turn cannot be identified")?;
            Some((snap.handle.clone(), token))
        } else {
            None
        };
        Ok(Self {
            selector,
            effort_only,
            immediate: interrupted || interrupt.is_some(),
            interrupt,
        })
    }
}

/// A ticket identifies the particular selection in effect when a check was observed.
/// Replaying an old event cannot consume a replacement, even on the same run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct OnFailure {
    ticket: String,
    /// Order by the owner's hand-off, not by when the bridge got around to acting.
    #[serde(default)]
    admitted_ms: i64,
    pub(super) check: Option<String>,
    pub(super) change: Request,
}

impl Record {
    /// A named check matches only that PR check, not a local submission.
    pub(crate) fn failure_ticket(&self, check: Option<&str>) -> Option<&str> {
        let armed = self.watch.on_failure.as_ref()?;
        if let Some(name) = &armed.check
            && !check.is_some_and(|actual| actual.eq_ignore_ascii_case(name))
        {
            return None;
        }
        Some(&armed.ticket)
    }

    /// A different conversation cannot inherit either kind of switch.
    pub(super) fn clear_model_choices(&mut self) -> bool {
        self.watch.on_failure = None;
        self.model_request.take().is_some()
    }
}

pub(super) enum Source<'a> {
    Control(Caller),
    Thread { handle: &'a str, session: &'a str },
}

impl Source<'_> {
    fn matches(&self, rec: &Record) -> bool {
        match *self {
            Self::Control(_) => true,
            Self::Thread { handle, session } => {
                rec.handle.as_deref() == Some(handle) && rec.session_id.as_deref() == Some(session)
            }
        }
    }
}

struct Live<S> {
    rec: Record,
    rev: Revision,
    session: Arc<S>,
}

fn validate(selector: &str) -> Result<(), String> {
    if Recovery::parse(selector).is_none()
        && let Some(error) = record::model_error(selector)
    {
        return Err(error);
    }
    Ok(())
}

/// A free-form name is a hint, not a selector. The live session's OMP
/// knows the catalogue; never choose the first result from a truncated list.
fn unique_choice(mut found: Choices) -> Result<String, String> {
    match found.total {
        0 => {
            Err("model not found in this work session; use models to see available choices".into())
        }
        1 => found
            .models
            .pop()
            .ok_or_else(|| "OMP did not return its matching model".into()),
        n => Err(format!(
            "Ambiguous model ({n} matches); ask which provider/id: {}",
            crate::sys::secrets::mask_all(&found.models.join(", "))
        )),
    }
}

/// Leave qualified selectors intact, including literal IDs ending in an
/// effort name. A bare effort edits the routed live model, not a stale pin.
async fn qualify<'a>(
    session: &impl Control,
    snap: &Snapshot,
    raw: &'a str,
) -> Result<(Cow<'a, str>, bool), String> {
    if raw.contains('/') {
        validate(raw)?;
        return Ok((Cow::Borrowed(raw), false));
    }
    let (hint, effort) =
        thinking_suffix(raw).map_or((raw, None), |(id, level)| (id.trim(), Some(level)));
    let mut model = if hint.is_empty() {
        snap.routed_model()
            .ok_or("OMP has not reported the current model")?
    } else {
        unique_choice(session.model_choices(hint).await?)?
    };
    if let Some(level) = effort {
        model.push(':');
        model.push_str(level);
    }
    validate(&model)?;
    Ok((Cow::Owned(model), hint.is_empty()))
}

/// A literal catalog ID wins over a suffix in OMP. It is a valid explicit
/// selection but never permission to change models on a bare effort request.
async fn preflight(
    session: &impl Control,
    snap: &Snapshot,
    selector: &str,
    effort_only: bool,
) -> Result<CheckedChange, String> {
    let checked = session.check_model_switch(selector).await?;
    let current = session.snapshot();
    if current.view != snap.view {
        return Err(MOVED_ON.into());
    }
    if effort_only {
        let live = ModelState {
            model: current.model.as_deref(),
            upstream: current.upstream.as_deref(),
            ..ModelState::default()
        };
        let resolved = &checked.resolution;
        if resolved.requested.is_none() || !resolved.matches_model(live) {
            return Err(format!(
                "OMP cannot select {selector} as an effort on the current model"
            ));
        }
    }
    Ok(checked)
}

async fn refresh_current(session: &impl Control, rec: &Record) -> Result<Arc<Snapshot>, String> {
    session.refresh().await?;
    let snap = session.snapshot();
    if snap.session_id != rec.session_id {
        return Err(MOVED_ON.into());
    }
    Ok(snap)
}

fn allow_change(rec: &Record) -> Result<(), String> {
    if rec.state == State::Starting {
        return Err("the work session is still starting; retry after startup".into());
    }
    Ok(())
}

fn selection(model: String, thinking: Option<String>) -> String {
    match thinking {
        Some(level) => format!("{model}:{level}"),
        None => model,
    }
}

impl<R: Runtime> Lanes<R> {
    /// The live processes the ops panel can select, with each lane's key and process handle.
    pub(crate) fn live_model_sessions(&self) -> Vec<(String, Arc<Snapshot>)> {
        self.live_map()
            .iter()
            .filter(|(_, session)| session.alive())
            .map(|(key, session)| (key.clone(), session.snapshot()))
            .collect()
    }

    /// The running process for this lane, if there is one.
    pub(crate) fn live_model_session(&self, key: &str) -> Option<Arc<R::Session>> {
        self.session(key)
    }

    /// Discovery reads the selected conversation, never the hub's own provider list.
    async fn list_models(session: &R::Session, rec: &Record, query: &str) -> Result<Value, String> {
        let found = session.model_choices(query).await?;
        let snap = session.snapshot();
        if snap.session_id != rec.session_id {
            return Err(MOVED_ON.into());
        }
        let mut out = json!({ "key": rec.key, "models": found.models, "total": found.total });
        status::mark_model(&mut out, rec, Some(&snap));
        Ok(out)
    }

    async fn control_model_word(
        &self,
        key: &str,
        input: &Value,
        caller: &Caller,
    ) -> Result<Option<owner::Word>, String> {
        match caller {
            Caller::Owner => Ok(None),
            Caller::Lead => owner::lifecycle_word(&self.env.store, input, key)
                .await
                .map(Some),
        }
    }

    async fn live_model_word(
        &self,
        key: &str,
        input: &Value,
        source: Source<'_>,
        session: &R::Session,
    ) -> Result<Option<owner::Word>, String> {
        match source {
            Source::Control(caller) => self.control_model_word(key, input, &caller).await,
            Source::Thread {
                handle,
                session: id,
            } => {
                let snap = session.snapshot();
                if snap.handle != handle || snap.session_id.as_deref() != Some(id) {
                    return Err(MOVED_ON.into());
                }
                // A fast tool call can precede the watch's first delivery check.
                self.mailbox(key)
                    .confirm_received(&snap)
                    .await
                    .map_err(|e| e.to_string())?;
                owner::thread_word(&self.env.store, input, key)
                    .await
                    .map(Some)
            }
        }
    }

    /// The choice can fire even with OMP offline. Only a thread needs the
    /// live binding to prove who is cancelling it.
    async fn cancel_control(
        &self,
        key: &str,
        input: &Value,
        revision: Option<&str>,
        caller: &Caller,
    ) -> Result<Value, String> {
        let (rec, rev) = self.control_record(key, revision).await?;
        if rec.intent.is_some() {
            return Err(MOVED_ON.into());
        }
        let word = self.control_model_word(key, input, caller).await?;
        self.failure_choice(rec, rev, word, input, None).await
    }

    pub(super) async fn model_control(
        self: &Arc<Self>,
        key: &str,
        input: &Value,
        revision: Option<&str>,
        source: Source<'_>,
    ) -> Result<Value, String> {
        let op = p::OP.some(input)?;
        let raw = match op {
            "models" | "model.cancel" => p::MODEL.text(input).unwrap_or_default(),
            _ => p::MODEL.some(input)?,
        };
        let immediate = p::IMMEDIATE.flag(input);
        let recover = op != "models" && raw.starts_with("recover:");
        let direct = matches!(source, Source::Control(Caller::Owner));
        if recover && !direct {
            return Err("only the owner may recover a model change".into());
        }
        if recover && immediate {
            return Err("model recovery cannot interrupt a turn".into());
        }
        let conditional = matches!(op, "model.on_failure" | "model.cancel");
        if conditional && (immediate || recover) {
            return Err("a conditional switch cannot interrupt a turn or recover a change".into());
        }
        if direct && op == "model" {
            validate(raw)?;
        }
        // A correction names the recovery observed before waiting, not a later failure.
        let correction = if direct && !recover && op == "model" {
            self.session(key)
                .and_then(|s| s.model_recovery())
                .filter(|r| r.persist)
                .map(|r| r.id)
        } else {
            None
        };
        let turn = self.turn(key).await?;
        if let ("model.cancel", Source::Control(caller)) = (op, &source) {
            return self.cancel_control(key, input, revision, caller).await;
        }
        let (mut rec, rev, session) = self.control_session(key, revision).await?;
        if rec.intent.is_some() || !source.matches(&rec) {
            return Err(MOVED_ON.into());
        }
        if op == "models" {
            return Self::list_models(&session, &rec, raw).await;
        }
        allow_change(&rec)?;
        if !recover && session.model_recovery().map(|r| r.id) != correction {
            return Err("model change pending or moved on; check the work session".into());
        }
        let inbox = self.inboxes.gate(key);
        let mut waiting = inbox.writer.lock().await;
        let word = self.live_model_word(key, input, source, &session).await?;
        if conditional {
            let target = (op == "model.on_failure").then_some((&*session, raw));
            return self.failure_choice(rec, rev, word, input, target).await;
        }
        let mut selector = Cow::Borrowed(raw);
        let mut checked = None;
        if !recover && correction.is_none() {
            let snap = refresh_current(&*session, &rec).await?;
            let mut effort_only = false;
            if !direct {
                (selector, effort_only) = qualify(&*session, &snap, raw).await?;
            }
            let queue = snap.in_turn() || snap.background_pending || rec.model_request.is_some();
            if queue || word.is_some() {
                checked = Some(preflight(&*session, &snap, &selector, effort_only).await?);
            }
            if queue {
                let request = Request::pending(
                    &snap,
                    rec.model_request.as_ref(),
                    selector.into_owned(),
                    effort_only,
                    immediate,
                )?;
                let reply = format!("queued model change to {}", request.selector);
                rec.watch.on_failure = None;
                rec.model_request = Some(request);
                let owner = word.map(|w| w.admission(&format!("work.model:{key}")));
                // Signal before awaiting the store: a cancelled bridge call can still commit.
                *waiting = true;
                inbox.sent.notify_one();
                self.save_record(&rec, Some(rev), None, owner).await?;
                return Ok(Value::String(reply));
            }
        }
        if let Some(word) = word {
            owner::once(&self.env.store, &word, &format!("work.model:{key}")).await?;
        }
        let resume = (recover || correction.is_some()).then(|| Arc::clone(&session));
        let live = Live { rec, rev, session };
        let (model, level) = self
            .apply_pin(live, &selector, checked, None, Some(turn))
            .await?;
        if let Some(session) = resume {
            // The failed readback held the host's input barrier during the watch's flush.
            drop(waiting);
            self.flush_inbox(key, &session, false).await;
        }
        Ok(Value::String(if direct {
            model
        } else {
            selection(model, level)
        }))
    }

    async fn failure_choice(
        &self,
        mut rec: Record,
        rev: Revision,
        word: Option<owner::Word>,
        input: &Value,
        target: Option<(&R::Session, &str)>,
    ) -> Result<Value, String> {
        // An equal timestamp cannot prove that the owner spoke after this choice.
        if let (Some(word), Some(armed)) = (&word, &rec.watch.on_failure)
            && word.admitted_ms <= armed.admitted_ms
        {
            return Err(MOVED_ON.into());
        }
        let reply = if let Some((session, raw)) = target {
            if rec.model_request.is_some() {
                return Err("finish the current model change before arming another".into());
            }
            let check = match p::NAME.raw(input) {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) if name.trim().is_empty() => None,
                Some(_) => Some(p::NAME.need(input, 160, true)?.to_owned()),
            };
            let snap = refresh_current(session, &rec).await?;
            let (selector, effort_only) = qualify(session, &snap, raw).await?;
            preflight(session, &snap, &selector, effort_only).await?;
            let change = Request::pending(&snap, None, selector.into_owned(), effort_only, false)?;
            let trigger = check.as_ref().map_or_else(
                || "a submitted command check or linked PR check".to_string(),
                |name| format!("linked PR check {name}"),
            );
            let reply = format!(
                "armed once for this run: switch to {} if {trigger} fails; not applied",
                change.selector
            );
            rec.watch.on_failure = Some(Box::new(OnFailure {
                ticket: crate::host::random_hex(16),
                admitted_ms: word
                    .as_ref()
                    .map_or_else(crate::sys::now_ms, |w| w.admitted_ms),
                check,
                change,
            }));
            reply
        } else {
            let armed = rec
                .watch
                .on_failure
                .take()
                .ok_or("no conditional model change")?;
            format!(
                "cancelled conditional model change to {}",
                armed.change.selector
            )
        };
        let admission = word.map(|w| w.admission(&format!("work.model:{}", rec.key)));
        let note = if target.is_some() {
            "armed conditional model change"
        } else {
            "cancelled conditional model change"
        };
        self.save_record(&rec, Some(rev), Some(note.into()), admission)
            .await?;
        Ok(Value::String(reply))
    }

    /// The caller holds the lane turn and commits the promotion with the proof or
    /// before advancing the PR cursor. The existing watch applies and confirms it.
    pub(super) async fn activate_failure(&self, rec: &mut Record, ticket: &str) -> bool {
        if !rec.open() || rec.intent.is_some() || rec.pending_reopen.is_some() {
            return false;
        }
        let Some(armed) = rec.watch.on_failure.take_if(|a| a.ticket == ticket) else {
            return false;
        };
        rec.model_request = Some(armed.change);
        let inbox = self.inboxes.gate(&rec.key);
        *inbox.writer.lock().await = true;
        inbox.sent.notify_one();
        true
    }

    /// Recovery can bind the session after the event. Queue against the recorded
    /// run now rather than dropping the event while its OMP process is absent.
    pub(super) async fn pr_check_failed(
        &self,
        key: &str,
        run: &str,
        ticket: &str,
    ) -> Result<OwnedMutexGuard<()>, String> {
        let turn = self.turn(key).await?;
        if let Some((mut rec, rev)) = self.open_row(key).await?
            && rec.run_id == run
            && self.activate_failure(&mut rec, ticket).await
        {
            self.save(&rec, Some(rev), None).await?;
        }
        Ok(turn)
    }

    /// Changes the live conversation the owner selected and saves its verified pin for restarts.
    pub(crate) async fn change_panel_model(
        self: &Arc<Self>,
        key: &str,
        handle: &str,
        session_id: &str,
        selector: &str,
        authorized: impl Fn() -> bool + Send + Sync,
    ) -> Result<String, String> {
        let target = ChangeTarget {
            session_id,
            authorized: &authorized,
        };
        validate(selector)?;
        let turn = self.turn(key).await?;
        target.authorize()?;
        let (rec, rev, session) = self.control_session(key, None).await?;
        if session.snapshot().handle != handle {
            return Err("the work session changed".into());
        }
        allow_change(&rec)?;
        if rec.model_request.is_some() || session.model_recovery().is_some() {
            return Err("model change pending or moved on; check the work session".into());
        }
        let live = Live { rec, rev, session };
        let (model, thinking) = self
            .apply_pin(live, selector, None, Some(target), Some(turn))
            .await?;
        Ok(selection(model, thinking))
    }

    /// The existing lane watch owns deferred changes. No task waits holding the
    /// lane turn while inference runs. A restart already holds the turn.
    pub(super) async fn drive_model(
        self: &Arc<Self>,
        key: &str,
        session: &Arc<R::Session>,
        inbox: &InboxGate,
        locked: bool,
    ) -> bool {
        if !*inbox.writer.lock().await {
            return false;
        }
        let turn = if locked {
            None
        } else if let Ok(turn) = self.turn(key).await {
            Some(turn)
        } else {
            return false;
        };
        let Ok((rec, rev, current)) = self.control_session(key, None).await else {
            return false;
        };
        if rec.intent.is_some() || !Arc::ptr_eq(session, &current) {
            return false;
        }
        let Some(request) = rec.model_request.as_ref() else {
            *inbox.writer.lock().await = false;
            return true;
        };
        let selector = request.selector.clone();
        let live = Live {
            rec,
            rev,
            session: current,
        };
        let result = match self.advance_model(live, &selector).await {
            Ok(None) => return false,
            Ok(Some(chosen)) => Ok(chosen),
            Err(why) => {
                if !session.alive() {
                    return false;
                }
                // A lost acknowledgement belongs to OMP's model journal. Never
                // replay it as another desired selection.
                self.keep_locked_if(key, |r| r.model_request.take().is_some())
                    .await;
                Err(why)
            }
        };
        *inbox.writer.lock().await = false;
        drop(turn);
        self.model_result(key, &selector, result.as_deref().map_err(String::as_str))
            .await;
        true
    }

    async fn advance_model(
        self: &Arc<Self>,
        mut live: Live<R::Session>,
        selector: &str,
    ) -> Result<Option<String>, String> {
        let session = &live.session;
        if session.model_recovery().is_some() {
            return Err("a previous model change is awaiting confirmation".into());
        }
        if let Some(request) = &mut live.rec.model_request
            && let Some((handle, token)) = request.interrupt.take()
        {
            request.immediate =
                session.snapshot().handle == handle && session.interrupt_for_model(token).await?;
            live.rev = self.save(&live.rec, Some(live.rev), None).await?;
        }
        session.refresh().await?;
        let snap = session.snapshot();
        if snap.session_id != live.rec.session_id {
            return Err(MOVED_ON.into());
        }
        if snap.in_turn() || snap.background_pending || !snap.fresh {
            return Ok(None);
        }
        let effort_only = live
            .rec
            .model_request
            .as_ref()
            .is_some_and(|r| r.effort_only);
        let session = Arc::clone(session);
        let change = async {
            let checked = preflight(&*session, &snap, selector, effort_only).await?;
            self.apply_pin(live, selector, Some(checked), None, None)
                .await
        };
        match change.await {
            Ok((model, thinking)) => Ok(Some(selection(model, thinking))),
            // OMP can start a turn between the readback and its mutation lock.
            Err(_) if session.snapshot().in_turn() && session.model_recovery().is_none() => {
                Ok(None)
            }
            Err(why) => Err(why),
        }
    }

    /// Only OMP's confirmed resolution becomes the next launch pin.
    async fn apply_pin(
        self: &Arc<Self>,
        live: Live<R::Session>,
        selector: &str,
        checked: Option<CheckedChange>,
        target: Option<ChangeTarget<'_>>,
        turn: Option<OwnedMutexGuard<()>>,
    ) -> Result<(String, Option<String>), String> {
        let Live {
            mut rec,
            rev,
            session,
        } = live;
        let persist = session.persist_model(selector)?;
        let resolved = match checked {
            Some(checked) => session.set_checked_model(checked).await?,
            None => session.set_model_for(selector, target).await?,
        };
        if let Some(target) = target {
            target.authorize()?;
        }
        if !persist {
            return Ok((resolved.model(), resolved.requested));
        }
        if !session.alive() || session.snapshot().session_id != rec.session_id {
            return Err(MOVED_ON.into());
        }
        rec.model = resolved.model();
        rec.thinking = resolved.requested;
        rec.watch.on_failure = None;
        let resume = if rec.model_request.take().is_some_and(|r| r.immediate) {
            Some(Box::new(self.mailbox(&rec.key).offer(&Message {
                sender: LEAD.into(),
                text: "The owner switched models during your turn. Continue the same work from the last checkpoint. Check prior effects before repeating any action.".into(),
                urgent: true,
                owner: false,
                identity: None,
                request_id: None,
            })?))
        } else {
            None
        };
        let journaled = resolved.change.is_some() && turn.is_some();
        let lanes = Arc::clone(self);
        let commit = async move {
            let _turn = turn;
            let receipt = resolved.change.as_deref();
            let save = Self::record_save(&rec, Some(rev), None, None)?;
            let write = if receipt.is_some() || resume.is_some() {
                LaneWrite::ModelSave {
                    save: Box::new(save),
                    change: receipt.map(|c| (c.key.clone(), c.id.clone())),
                    resume,
                }
            } else {
                save
            };
            lanes.commit_record(&rec, write).await.map_err(|error| {
                format!(
                    "Live work session model changed to {}. Saving the work session model pin failed ({error}).",
                    rec.model
                )
            })?;
            if let Some(change) = receipt {
                session.finish_model(change).await?;
            }
            Ok((rec.model, rec.thinking))
        };
        // Keep the turn through the journal commit if a caller disconnects.
        if journaled {
            tokio::spawn(commit).await.map_err(|e| e.to_string())?
        } else {
            commit.await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn offline_owner_cancel_checks_the_revision_of_a_legacy_choice() {
        let (store, _writer, dir) = crate::store::tests::open_temp("offline-cancel");
        let (lanes, mut rec) = super::super::tests::registration_lane(store, &dir).await;
        let (_, before) = lanes.load(&rec.key).await.unwrap();
        rec.watch.on_failure = Some(
            serde_json::from_value(json!({
                "ticket": "original",
                "change": {"selector": "fake/second", "immediate": false}
            }))
            .unwrap(),
        );
        let armed = lanes
            .save(&rec, Some(before), Some("armed".into()))
            .await
            .unwrap();
        let input = json!({"op":"model.cancel", "key":rec.key});
        let cancel = |revision| {
            lanes.model_control(&rec.key, &input, revision, Source::Control(Caller::Owner))
        };
        let stale = super::super::revision_text(before);
        assert_eq!(cancel(Some(&stale)).await.unwrap_err(), MOVED_ON);
        let current = super::super::revision_text(armed);
        cancel(Some(&current)).await.unwrap();
        let (saved, after) = lanes.load(&rec.key).await.unwrap();
        assert!(saved.failure_ticket(None).is_none());
        assert_eq!(after.1, armed.1 + 1);
    }
}
