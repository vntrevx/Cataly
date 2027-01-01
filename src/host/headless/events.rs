//! Apply subscribed RPC events in order, including journal boundaries before turn notifications.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};

use omp_rpc::{
    AvailableCommandsUpdateEvent, CommandOutputEvent, NoticeEvent, NotifyType, PromptResultEvent,
    PromptStatus, RetryFallbackAppliedEvent, StopReason,
};
use serde::Deserialize;
use serde_json::Value;

use super::{Inner, PendingDialog, Settings, State, advertised_workflows, wire_name};
use crate::host::dialogs::{self, Dialog, EntryKind, UiFrame};
use crate::host::{
    AssistantMessage, Role, SessionEvent, Settle, WakeRefusal, cut_message, fallback_cause, inbox,
};
use crate::log;
use crate::omp::{rpc::frame_type, transcript};
use crate::store::Store;
use crate::sys::now_ms;

/// Session events to keep with `set_event_filter`, leaving out full streaming snapshots.
/// OMP sends command output, UI requests, prompt results and settlement outside this filter.
pub(super) const SESSION_EVENTS: &[&str] = &[
    "agent_start",
    "agent_end",
    "message_end",
    "retry_fallback_applied",
    "model_changed",
    "rpc_frame_error",
    "notice",
];

impl Settings {
    /// An OMP that refuses the filter keeps sending every event, which the session ignores.
    pub(super) fn events(&self) -> Vec<String> {
        let mut events: Vec<_> = SESSION_EVENTS.iter().map(|e| (*e).to_owned()).collect();
        if self.workflow_store.is_some() {
            events.push("available_commands_update".into());
        }
        events
    }
}

/// The `source` of OMP's cost-gate notices: `level: "error"` when it refused a request at the cost
/// cap, `level: "warning"` when spending passed the warning threshold (which refuses nothing).
const COST_GATE: &str = "cost-gate";

fn stop_reason(message: &Value) -> Option<StopReason> {
    wire_name(message["stopReason"].as_str()?).ok()
}

/// Failure reporting and journal matching follow the same assistant, even when a tool
/// result or a new user input closes the frame.
fn last_assistant(messages: &[Value]) -> Option<&Value> {
    messages
        .iter()
        .rfind(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
}

/// How a run OMP ended for good failed: its last assistant message stopped on an error (OMP's
/// retries and fallbacks are over once the run ends). `.0` is OMP's error, masked and on one line;
/// `.1` the inbox deliveries, not request tags quoted in their bodies; `.2` whether the provider
/// refused the turn or its content filter blocked it ([`filtered`]).
/// An interrupt or the cost cap ends a run `aborted`,
/// which is told elsewhere or not at all.
pub(super) fn run_failure(frame: &Value) -> Option<(String, Vec<String>, bool)> {
    let messages = frame.get("messages")?.as_array()?;
    let last = last_assistant(messages)?;
    if stop_reason(last)? != StopReason::Error {
        return None;
    }
    let why = last
        .get("errorMessage")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or("the model request failed");
    let inputs = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .filter_map(|m| {
            let content = m.get("content")?;
            let text = content.as_str().or_else(|| {
                content
                    .as_array()?
                    .iter()
                    .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))?
                    .get("text")?
                    .as_str()
            })?;
            // Managed workflows fence the original batch. Only its first marker counts.
            text.lines()
                .find_map(inbox::delivery_id)
                .filter(|id| id.len() <= 32)
                .map(str::to_owned)
        })
        .collect();
    let message = crate::jobs::event::one_line(
        &crate::sys::secrets::mask(why),
        crate::jobs::event::TEXT_MAX,
    );
    let refused = filtered(last, &message);
    Some((message, inputs, refused))
}

/// How OMP words a provider's refusal or content filter in `errorMessage`, lowercased: OpenAI-style
/// `finish_reason: content_filter` and `incomplete: content_filter`, Gemini's and Bedrock's
/// "blocked by content filters" and guardrails, Anthropic's "flagged by safety filters" and its
/// cyber safeguards. A refusal (`Refusal (cyber): ...`) starts with its own word.
const FILTERED: [&str; 7] = [
    "finish_reason: content_filter",
    "incomplete: content_filter",
    "blocked by content filter",
    "flagged by safety filter",
    "guardrail_intervened",
    "cyber_policy",
    "safeguards flagged",
];

/// Prefer OMP's structured reason. Match a provider outcome rather than an arbitrary mention
/// of a guardrail or filter in a configuration error.
fn filtered(message: &Value, why: &str) -> bool {
    if matches!(
        message.pointer("/stopDetails/type").and_then(Value::as_str),
        Some("content_filter" | "refusal")
    ) {
        return true;
    }
    let cause = fallback_cause(why);
    let kind = cause.split_once(" (").map_or(cause, |(kind, _)| kind);
    if kind.eq_ignore_ascii_case("refusal") || kind.eq_ignore_ascii_case("content_filter") {
        return true;
    }
    let why = why.to_ascii_lowercase();
    FILTERED.iter().any(|p| why.contains(p))
}

/// A provider code takes precedence over prose. Without one, match the *subject* of
/// the failure, not a suffix shared by context, disk and other local limits.
pub(super) fn is_usage_limit(code: Option<&str>, message: Option<&str>) -> bool {
    static USAGE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?ix)
            (?:^|:\s*"?|[.!?]\s+)\s*(?:(?:http\s+)?(?:402|429)\s+)?
            (?:
                (?:your\s+)?(?:(?:provider|account|api|plan|usage|weekly|monthly)\s+)?
                (?:usage[\s_-]limit|quota|allowance|credits)
                (?:\s+(?:has\s+been|have\s+been|is|are))?[\s_-]+(?:reached|exceeded|exhausted)\b
              | (?:you(?:['’]ve|\s+have)?\s+)?(?:hit|reached|exceeded|exhausted)\s+
                (?:your|the)\s+(?:(?:current|plan|weekly|monthly)\s+)?
                (?:(?:chatgpt\s+)?usage[\s-]limit|quota|allowance|credits)\b
              | insufficient[\s_]+(?:quota|credits)\b
              | (?:your\s+)?credit\s+balance\s+is\s+too\s+low\b
              | usage[\s_-]limit\s*(?:$|[.!?:"])
            )"#,
        )
        .ok()
    });
    match code {
        Some(code) => matches!(
            code,
            "usage_limit"
                | "usage_limit_reached"
                | "usage_limit_exceeded"
                | "usage_not_included"
                | "quota_exceeded"
                | "quota_exhausted"
                | "insufficient_quota"
                | "insufficient_credits"
                | "credits_exhausted"
                | "allowance_exhausted"
        ),
        None => message.is_some_and(|text| USAGE.as_ref().is_none_or(|usage| usage.is_match(text))),
    }
}

/// Whether a fallback reason names a usage or rate limit of the model OMP left (`429
/// rate_limit_error`, `usage_limit_reached` read with spaces): the cooldown OMP then holds ends the
/// fallback (see [`crate::host::OnFallback::limit`]).
pub(super) fn limit_reached(reason: &str) -> bool {
    static RATE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?ix)
            (?:^|:\s*"?|[.!?]\s+)\s*(?:(?:http\s+)?429\s+)?
            (?:
                rate[\s_-]limit(?:[\s_-](?:error|exceeded|reached)\b|\s*(?:$|[.!?:"]))
              | too\s+many\s+requests\b
              | (?:this\s+request\s+would\s+exceed|you(?:['’]ve|\s+have)?\s+(?:hit|reached|exceeded))
                \s+your\s+(?:account['’]s\s+)?rate[\s-]limit\b
            )"#,
        )
        .ok()
    });
    is_usage_limit(None, Some(reason)) || RATE.as_ref().is_none_or(|rate| rate.is_match(reason))
}

impl Inner {
    fn queue_readback(self: &Arc<Self>) {
        if self.readback_queued.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = Arc::clone(self);
        crate::sys::spawn_detached(async move {
            me.readback_queued.store(false, Ordering::Release);
            let _ = me.readback().await;
        });
    }

    fn terminal_requires_file(frame: &Value) -> bool {
        // OMP defers its first file until it has a durable assistant message.
        // Unknown/legacy events still require the transcript.
        frame
            .get("messages")
            .and_then(Value::as_array)
            .is_none_or(|messages| {
                messages.iter().any(|message| {
                    message.get("role").and_then(Value::as_str) == Some("assistant")
                        && !matches!(
                            stop_reason(message),
                            Some(StopReason::Error | StopReason::Aborted)
                        )
                })
            })
    }

    /// Register an ambiguous journal boundary before announcing the end to subscribers.
    /// OMP sends no persisted entry ID in its RPC events, so identify the assistant using
    /// the message identity in both the event and the file, not the file's tail at read time.
    fn note_turn_end(&self, frame: &Value, continuing: bool) {
        let Some(store) = &self.settings.model_store else {
            return;
        };
        if self.worker.is_some() {
            return;
        }
        let Some(last) = frame
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|messages| last_assistant(messages))
        else {
            return;
        };
        let Some(message) = AssistantMessage::of(last) else {
            return;
        };
        if continuing && !matches!(message.stop.as_str(), "error" | "aborted") {
            return;
        }
        // A final answer already marks its own boundary in the journal. Only an
        // ambiguous end needs a journal scan and a durable outcome.
        if transcript::final_text(last).is_some() {
            return;
        }
        let Some(file) = self.lock().bound.as_ref().map(|(_, path)| path.clone()) else {
            return;
        };
        let pending = store.recording_turn(&file);
        let store = store.clone();
        crate::sys::spawn_detached(async move {
            Self::record_turn_end(&store, file, message, continuing).await;
            drop(pending);
        });
    }

    async fn record_turn_end(
        store: &Store,
        file: String,
        message: AssistantMessage,
        continuing: bool,
    ) {
        use crate::store::lead::TurnBoundary;
        let path = PathBuf::from(&file);
        let boundary =
            crate::sys::blocking(move || transcript::ended_message(&path, &message)).await;
        match boundary {
            Ok(Ok(Some((entry, unanswered)))) => {
                let outcome = if continuing {
                    TurnBoundary::Continued
                } else if unanswered {
                    TurnBoundary::EndedWithoutAnswer
                } else {
                    TurnBoundary::Answered
                };
                if let Err(why) = store
                    .lead(crate::store::lead::LeadWrite::TurnEnd {
                        file,
                        entry,
                        outcome,
                    })
                    .await
                {
                    log::warn("turn end not recorded", &[("error", &why)]);
                }
            }
            Ok(Ok(None)) => log::warn("no journal entry for the OMP turn end", &[("file", &file)]),
            Ok(Err(why)) => log::warn("turn end not read", &[("file", &file), ("error", &why)]),
            Err(why) => log::warn(
                "turn end read task failed",
                &[("file", &file), ("error", &why)],
            ),
        }
    }

    pub(super) fn on_agent_end(self: &Arc<Self>, frame: &Value) {
        let awaiting = frame.get("awaitingAsyncWork") == Some(&Value::Bool(true));
        let will_continue = frame.get("isTerminal") == Some(&Value::Bool(false)) || awaiting;
        // The lead's first background result can still answer the request. A work
        // session posts background results in its own thread.
        self.note_turn_end(
            frame,
            will_continue && (!awaiting || self.role == Role::Lead),
        );
        let mut st = self.lock();
        st.fresh = false;
        st.pending_wake = None;
        st.turn.awaiting = awaiting;
        st.turn_done = (!will_continue).then(|| Self::terminal_requires_file(frame));
        if !will_continue
            && let Some((message, inputs, filtered)) = run_failure(frame)
            && st.failure_told.as_ref().is_none_or(|(count, last)| {
                *count != st.inputs || (!inputs.is_empty() && inputs.last() != last.as_ref())
            })
        {
            st.failure_told = Some((st.inputs, inputs.last().cloned()));
            self.emit(
                &mut st,
                SessionEvent::TurnFailed {
                    message,
                    inputs,
                    filtered,
                },
            );
        }
        self.emit(
            &mut st,
            SessionEvent::TurnEnded {
                will_continue,
                awaiting,
                at_ms: now_ms(),
            },
        );
        if !st.settled() {
            self.watch_settle(&mut st.turn);
        }
        self.publish_and_read_back(st);
    }

    pub(super) async fn on_frame(self: &Arc<Self>, frame: Value) {
        // Decode only the events we subscribe to, with their generated OMP payloads.
        // Preserve journal roles, exact timestamps and unknown dialogs on older servers.
        match frame_type(&frame) {
            "agent_end" => self.on_agent_end(&frame),
            "message_end" => self.on_message(&frame),
            "extension_ui_request" => self.on_ui(&frame).await,
            "rpc_frame_error" => {
                self.fault("OMP lost a frame (rpc_frame_error); trust in the stream ended");
            }
            "agent_start" => {
                let mut st = self.lock();
                st.fresh = false;
                // Only a retry keeps its interrupt token. After a yield the next run
                // can start without an intervening settled readback.
                let continuing = st.turn_done.is_none() && !st.turn.awaiting;
                st.pending_wake = None;
                st.wake_refusal = None;
                st.turn.start(continuing, &self.settings.agent_start);
                self.emit(&mut st, SessionEvent::TurnStarted);
                self.publish_and_read_back(st);
            }
            "available_commands_update" if self.settings.workflow_store.is_some() => {
                if let Ok(update) = AvailableCommandsUpdateEvent::deserialize(frame) {
                    self.lock().workflows =
                        advertised_workflows(&update.commands, &self.settings.workflow_flags);
                }
            }
            "command_output" => {
                if let Ok(output) = CommandOutputEvent::deserialize(frame)
                    && let Some(entry) = dialogs::ring_entry(EntryKind::Output, &output.text)
                {
                    let mut st = self.lock();
                    st.ring.push(entry);
                    self.publish(&mut st);
                }
            }
            "prompt_result" => self.on_prompt_result(&frame),
            "session_settled" => {
                let mut st = self.lock();
                st.fresh = false;
                self.emit(&mut st, SessionEvent::Quiet);
                self.publish_and_read_back(st);
            }
            "retry_fallback_applied" => {
                if let Ok(report) = RetryFallbackAppliedEvent::deserialize(frame) {
                    let mut st = self.lock();
                    st.fallback_report = Some(report);
                    st.fresh = false;
                    self.settle_fallback(&mut st);
                    self.publish_and_read_back(st);
                }
            }
            "model_changed" => {
                // OMP 19.1.1 sends this frame without the model; the readback names it.
                let mut st = self.lock();
                st.fresh = false;
                self.publish_and_read_back(st);
            }
            "notice" => {
                if let Ok(notice) = NoticeEvent::deserialize(frame) {
                    self.on_notice(&notice);
                }
            }
            _ => {}
        }
        if self.rpc.dropped_events() > 0 {
            self.fault("session events were dropped; trust in the stream ended");
        }
    }

    fn publish_and_read_back(self: &Arc<Self>, mut st: MutexGuard<'_, State>) {
        self.publish(&mut st);
        drop(st);
        self.queue_readback();
    }

    pub(super) fn on_message(&self, frame: &Value) {
        let Some(message) = frame.get("message") else {
            return;
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if role != "assistant" && role != "user" {
            return;
        }
        // A model answer proves requests go out again: the cost cap, if any, was raised.
        let answered = role == "assistant"
            && matches!(
                stop_reason(message),
                Some(StopReason::Stop | StopReason::ToolUse | StopReason::Length)
            );
        {
            let mut st = self.lock();
            // Even a user message with no displayable text contradicts non-invocation.
            st.pending_wake = None;
            if answered {
                st.cost_capped = false;
                st.failure_told = None;
            }
        }
        let final_text = if role == "assistant" {
            transcript::final_text(message)
        } else {
            None
        };
        let final_answer = final_text.is_some();
        let Some(visible) = dialogs::message_text(message).filter(|t| !t.trim().is_empty()) else {
            return;
        };
        let (text, truncated) = cut_message(final_text.as_deref().unwrap_or(&visible));
        let entry = if role == "assistant" && message["content"].is_array() {
            dialogs::ring_entry(EntryKind::Assistant, &visible)
        } else {
            None
        };
        let mut st = self.lock();
        if let Some(entry) = entry {
            st.ring.push(entry);
        }
        self.emit(
            &mut st,
            SessionEvent::Message {
                role: role.to_string(),
                text,
                truncated,
                final_answer,
                assistant: AssistantMessage::of(message),
            },
        );
        self.publish(&mut st);
    }

    async fn on_ui(&self, frame: &Value) {
        match dialogs::ui_frame(frame) {
            UiFrame::Open(dialog) if dialog.matches_owner_phrase(&self.settings.spend_phrases) => {
                self.cancel_offer(dialog).await;
            }
            UiFrame::Open(dialog) => {
                let mut st = self.lock();
                let index = self
                    .remove_dialog(&mut st, &dialog.id)
                    .unwrap_or(st.dialogs.len());
                let pending = PendingDialog::new(dialog, self.view, st.log.last() + 1);
                let dialog = pending.public.clone();
                st.dialogs.insert(index, pending);
                self.emit(&mut st, SessionEvent::DialogOpened { dialog });
                self.publish(&mut st);
            }
            UiFrame::Cancel(id) => self.close_dialog(&id),
            UiFrame::Notice(entry) => {
                let mut st = self.lock();
                st.ring.push(entry);
                self.publish(&mut st);
            }
            UiFrame::Ignore => {}
        }
    }

    /// A replacement takes the old slot, with only the final snapshot published.
    fn remove_dialog(&self, st: &mut State, wire_id: &str) -> Option<usize> {
        let index = st.dialogs.iter().position(|d| d.wire_id() == wire_id)?;
        let id = st.dialogs.remove(index).public.id;
        self.emit(st, SessionEvent::DialogClosed { id });
        Some(index)
    }

    fn close_dialog(&self, wire_id: &str) {
        let mut st = self.lock();
        if self.remove_dialog(&mut st, wire_id).is_some() {
            self.publish(&mut st);
        }
    }

    /// An owner-configured match requests cancellation, never a remembered choice.
    async fn cancel_offer(&self, dialog: Dialog) {
        // A replacement invalidates the previous opening before any answer can race the cancel.
        self.close_dialog(&dialog.id);
        if let Err(e) = self.rpc.send(&dialogs::cancel(&dialog.id)).await {
            self.fault(&format!("a dialog could not be cancelled: {e}"));
            return;
        }
        let mut st = self.lock();
        self.emit(&mut st, SessionEvent::SpendOffer);
        self.publish(&mut st);
    }

    /// OMP's cost gate warns separately from a refusal, including in a goal's own turn.
    fn on_notice(&self, notice: &NoticeEvent) {
        if notice.source.as_deref() != Some(COST_GATE) {
            return;
        }
        match notice.level {
            NotifyType::Error => self.cost_capped(&mut self.lock(), Some(&notice.message)),
            NotifyType::Warning if self.role == Role::Lane => {
                let message = crate::jobs::event::one_line(
                    &crate::sys::secrets::mask(&notice.message),
                    crate::jobs::event::TEXT_MAX,
                );
                self.emit(&mut self.lock(), SessionEvent::CostWarning { message });
            }
            _ => {}
        }
    }

    /// OMP refused a request at the cost cap. Every later one is refused too until the cap is
    /// raised, so it is told once, until a model answer after it shows requests going out again
    /// or the session restarts.
    fn cost_capped(&self, st: &mut State, message: Option<&str>) {
        if !st.cost_capped {
            st.cost_capped = true;
            let message = message.unwrap_or("cost cap reached").to_string();
            self.emit(st, SessionEvent::CostCapped { message });
        }
    }

    /// Consume the first matching terminal, even if malformed. Only the SDK's full outcome
    /// can prove non-invocation; neither a local acknowledgement nor settlement does.
    fn finish_wake(
        &self,
        st: &mut State,
        frame: &Value,
        result: Option<&PromptResultEvent>,
    ) -> Option<String> {
        let id = match result {
            Some(result) => result.id.as_deref(),
            None => frame.get("id").and_then(Value::as_str),
        }?;
        let wake = st.pending_wake.take_if(|wake| wake.request == id)?;
        let result = result?;
        if result.status != PromptStatus::Error
            || result.agent_invoked
            || st.fault.is_some()
            || self.rpc.dropped_events() != 0
        {
            return None;
        }
        let masked = crate::sys::secrets::mask_all(&result.error.as_ref()?.message);
        let reason = crate::jobs::event::one_line(
            masked
                .trim()
                .lines()
                .next()
                .unwrap_or("OMP refused the prompt"),
            crate::jobs::event::TEXT_MAX,
        );
        st.turn.wake_written = None;
        st.wake_refusal = Some(Arc::new(WakeRefusal {
            delivery: wake.delivery,
            reason: reason.clone(),
        }));
        Some(reason)
    }

    fn on_prompt_result(self: &Arc<Self>, frame: &Value) {
        let result = PromptResultEvent::deserialize(frame).ok();
        let mut st = self.lock();
        let refusal = self.finish_wake(&mut st, frame, result.as_ref());
        // The SDK knows the cost cap, but provider-specific codes can also be on the wire.
        let code = frame.pointer("/error/code").and_then(Value::as_str);
        let (status, message) = if let Some(result) = result {
            (result.status, result.error.map(|e| e.message))
        } else {
            // Pre-v2 responses can omit settlement flags and carry provider quota codes.
            let Some(status) = frame
                .get("status")
                .and_then(|s| PromptStatus::deserialize(s).ok())
            else {
                return;
            };
            (
                status,
                frame
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        };
        st.fresh = false;
        // Classify the original error, but publish only the short reason for a refused wake.
        let capped = status == PromptStatus::Error && code == Some("cost_cap");
        let quota = status == PromptStatus::Error
            && !capped
            && st.quota_blocked.is_none()
            && is_usage_limit(code, message.as_deref());
        let message = refusal.or(message);
        if capped {
            self.cost_capped(&mut st, message.as_deref());
        } else if quota {
            let text = message
                .clone()
                .unwrap_or_else(|| "usage limit reached".into());
            st.quota_blocked = Some(text.clone());
            self.emit(&mut st, SessionEvent::QuotaBlocked { message: text });
        } else if status == PromptStatus::Completed {
            // Not the cost cap's end: a prompt answered locally (a slash command) or a late result
            // of a turn answered before the cap completes too. Only a model answer re-arms it.
            st.quota_blocked = None;
        }
        self.emit(
            &mut st,
            SessionEvent::Settled {
                status: status.as_str().into(),
                error: message,
            },
        );
        self.publish_and_read_back(st);
    }
}
