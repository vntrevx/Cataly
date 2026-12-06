//! The tool calls a session's bridge forwarded in this hub run (EXT req. 18), by tool call ID:
//! running ones and the answers of finished ones. A call ID seen again gets the first call's
//! answer and runs nothing twice, and Cataly can read the answer of a call its bridge stopped
//! waiting for (`call.result`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::watch;

use crate::sys::now_ms;

/// Calls kept per hub: beyond this many, the oldest finished one goes first.
const KEPT: usize = 256;

/// Whose call it is. A lookup sees only the calls of its own side: Cataly's calls, or one work
/// session connection's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    Lead,
    Lane(String),
}

/// A finished call's answer, as the bridge was or would have been given it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Answer {
    pub(crate) text: String,
    pub(crate) error: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Running,
    Done(Answer),
    /// The call's task ended without an answer (it panicked or the hub stopped under it).
    Lost,
}

/// Where one call stands, as [`Seen::wait`] read it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Done(Answer),
    Running,
    Lost,
}

struct Call {
    caller: Caller,
    id: String,
    op: String,
    started_ms: i64,
    state: watch::Sender<State>,
}

/// The registry; cheap to share.
#[derive(Clone, Default)]
pub(crate) struct Calls {
    inner: Arc<Mutex<VecDeque<Call>>>,
}

/// A call seen before: what it is and how to wait for its answer.
pub(crate) struct Seen {
    pub(crate) op: String,
    pub(crate) started_ms: i64,
    state: watch::Receiver<State>,
}

impl Seen {
    /// The call's outcome, waiting while it runs: at most `limit`, or until it ends without one.
    pub(crate) async fn wait(mut self, limit: Option<Duration>) -> Outcome {
        let ended = self.state.wait_for(|s| *s != State::Running);
        let state = match limit {
            Some(limit) => match tokio::time::timeout(limit, ended).await {
                Ok(read) => read.map(|s| s.clone()),
                Err(_) => return Outcome::Running,
            },
            None => ended.await.map(|s| s.clone()),
        };
        match state {
            Ok(State::Done(answer)) => Outcome::Done(answer),
            Ok(State::Running) => Outcome::Running,
            Ok(State::Lost) | Err(_) => Outcome::Lost,
        }
    }
}

/// The running call this hub must answer; dropped without [`Running::finish`] it is lost.
pub(crate) struct Running {
    calls: Calls,
    caller: Caller,
    id: String,
    done: bool,
}

impl Running {
    pub(crate) fn finish(mut self, answer: Answer) {
        self.calls.set(&self.caller, &self.id, State::Done(answer));
        self.done = true;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.done {
            self.calls.set(&self.caller, &self.id, State::Lost);
        }
    }
}

/// What [`Calls::begin`] found.
pub(crate) enum Begun {
    /// A new call: run it, then finish it.
    New(Running),
    /// The same call ID came before: its answer is that call's.
    Again(Seen),
}

impl Calls {
    fn lock(&self) -> MutexGuard<'_, VecDeque<Call>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a call before it runs, unless `caller` sent the same call ID before.
    pub(crate) fn begin(&self, caller: &Caller, id: &str, op: &str) -> Begun {
        let mut calls = self.lock();
        if let Some(seen) = find(&calls, caller, id) {
            return Begun::Again(seen);
        }
        if calls.len() >= KEPT {
            let oldest = calls
                .iter()
                .position(|c| *c.state.borrow() != State::Running)
                .unwrap_or(0);
            calls.remove(oldest);
        }
        calls.push_back(Call {
            caller: caller.clone(),
            id: id.to_string(),
            op: op.to_string(),
            started_ms: now_ms(),
            state: watch::Sender::new(State::Running),
        });
        Begun::New(Running {
            calls: self.clone(),
            caller: caller.clone(),
            id: id.to_string(),
            done: false,
        })
    }

    /// A call `caller` sent in this hub run, running or finished.
    pub(crate) fn lookup(&self, caller: &Caller, id: &str) -> Option<Seen> {
        find(&self.lock(), caller, id)
    }

    fn set(&self, caller: &Caller, id: &str, state: State) {
        if let Some(call) = self
            .lock()
            .iter()
            .find(|c| c.caller == *caller && c.id == id)
        {
            call.state.send_replace(state);
        }
    }
}

fn find(calls: &VecDeque<Call>, caller: &Caller, id: &str) -> Option<Seen> {
    calls
        .iter()
        .find(|c| c.caller == *caller && c.id == id)
        .map(|c| Seen {
            op: c.op.clone(),
            started_ms: c.started_ms,
            state: c.state.subscribe(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(text: &str, error: bool) -> Answer {
        Answer {
            text: text.into(),
            error,
        }
    }

    #[tokio::test]
    async fn a_call_is_answered_once_and_read_back_by_its_own_side_only() {
        let calls = Calls::default();
        let Begun::New(running) = calls.begin(&Caller::Lead, "c1", "work.open") else {
            panic!("a new call ID runs");
        };
        let Begun::Again(again) = calls.begin(&Caller::Lead, "c1", "work.open") else {
            panic!("the same call ID does not run twice");
        };
        let seen = calls.lookup(&Caller::Lead, "c1").unwrap();
        assert_eq!(seen.op, "work.open");
        assert!(calls.lookup(&Caller::Lane("h".into()), "c1").is_none());
        assert!(calls.lookup(&Caller::Lead, "c2").is_none());
        assert_eq!(
            calls
                .lookup(&Caller::Lead, "c1")
                .unwrap()
                .wait(Some(Duration::from_millis(10)))
                .await,
            Outcome::Running
        );
        let waiting = tokio::spawn(seen.wait(Some(Duration::from_secs(30))));
        running.finish(answer("opened", false));
        assert_eq!(
            waiting.await.unwrap(),
            Outcome::Done(answer("opened", false))
        );
        assert_eq!(
            again.wait(None).await,
            Outcome::Done(answer("opened", false))
        );
        let Begun::New(failing) = calls.begin(&Caller::Lead, "c2", "work.send") else {
            panic!("another call ID runs");
        };
        failing.finish(answer("no such work session", true));
        assert_eq!(
            calls.lookup(&Caller::Lead, "c2").unwrap().wait(None).await,
            Outcome::Done(answer("no such work session", true)),
            "an error is an answer too"
        );
    }

    #[tokio::test]
    async fn a_call_dropped_without_an_answer_is_lost_and_the_oldest_finished_goes_first() {
        let calls = Calls::default();
        let Begun::New(running) = calls.begin(&Caller::Lead, "kept", "work.open") else {
            panic!("new");
        };
        let seen = calls.lookup(&Caller::Lead, "kept").unwrap();
        for n in 0..KEPT {
            let Begun::New(r) = calls.begin(&Caller::Lead, &format!("f{n}"), "digest") else {
                panic!("new");
            };
            r.finish(answer("ok", false));
        }
        assert!(calls.lookup(&Caller::Lead, "f0").is_none(), "evicted");
        assert!(
            calls.lookup(&Caller::Lead, "kept").is_some(),
            "running kept"
        );
        drop(running);
        assert_eq!(seen.wait(None).await, Outcome::Lost);
    }
}
