//! Old lane records, including a close in progress, must survive an upgrade.
use serde_json::{Value, json};

use super::{Claim, Intent, OpenInput, Record, State, validate};
use crate::config::Config;
use crate::host::headless::Headless;
use crate::lanes::Lanes;

fn built(checks: Value) -> Record {
    let config = Config::default();
    let input = OpenInput {
        key: "web-1".into(),
        title: "Fix it".into(),
        brief: Some("Do the thing".into()),
        checks,
        cwd: Some(std::env::temp_dir().display().to_string()),
        model: Some("p/m".into()),
        ..OpenInput::default()
    };
    let valid = validate(&input, &config.lanes).unwrap();
    Lanes::<Headless>::build(&valid, &config, "run".into())
}

/// A record on its way out: claimed, then closing with a recorded intent.
fn closing() -> Record {
    let mut rec = built(json!([
        { "kind": "command", "argv": ["true"] },
        { "kind": "owner", "text": "looks right" },
    ]));
    rec.state = State::Closing;
    rec.prev = Some(State::Claimed);
    rec.claim = Some(Claim {
        at_ms: 1,
        evidence: "tests pass".into(),
        close_at_ms: 2,
    });
    rec.intent = Some(Intent {
        outcome: "completed".into(),
        note: "done".into(),
        condition: None,
        checks: vec!["true: pass".into()],
        step: "receipt".into(),
        receipt: vec!["closed".into()],
        quiescence: crate::host::startup::Cleanup::Unknown,
    });
    rec
}

/// The closing record as 0.2.12 stored it, byte for byte.
const STORED_BY_0_2_12: &str = r#"{"key":"web-1","title":"Fix it","brief":"Do the thing","checks":[{"argv":["true"],"kind":"command"},{"argv":[],"kind":"command"}],"proof":[null,{"kind":"owner","text":"looks right"}],"thread":null,"cwd":"/tmp","model":"p/m","thinking":null,"origin":null,"look_only":false,"ceilings":{"minutes":null,"tokens":null,"cost":null},"worktrees":[],"state":"closing","prev":"claimed","outcome":null,"opened_ms":1796741601604,"closed_ms":null,"run_id":"run","handle":null,"session_id":null,"session_file":null,"earlier_ids":[],"pid":null,"start_note":null,"startup_cleanup":"unknown","pending_reopen":null,"held_by":null,"hold_reason":null,"claim":{"at_ms":1,"evidence":"tests pass","close_at_ms":2},"objection":[],"intent":{"outcome":"completed","note":"done","condition":null,"checks":["true: pass"],"step":"receipt","receipt":["closed"],"lesson":null,"quiescence":"unknown"},"receipt":[],"lost":null,"deny":[],"allow":[],"grants":[],"last_block":null,"doubt":null,"watch":{"round_ms":1796741601604,"reminders":0,"alerted":false,"stuck":false,"active_ms":0,"ceiling":null,"ceiling_warned":[],"dialogs":[],"active_noticed":false,"thread_post_ms":null,"held_back":null},"spend":null,"priority":5,"runtime":"headless","worker":null}"#;

#[test]
fn a_record_0_2_12_stored_reads_as_the_same_record() {
    let read: Record = serde_json::from_str(STORED_BY_0_2_12).unwrap();
    let mut same = closing();
    same.cwd = "/tmp".into();
    same.opened_ms = 1_796_741_601_604;
    assert_eq!(read, same);
    let rewritten = serde_json::to_vec(&read).unwrap();
    assert_eq!(serde_json::from_slice::<Record>(&rewritten).unwrap(), same);
}
