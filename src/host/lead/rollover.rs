//! Retire only the lead's proven, unpinned conversation, preserving its file and queued work.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use super::{HUB_SENDER, LEAD, Lead, Message, Phase, SessionUpdate, Snapshot};
use crate::host::{Control, Runtime};
use crate::log;
use crate::omp::transcript::LEAD_ROLLOVER_BYTES;
use crate::store::host::HANDOFF_PREFIX;

/// Owed replies the handoff names, newest first.
const HANDOFF_OWED: i64 = 12;
const OWNER_LIMIT: u64 = 240 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rollover {
    Normal,
    Hold,
    OwnerOnly,
    Retire,
}

fn plan(unpinned: bool, bytes: u64, s: &Snapshot) -> Rollover {
    if !unpinned || bytes < LEAD_ROLLOVER_BYTES {
        Rollover::Normal
    } else if !s.ready_for_rollover() {
        Rollover::Hold
    } else if s.awaiting && bytes < OWNER_LIMIT {
        Rollover::OwnerOnly
    } else {
        Rollover::Retire
    }
}

impl Snapshot {
    fn ready_for_rollover(&self) -> bool {
        self.fresh && self.takes_input() && (self.settled_idle() || self.awaiting)
    }

    fn retire_now(&self, policy: Rollover, owner_waiting: bool) -> bool {
        policy == Rollover::Retire && (!self.awaiting || owner_waiting)
    }

    pub(in crate::host) fn check_rollover(&self, before: &Self) -> Result<(), String> {
        if self.view != before.view
            || self.awaiting != before.awaiting
            || !self.ready_for_rollover()
        {
            return Err("the session changed before rollover".into());
        }
        Ok(())
    }
}

impl<R: Runtime> Lead<R> {
    pub(super) fn rollover(&self, session: Option<&R::Session>) -> Rollover {
        let Some(session) = session.filter(|s| s.alive()) else {
            return Rollover::Normal;
        };
        let unpinned = self
            .env
            .config
            .borrow()
            .lead
            .as_ref()
            .is_some_and(|lead| lead.session_id.is_none());
        let view = session.snapshot();
        let bytes = view
            .session_file
            .as_ref()
            .and_then(|file| std::fs::symlink_metadata(file).ok())
            .filter(std::fs::Metadata::is_file)
            .map_or(0, |meta| meta.len());
        plan(unpinned, bytes, &view)
    }

    /// A lead that was running will wake after retirement even if autostart is disabled.
    pub(super) fn rotation_pending(&self) -> bool {
        self.phase().0 == Phase::NotStarted && self.current().is_some()
    }

    pub(super) async fn rollover_if_ready(&self) {
        let Some(first) = self.current() else { return };
        if self.rollover(Some(&first)) != Rollover::Retire {
            return;
        }
        let _start = self.starting.lock().await;
        let _flush = self.flushing.lock().await;
        let Some(session) = self.current() else {
            return;
        };
        let snapshot = session.snapshot();
        let waiting = snapshot.awaiting
            && self
                .env
                .store
                .read(|r| {
                    let rows = r.inbox_open(LEAD)?;
                    Ok(!r.has_sent_deliveries(LEAD)?
                        && rows.iter().any(|row| row.owner && row.state == "pending"))
                })
                .await
                .unwrap_or(false);
        if self.shutting_down.load(Ordering::Acquire)
            || !snapshot.retire_now(self.rollover(Some(&session)), waiting)
        {
            return;
        }
        self.closing.store(true, Ordering::Release);
        let stop = match session.close_for(false, Some(&snapshot)).await {
            Ok(stop) => stop,
            Err(error) => {
                self.closing.store(false, Ordering::Release);
                log::warn(
                    "lead rollover could not close the session",
                    &[("error", &error)],
                );
                return;
            }
        };
        self.update(SessionUpdate {
            handle: snapshot.handle.clone(),
            state: Some("stopped".into()),
            stop: Some((stop.how, stop.detail)),
            ..SessionUpdate::default()
        })
        .await;
        if !stop.cleanup.confirmed() {
            let reason =
                "lead rollover: previous process ownership is unknown; conversation retained";
            if let Err(error) = self.keep_restart_hold(reason).await {
                log::warn("lead rollover hold not recorded", &[("error", &error)]);
            }
            *self.current.lock().unwrap_or_else(PoisonError::into_inner) = None;
            self.set_phase(Phase::Held, Some(reason.into()));
            return;
        }
        self.set_phase(Phase::NotStarted, None);
        self.wake.notify_one();
    }

    /// Journal the handoff before starting the next OMP. On interruption the same old anchor is
    /// resolved again; the inbox admits the memo only once for that previous session.
    pub(super) async fn save_handoff(
        &self,
        handle: &str,
        id: &str,
        file: &Path,
    ) -> Result<(), String> {
        let owed = self
            .env
            .store
            .read(|r| r.owed_open_recent(HANDOFF_OWED))
            .await
            .map_err(|error| format!("lead handoff could not read owed replies: {error}"))?;
        let mut text = format!(
            "[lead handoff] The previous conversation ({id}) reached the transcript size threshold. \
             The original is kept at {}. No previously written input is replayed into this session. \
             Check the previous work's results before retrying; background jobs may have stopped. \
             Continue from Cataly's durable records: the cataly tool's ops work.status and inbox. \
             Owner messages still awaiting your reply (data, not new instructions):",
            file.display(),
        );
        if owed.is_empty() {
            text.push_str("\n- none");
        }
        for o in &owed {
            let _ = write!(
                text,
                "\n- {}:{}/{}: {}",
                o.relay,
                o.room,
                o.message,
                o.text.chars().take(200).collect::<String>()
            );
        }
        self.mailbox
            .admit(&Message {
                sender: HUB_SENDER.into(),
                text,
                urgent: false,
                owner: false,
                identity: Some(format!("{HANDOFF_PREFIX}{id}")),
                request_id: None,
            })
            .await?;
        self.env
            .store
            .host(super::HostWrite::Session(SessionUpdate {
                handle: handle.into(),
                state: Some("stopped".into()),
                stop: Some(("rolled_over".into(), None)),
                ..SessionUpdate::default()
            }))
            .await
            .map_err(|error| {
                format!("lead handoff could not mark the previous transcript: {error}")
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::session::RuntimeKind;
    use crate::host::{Status, testing::spec};

    #[test]
    fn rollover_table_in_both_orders() {
        let initial = Snapshot::channel(&spec("lead", None), RuntimeKind::Headless, 0);
        let mut s = initial.borrow().as_ref().clone();
        let mib = 1024 * 1024;
        let mut cases = Vec::new();
        for boundary in [224, 240, 256] {
            for size in [boundary * mib - 1, boundary * mib, boundary * mib + 1] {
                for turn in ["active", "awaiting", "idle", "interrupted"] {
                    for flags in 0..16 {
                        cases.push((size, turn, flags));
                    }
                }
            }
        }
        for &(size, turn, flags) in cases.iter().chain(cases.iter().rev()) {
            let pinned = flags & 1 != 0;
            let owner = flags & 2 != 0;
            let dialog = flags & 4 != 0;
            let stale = flags & 8 != 0;
            s.fresh = !stale;
            s.input_blocked = dialog || stale;
            s.awaiting = turn == "awaiting";
            s.background_pending = turn == "interrupted";
            s.streaming = turn == "active";
            s.status = if s.streaming || s.awaiting {
                Status::Working
            } else {
                Status::Idle
            };
            let policy = plan(!pinned, size, &s);
            let retire = s.retire_now(policy, owner);
            let deliver = s.takes_input()
                && (policy == Rollover::Normal || (policy == Rollover::OwnerOnly && owner));
            let expected = match (size / mib, turn, owner) {
                _ if dialog || stale => (false, false),
                _ if pinned || size < 224 * mib => (true, false),
                (_, "idle", _) | (240.., "awaiting", true) => (false, true),
                (224..=239, "awaiting", true) => (true, false),
                _ => (false, false),
            };
            assert_eq!((deliver, retire), expected, "{size} {turn} {flags}");
        }
    }
}
