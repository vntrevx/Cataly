//! Keep the legacy checks readable on rollback. New-only proof is stored in a separate field.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use serde_json::{Value, json};

use super::{DEFAULT_TIMEOUT, Signal};

#[derive(Deserialize)]
struct ReadFields {
    checks: Vec<Value>,
    proof: Option<Vec<Option<Value>>>,
}

#[derive(Serialize)]
struct WriteFields<'a> {
    checks: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proof: Option<Vec<Option<&'a Signal>>>,
}

// 0.2.32 requires a nonempty list. Its reader treats this private proof as unavailable,
// backed by the same inert command as every other proof it does not understand.
const NO_CHECKS: &str = "no_checks";

fn blocked_check() -> Value {
    // The old reader accepts this shape, but the runner refuses to start a command with no argv.
    json!({"kind": "command", "argv": []})
}

pub(in crate::lanes) fn serialize<S: Serializer>(
    signals: &[Signal],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if signals.is_empty() {
        return json!({"checks": [blocked_check()], "proof": [NO_CHECKS]}).serialize(serializer);
    }
    let (checks, proof): (Vec<_>, Vec<_>) = signals
        .iter()
        .map(|signal| match signal {
            Signal::Command {
                argv,
                expected_exit: 0,
                pattern,
                timeout: DEFAULT_TIMEOUT,
            } => {
                let check = match pattern {
                    Some(p) => json!({"kind": "command", "argv": argv, "pattern": p}),
                    None => json!({"kind": "command", "argv": argv}),
                };
                (check, None)
            }
            Signal::Unavailable(value) => (value.clone(), None),
            Signal::Command { .. } | Signal::Owner { .. } => (blocked_check(), Some(signal)),
        })
        .unzip();
    let proof = proof.iter().any(Option::is_some).then_some(proof);
    WriteFields { checks, proof }.serialize(serializer)
}

fn legacy(value: Value) -> Signal {
    match value.get("kind").and_then(Value::as_str) {
        Some("command")
            if value.get("expected_exit").is_none() && value.get("timeout").is_none() =>
        {
            Signal::from_input(&value).unwrap_or(Signal::Unavailable(value))
        }
        _ => Signal::Unavailable(value),
    }
}

pub(in crate::lanes) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Signal>, D::Error> {
    let ReadFields { checks, proof } = ReadFields::deserialize(deserializer)?;
    let Some(proof) = proof else {
        return Ok(checks.into_iter().map(legacy).collect());
    };
    if proof.len() != checks.len() {
        return Err(D::Error::custom(
            "stored proof does not line up with checks",
        ));
    }
    if matches!(proof.as_slice(), [Some(Value::String(marker))] if marker == NO_CHECKS)
        && checks == [blocked_check()]
    {
        return Ok(Vec::new());
    }
    checks
        .into_iter()
        .zip(proof)
        .map(|(check, proof)| match proof {
            None => Ok(legacy(check)),
            Some(item) if check == blocked_check() => {
                Ok(Signal::from_input(&item).unwrap_or(Signal::Unavailable(check)))
            }
            Some(_) => Err(D::Error::custom("stored proof has no matching check")),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{parse, run_all};
    use super::*;
    use crate::sys::fs::tests::scratch;
    use crate::worker::Place;

    #[derive(Deserialize, Serialize)]
    struct RecordChecks {
        #[serde(flatten, with = "super")]
        checks: Vec<Signal>,
    }

    // A rollback reads checks as a strict internally tagged enum, but ignores additional record fields.
    #[derive(Deserialize, Serialize)]
    struct RollbackRecord {
        checks: Vec<RollbackCheck>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    enum RollbackCheck {
        Command {
            argv: Vec<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pattern: Option<String>,
        },
    }

    #[test]
    fn no_checks_round_trip_and_fail_closed_on_rollback() {
        let empty: RecordChecks = serde_json::from_value(json!({"checks": []})).unwrap();
        let saved = serde_json::to_value(empty).unwrap();
        let current: RecordChecks = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(current.checks, Vec::<Signal>::new());

        // 0.2.32 requires aligned fields and falls back to the blocked check for unknown proof.
        let old: ReadFields = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(old.checks, [blocked_check()]);
        let proof = old.proof.unwrap();
        assert_eq!(proof.len(), old.checks.len());
        assert!(Signal::from_input(proof[0].as_ref().unwrap()).is_err());
        let old: RollbackRecord = serde_json::from_value(saved).unwrap();
        let rewritten: RecordChecks =
            serde_json::from_value(serde_json::to_value(old).unwrap()).unwrap();
        assert!(matches!(
            rewritten.checks.as_slice(),
            [Signal::Unavailable(_)]
        ));
    }

    #[test]
    fn only_the_complete_empty_proof_envelope_means_no_checks() {
        for proof in [
            json!([null]),
            json!(["unknown"]),
            json!([{"kind":"no_checks"}]),
        ] {
            let read: RecordChecks = serde_json::from_value(json!({
                "checks": [blocked_check()], "proof": proof
            }))
            .unwrap();
            assert!(matches!(read.checks.as_slice(), [Signal::Unavailable(_)]));
        }
        for bad in [
            json!({"checks": [], "proof": [NO_CHECKS]}),
            json!({"checks": [{"kind":"command", "argv":["true"]}], "proof": [NO_CHECKS]}),
        ] {
            assert!(serde_json::from_value::<RecordChecks>(bad).is_err());
        }
    }

    #[tokio::test]
    async fn rollback_can_read_new_records_but_cannot_pass_new_only_items() {
        let cwd = scratch("proof-rollback");
        let input = json!([
            {"kind": "command", "argv": ["true"], "pattern": "^$"},
            {"kind": "command", "argv": ["true"], "timeout": 2},
            {"kind": "command", "argv": ["false"], "expected_exit": 1},
            {"kind": "owner", "text": "Review"}
        ]);
        let checks = parse(&input).unwrap();
        let value = serde_json::to_value(RecordChecks {
            checks: checks.clone(),
        })
        .unwrap();
        let current: RecordChecks = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(current.checks, checks);
        let rollback: RollbackRecord = serde_json::from_value(value).unwrap();
        let rollback = serde_json::to_value(rollback).unwrap();
        assert_eq!(rollback["checks"][0], input[0]);
        for check in rollback["checks"].as_array().unwrap().iter().skip(1) {
            assert_eq!(*check, blocked_check());
        }
        // Old writes can forget the additive field. They must leave behind failure, not success.
        let restored: RecordChecks = serde_json::from_value(rollback).unwrap();
        let outcomes = run_all(&restored.checks, &Place::Local, &cwd, None).await;
        assert_eq!(
            outcomes.iter().map(|o| o.pass).collect::<Vec<_>>(),
            [true, false, false, false]
        );
    }

    /// Retired checks stay as stored. A stored `file` check is still proved, so a work session
    /// open at the update can finish: a bare path by its existence, one with a hash or a field by
    /// the owner. Other retired kinds cannot pass.
    #[tokio::test]
    async fn retired_stored_checks_are_preserved_and_files_still_prove() {
        let cwd = scratch("proof-retired");
        std::fs::write(cwd.join("present"), "proof").unwrap();
        let old = json!({"checks": [
            {"kind": "file", "path": "present"},
            {"kind": "file", "path": "absent"},
            {"kind": "file", "path": "present", "sha256": "00"},
            {"kind": "pr_policy", "repo": "o/r", "number": 7},
            {"kind": "command", "argv": ["true"]}
        ]});
        let stored: RecordChecks = serde_json::from_value(old.clone()).unwrap();
        let outcomes = run_all(&stored.checks, &Place::Local, &cwd, None).await;
        assert_eq!(
            outcomes
                .iter()
                .map(|o| (o.pass, o.owner))
                .collect::<Vec<_>>(),
            [
                (true, false),
                (false, false),
                (false, true),
                (false, false),
                (true, false)
            ]
        );
        assert_eq!(serde_json::to_value(stored).unwrap(), old);
    }
}
