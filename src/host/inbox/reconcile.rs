//! Reconcile written batches against their original transcripts, before sending more input.

use std::collections::HashSet;

use super::{
    CONFIRM_WITHIN_MS, Continuations, LEAD, Limits, Mailbox, Note, WATCH_SENDER, automatic_only,
    batch_workflow, delivery_id, dispatch, is_notice, marker, same_session,
};
use crate::host::{Activity, Control, DeliverOutcome, Delivery, Snapshot, Status, Timing};
use crate::omp::transcript::{self, Found};
use crate::store::host::{DeliveryRow, HostWrite};
use crate::store::{Reads, StoreError};
use crate::sys::now_ms;

/// A record whose session the user left waits this long for it to be current again (PATCH-01 rule 13).
const LEFT_KEEP_MS: i64 = 24 * 60 * 60 * 1000;

/// What a check of a written batch found.
pub(super) enum Check {
    Delivered(i64),
    /// Still watching for this entry. Other entries can be confirmed independently.
    Wait,
    Parked,
    Resend,
    InDoubt(String),
    Failed(String),
    /// Found in the file of this other session.
    Misdelivered(String),
}

/// A written batch with no entry in the file of the same process (PATCH-01 rules 4 and 10). While
/// OMP's input queue holds it or the session is busy ([`Snapshot::in_turn`]) it waits, however
/// long: OMP writes a steer's or a follow-up's entry only when it takes the message in (at a tool
/// boundary, or once the turn would end), and a dialog holds both. Once the session is idle and OMP
/// holds it no more it has [`CONFIRM_WITHIN_MS`]: a steer or follow-up from the end of the turn it
/// went into (`turn_ended_ms`), a wake from its write.
pub(super) fn unconfirmed(
    sent_ms: i64,
    queued: bool,
    now: i64,
    busy: bool,
    turn_ended_ms: Option<i64>,
) -> Check {
    if busy {
        return Check::Wait;
    }
    let since = match turn_ended_ms {
        Some(ended) if queued => ended.max(sent_ms),
        _ => sent_ms,
    };
    if now - since < CONFIRM_WITHIN_MS {
        Check::Wait
    } else {
        Check::InDoubt(
            "its session went idle and no entry carrying it reached the session file within 30 s"
                .into(),
        )
    }
}

impl Mailbox {
    /// Check each original transcript once at recovery. Unlike a sent batch,
    /// a batch already in doubt can only be confirmed, never replayed.
    pub(crate) async fn recover_doubted(&self) {
        self.confirm_doubted(self.late_receipts().await).await;
    }

    /// Collect positive evidence without writing so a watcher can recheck its
    /// binding under the lane turn after transcript I/O.
    pub(crate) async fn late_receipts(&self) -> Vec<String> {
        let files = match self.read_target(Reads::doubted_deliveries).await {
            Ok(files) => files,
            Err(error) => {
                crate::log::warn("uncertain deliveries not read", &[("error", &error)]);
                return Vec::new();
            }
        };
        let mut receipts = Vec::new();
        for (file, ids) in files {
            let markers = ids.into_iter().map(|id| marker(&id)).collect();
            let Ok(found) = transcript::late_receipts(file.into(), markers).await else {
                continue;
            };
            let proven = found.iter().filter_map(|m| delivery_id(m));
            receipts.extend(proven.map(str::to_owned));
        }
        receipts
    }

    /// Record only the proven batches still in doubt in this mailbox.
    pub(crate) async fn confirm_doubted(&self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let write = HostWrite::ConfirmDoubted {
            target: self.target.clone(),
            ids,
        };
        if let Err(error) = self.store.host(write).await {
            crate::log::warn("late receipts not recorded", &[("error", &error)]);
        }
    }

    /// Confirm transcript evidence for a tool called by this conversation before
    /// the regular inbox recheck. Never send pending work during authorization.
    pub(crate) async fn confirm_received(&self, current: &Snapshot) -> Result<(), StoreError> {
        let sent = self.read_target(Reads::sent_deliveries).await?;
        let live = live_receipts(&sent, Some(current)).await;
        for delivery in sent {
            if delivery.handle == current.handle
                && current.session_id.as_ref() == Some(&delivery.session_id)
                && matches!(
                    self.check(&delivery, Some(current), live.as_ref()).await,
                    Check::Delivered(_)
                )
            {
                self.resolve(&delivery.id, "delivered", None).await?;
            }
        }
        Ok(())
    }

    /// Resolves written batches, then sends what may go now (PATCH-01 rules 4, 8-11, 16).
    pub(crate) async fn flush<S: Control>(
        &self,
        session: Option<&S>,
    ) -> Result<Vec<Note>, StoreError> {
        self.flush_with(session, Limits::default()).await
    }

    pub(in crate::host) async fn flush_with<S: Control>(
        &self,
        session: Option<&S>,
        limits: Limits,
    ) -> Result<Vec<Note>, StoreError> {
        let mut notes = Vec::new();
        let sent = self.read_target(Reads::sent_deliveries).await?;
        // The check and the next batch must refer to one view, even across transcript I/O.
        let current = session.map(Control::snapshot);
        let working = current.as_deref().filter(|s| s.status == Status::Working);
        let live = live_receipts(&sent, current.as_deref()).await;
        let mut blocked = false;
        for delivery in sent {
            let mut check = self
                .check(&delivery, current.as_deref(), live.as_ref())
                .await;
            // A transcript entry (even in another session) always beats a prompt result.
            if matches!(check, Check::Wait | Check::InDoubt(_))
                && let Some(reason) = current.as_deref().and_then(|s| refused_wake(&delivery, s))
                && session.is_some_and(Control::alive)
            {
                let rows = self.batch_rows(&delivery.id).await?;
                if automatic_only(&rows) {
                    if rows.iter().any(|row| row.urgent) {
                        self.store
                            .host(HostWrite::DeferWake {
                                id: delivery.id,
                                reason: reason.to_owned(),
                            })
                            .await?;
                        blocked = true;
                        continue;
                    }
                    // A size-limited prefix can be all quiet. Putting it back would have the
                    // wake behind it send the same refused prefix over and over.
                    check = Check::Failed(reason.to_owned());
                }
            }
            match check {
                Check::Delivered(after_ms) => {
                    self.resolve(&delivery.id, "delivered", None).await?;
                    notes.push(Note::Confirmed { after_ms });
                }
                Check::Wait => {
                    // Serialize prompts, not confirmation: a later marker may appear first.
                    blocked |= working.is_none_or(|s| !same_session(&delivery, s));
                }
                Check::Parked => {}
                Check::Resend => {
                    let (Some(session), Some(view)) = (session, current.as_deref()) else {
                        return Ok(notes);
                    };
                    let Some(idle) = self.replay_timing(&delivery, view).await? else {
                        continue;
                    };
                    if !blocked
                        && let Some(note) =
                            self.resend(&delivery, session, view, limits, idle).await?
                    {
                        notes.push(note);
                    }
                    return Ok(notes);
                }
                Check::InDoubt(reason) => {
                    notes.push(self.in_doubt(&delivery.id, reason).await?);
                }
                Check::Failed(reason) => notes.push(self.failed(delivery, reason).await?),
                Check::Misdelivered(found_session) => {
                    let detail = format!(
                        "misdelivered: meant for session {}, found in session {found_session}",
                        delivery.session_id
                    );
                    self.resolve(&delivery.id, "misdelivered", Some(detail))
                        .await?;
                    crate::log::warn(
                        "delivery misdelivered",
                        &[
                            ("target_session", &delivery.session_id),
                            ("found_session", &found_session),
                        ],
                    );
                    notes.push(Note::Misdelivered {
                        delivery: delivery.id.clone(),
                        target_session: delivery.session_id.clone(),
                        found_session,
                    });
                }
            }
        }
        if !blocked
            && let (Some(session), Some(view)) = (session, current)
            && session.alive()
            && let Some(note) = self.send(session, &view, limits).await?
        {
            notes.push(note);
        }
        Ok(notes)
    }

    async fn failed(&self, delivery: DeliveryRow, reason: String) -> Result<Note, StoreError> {
        self.resolve(&delivery.id, "failed", Some(reason.clone()))
            .await?;
        let rows = self.batch_len(&delivery.id).await?;
        Ok(Note::Failed {
            delivery: delivery.id,
            rows,
            workflow: batch_workflow(&delivery.text),
            reason,
        })
    }

    async fn in_doubt(&self, id: &str, reason: String) -> Result<Note, StoreError> {
        self.resolve(id, "in_doubt", Some(reason.clone())).await?;
        let rows = self.batch_rows(id).await?;
        let notify =
            !(rows.iter().all(is_notice) || (self.target == LEAD && automatic_only(&rows)));
        Ok(Note::InDoubt {
            delivery: id.to_string(),
            rows,
            reason,
            notify,
        })
    }

    /// What became of a written batch. A resend needs proof: the whole session file read with no
    /// entry carrying the batch, the process that took it gone, and the same session (ID and file)
    /// bound again in a new process, which a resume admits only after the old one let go of it.
    /// Anything less (a partial, unreadable or unsearched file) keeps the batch in doubt.
    async fn check(
        &self,
        d: &DeliveryRow,
        snapshot: Option<&Snapshot>,
        live: Option<&HashSet<String>>,
    ) -> Check {
        let now = now_ms();
        let age = now - d.sent_ms;
        // While the process that took the batch runs, absence proves nothing: skip the full
        // search until that process is gone.
        let holds = |s: &Snapshot| s.handle == d.handle && s.stop.is_none();
        let mut found = None;
        if let Some(s) = snapshot.filter(|s| holds(s)) {
            let present = match live {
                Some(found) if s.session_file.as_ref() == Some(&d.session_file) => {
                    !found.is_empty() && found.contains(&marker(&d.id))
                }
                _ => {
                    transcript::present(d.session_file.clone().into(), marker(&d.id)).await
                        == Ok(true)
                }
            };
            if present {
                return Check::Delivered(age);
            }
        } else {
            let full = transcript::search(d.session_file.clone().into(), marker(&d.id)).await;
            if full == Ok(Found::Yes) {
                return Check::Delivered(age);
            }
            found = Some(full);
        }
        // PATCH-01 rule 9: the ID in the file of the session now current, which is another one.
        if let Some(s) = snapshot
            && let (Some(id), Some(file)) = (&s.session_id, &s.session_file)
            && *file != d.session_file
            && transcript::present(file.clone().into(), marker(&d.id)).await == Ok(true)
        {
            return Check::Misdelivered(id.clone());
        }
        if let Some(s) = snapshot.filter(|s| holds(s)) {
            // PATCH-01 rule 13: the user left the target session; the record waits for it.
            let left = s.session_id.as_ref().is_some_and(|id| *id != d.session_id);
            return if left && age < LEFT_KEEP_MS {
                Check::Parked
            } else if left {
                Check::Failed("its session was not current again within 24 h".into())
            } else {
                // OMP's queue holding it keeps the session busy: its readback counts the queue.
                match unconfirmed(
                    d.sent_ms,
                    d.kind != "wake",
                    now,
                    s.in_turn(),
                    s.turn_ended_ms,
                ) {
                    Check::InDoubt(why) if d.resent => {
                        Check::InDoubt(format!("{why}, after its one resend; not resent again"))
                    }
                    other => other,
                }
            };
        }
        // The process that held the batch is gone, so its file is final. On a worker it ended with
        // the connection, where the hub cannot see whether it took the batch: its file proves nothing.
        let found = match found {
            Some(found) => found,
            None => transcript::search(d.session_file.clone().into(), marker(&d.id)).await,
        };
        let absent = match found {
            Ok(Found::Absent) => Ok(()),
            Ok(Found::Yes) => return Check::Delivered(age),
            Ok(Found::Missing) => Err("its session file is missing".to_string()),
            Ok(Found::Unknown(why)) => Err(why),
            Err(e) => Err(format!("its session file could not be read: {e}")),
        };
        if d.resent {
            return match absent {
                Ok(()) => Check::Failed("resent once and still not in the session file".into()),
                Err(why) => Check::InDoubt(format!(
                    "resent once, and the session file does not prove it absent ({why}); not resent again"
                )),
            };
        }
        let Some(s) = snapshot.filter(|s| s.stop.is_none()) else {
            return Check::Wait;
        };
        let same = same_session(d, s);
        let remote = crate::worker::split_remote(std::path::Path::new(&d.session_file)).is_some();
        let dropped = "its worker connection dropped before the session file showed it; not resent";
        match (remote, same, absent) {
            (true, _, _) => Check::InDoubt(dropped.into()),
            // A resent batch returned above, so this is its first and only resend.
            (false, true, Ok(())) => Check::Resend,
            (false, true, Err(why)) => {
                let why = format!("the session file does not prove it absent ({why}); not resent");
                Check::InDoubt(why)
            }
            (false, false, _) => Check::InDoubt(
                "its session is gone and the new one is another session; not resent there".into(),
            ),
        }
    }

    /// A proven-absent batch keeps its original destination and timing. A
    /// deferred watch must not get in the way of later owner input.
    async fn replay_timing(
        &self,
        delivery: &DeliveryRow,
        view: &Snapshot,
    ) -> Result<Option<Timing>, StoreError> {
        let rows = self.batch_rows(&delivery.id).await?;
        if self.target != LEAD {
            // A parked lane can reopen the same transcript under a new run.
            if let Continuations::Stale(_) = self.continuations(&rows, view).await? {
                self.resolve(&delivery.id, "superseded", None).await?;
                return Ok(None);
            }
        } else if rows.iter().any(|r| r.sender == WATCH_SENDER) && !rows.iter().any(|r| r.owner) {
            // A quiet watch can ride with owner input. Replay that original
            // envelope as owner input, not as an independent monitor wake.
            if view.status != Status::Idle
                || view.quota_blocked.is_some()
                || (rows.iter().any(|r| r.urgent && r.sender == WATCH_SENDER)
                    && self.waking_for(Status::Working).await?)
            {
                return Ok(None);
            }
            return Ok(Some(Timing::Idle));
        }
        Ok(Some(Timing::Any))
    }

    /// Resends a batch once with the same ID into the same session (DISC-IN req. 50, DESIGN 9.3).
    /// The resend is recorded first, alongside the readback the write needs, so a stop after the
    /// write can never make it look unsent; when nothing was written the record is put back, and the
    /// next flush tries again.
    async fn resend<S: Control>(
        &self,
        d: &DeliveryRow,
        session: &S,
        snapshot: &Snapshot,
        limits: Limits,
        idle: Timing,
    ) -> Result<Option<Note>, StoreError> {
        let workflow = batch_workflow(&d.text);
        let normal = match (snapshot.status, workflow) {
            (Status::Idle, Some(_)) => Timing::Idle,
            (Status::Idle, None) => idle,
            // The previous batch may still be awaiting its marker. Don't race it with a wake.
            (Status::Working, None) => Timing::Working,
            _ => return Ok(None),
        };
        let Some(timing) = limits.timing(snapshot, normal) else {
            return Ok(None);
        };
        let record = |handle: String, sent_ms: i64, resent: bool| HostWrite::Resend {
            id: d.id.clone(),
            handle,
            sent_ms,
            resent,
        };
        let into = snapshot.handle.clone();
        let (done, refreshed) = tokio::join!(
            self.store.host(record(into, now_ms(), true)),
            session.refresh()
        );
        done?;
        let delivery = Delivery {
            expected_session: d.session_id.clone(),
            text: d.text.clone(),
            timing,
            // A streaming turn takes an ordinary message at its next tool boundary.
            steer: workflow.is_none() && session.snapshot().activity == Activity::Streaming,
            fresh: refreshed.is_ok(),
        };
        match dispatch(session, delivery, workflow).await {
            DeliverOutcome::Delivered {
                written,
                turn_started,
            } => Ok(Some(Note::Sent {
                written,
                turn_started,
                inbox: Vec::new(),
            })),
            refused @ (DeliverOutcome::Refused(_) | DeliverOutcome::TooLarge(_))
                if workflow.is_some() =>
            {
                self.conclude(&d.id, refused, workflow, Vec::new()).await
            }
            DeliverOutcome::NotReady(..)
            | DeliverOutcome::Refused(_)
            | DeliverOutcome::TooLarge(_) => {
                self.store
                    .host(record(d.handle.clone(), d.sent_ms, false))
                    .await?;
                Ok(None)
            }
            DeliverOutcome::InDoubt(reason) => self.in_doubt(&d.id, reason).await.map(Some),
        }
    }
}

/// One positive-only search for the live transcript. An unavailable search proves nothing:
/// keep waiting under the same rules as a missing marker, never retry each ID separately.
/// Other files and ended processes still need their own delivery or recovery evidence.
async fn live_receipts(
    sent: &[DeliveryRow],
    current: Option<&Snapshot>,
) -> Option<HashSet<String>> {
    let current = current.filter(|s| sent.len() > 1 && s.stop.is_none())?;
    let file = current.session_file.as_ref()?;
    let pending = sent
        .iter()
        .filter(|d| d.handle == current.handle && d.session_file == *file);
    pending.clone().nth(1)?;
    let markers = pending.map(|d| marker(&d.id)).collect();
    Some(
        transcript::present_many(file.into(), markers)
            .await
            .unwrap_or_default(),
    )
}

/// A negative result speaks only for the original wake on this live lead binding.
fn refused_wake<'a>(d: &DeliveryRow, s: &'a Snapshot) -> Option<&'a str> {
    let refusal = s.wake_refusal.as_ref()?;
    (refusal.delivery == d.id
        && d.target == LEAD
        && d.kind == "wake"
        && !d.resent
        && s.handle == d.handle
        && s.stop.is_none()
        && same_session(d, s))
    .then_some(refusal.reason.as_str())
}
