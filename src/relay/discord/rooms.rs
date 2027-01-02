//! The Discord room of a run's dialog: a lane's thread or source room, or the configured home
//! for the lead's own local input. An unknown origin is not evidence of local input.

use serde_json::Value;

use super::Snowflake;
use crate::host::inbox::{self, HUB_SENDER, LEAD, WATCH_SENDER};
use crate::jobs::event::EventKind;
use crate::lanes::record::Record;
use crate::store::host::{InboxRow, LATEST_PREFIX};
use crate::store::{Reads, Store};

/// A lane's room ([`Record::room`]).
pub(crate) fn of_record(rec: &Record) -> Option<Snowflake> {
    rec.room().and_then(Snowflake::parse)
}

fn lane(r: &Reads, key: &str) -> rusqlite::Result<Option<Snowflake>> {
    Ok(r.lane(key)?
        .and_then(|row| serde_json::from_str::<Record>(&row.record).ok())
        .as_ref()
        .and_then(of_record))
}

/// What one message handed to the lead is about.
enum About {
    /// A startup note accompanies the wake without choosing its room.
    Note,
    /// A local owner request or an unlinked timer.
    Home,
    /// A work event about this lane: its `lane` field, else its subject.
    Lane(String),
    /// An event of another kind.
    Other,
}

fn about(r: &Reads, row: &InboxRow) -> rusqlite::Result<About> {
    if row.owner {
        // `chat send` and relays both use the owner sender. A relayed request without
        // a waiting Discord reply must not put its approval in another conversation.
        let local = row.sender == "owner" && row.identity.is_none() && !inbox::relayed(row);
        return Ok(if local { About::Home } else { About::Other });
    }
    let Some(i) = row.identity.as_deref() else {
        return Ok(About::Other);
    };
    if !matches!(row.sender.as_str(), HUB_SENDER | WATCH_SENDER) {
        return Ok(About::Other);
    }
    let (kind, key) = if let Some(rest) = i.strip_prefix("event:") {
        let Some(e) = rest
            .trim()
            .parse()
            .ok()
            .map(|id| r.event(id))
            .transpose()?
            .flatten()
        else {
            return Ok(About::Other);
        };
        if e.kind == EventKind::HubResumed.name() && e.body.is_none() && e.body_path.is_none() {
            return Ok(About::Note);
        }
        let fields = e
            .fields
            .as_deref()
            .and_then(|f| serde_json::from_str::<Value>(f).ok());
        if e.kind == EventKind::TimerFired.name() {
            // A timer can name an owner message even after that message is gone.
            let local = fields.is_some_and(|f| {
                f.get("answers").and_then(Value::as_str) == Some("")
                    && f.get("message").and_then(Value::as_str) == Some("")
            });
            return Ok(if local { About::Home } else { About::Other });
        }
        let field = fields.and_then(|f| {
            f.get("lane")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
        let key = field.unwrap_or_else(|| e.subject.trim().to_string());
        if key.is_empty() {
            return Ok(About::Other);
        }
        (e.kind, key)
    } else if let Some(rest) = i.strip_prefix(LATEST_PREFIX) {
        let Some((kind, subject)) = rest.split_once(':') else {
            return Ok(About::Other);
        };
        let (kind, subject) = (kind.trim(), subject.trim());
        if kind.is_empty() || subject.is_empty() {
            return Ok(About::Other);
        }
        (kind.to_string(), subject.to_string())
    } else if i.starts_with("resume-note:") {
        return Ok(About::Note);
    } else {
        return Ok(About::Other);
    };
    Ok(if kind.starts_with("work.") || kind.starts_with("lane.") {
        About::Lane(key)
    } else {
        About::Other
    })
}

fn run(r: &Reads, home: Option<Snowflake>) -> rusqlite::Result<Option<Snowflake>> {
    let rows = r.newest_delivery_rows(LEAD)?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut room = None;
    for row in rows {
        if !matches!(row.state.as_str(), "sent" | "delivered") {
            return Ok(None);
        }
        let here = match about(r, &row)? {
            About::Note => continue,
            About::Home => home,
            About::Lane(key) => lane(r, &key)?,
            About::Other => None,
        };
        match (here, room) {
            (Some(here), None) => room = Some(here),
            (Some(here), Some(was)) if here == was => {}
            _ => return Ok(None),
        }
    }
    Ok(room.or(home))
}

/// Without a waiting Discord reply, every input in the newest delivery must agree on a room.
/// A startup notice alone takes the home channel; missing or conflicting routes fail closed.
pub(crate) async fn of_run(store: &Store, home: Option<Snowflake>) -> Option<Snowflake> {
    store.read(move |r| run(r, home)).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::store::NewEvent;
    use crate::store::host::{Admit, DeliveryRow, HostWrite};
    use crate::store::lanes::LaneWrite;
    use crate::store::tests::{event, open_temp};

    async fn seed_lane(store: &Store, key: &str, room: &str) {
        let record = json!({
            "key": key,
            "title": "Fix it",
            "brief": "Do the thing",
            "checks": [{ "kind": "command", "argv": ["true"] }],
            "thread": format!("discord:{room}"),
            "cwd": "/tmp",
            "model": "p/m",
            "thinking": null,
            "origin": null,
            "look_only": false,
            "worktrees": [],
            "state": "running",
            "prev": null,
            "outcome": null,
            "opened_ms": 1,
            "closed_ms": null,
            "run_id": "r1",
            "handle": null,
            "session_id": null,
            "session_file": null,
            "earlier_ids": [],
            "pid": null,
            "start_note": null,
            "held_by": null,
            "hold_reason": null,
            "claim": null,
            "objection": [],
            "intent": null,
            "receipt": [],
            "lost": null,
            "last_block": null,
            "doubt": null,
            "watch": {
                "ceiling": null,
                "dialogs": [],
                "active_noticed": false,
                "thread_post_ms": null
            },
            "spend": null
        })
        .to_string();
        store
            .lanes(LaneWrite::Save {
                key: key.into(),
                state: "running".into(),
                outcome: None,
                thread: Some(format!("discord:{room}")),
                opened_ms: 1,
                closed_ms: None,
                record,
                expect: None,
                note: None,
                owner: None,
            })
            .await
            .unwrap();
    }

    /// A routed hub event (with identity) or an owner's message (without one).
    async fn deliver(store: &Store, sent_ms: i64, text: &str, identity: Option<&str>) {
        let delivery_id = format!("d{sent_ms}");
        let owner = identity.is_none();
        store
            .host(HostWrite::AdmitSend {
                admit: Admit {
                    target: LEAD.into(),
                    request_id: None,
                    digest: format!("digest-{delivery_id}"),
                    sender: if owner { "owner" } else { HUB_SENDER }.into(),
                    text: text.into(),
                    urgent: true,
                    owner,
                    identity: identity.map(str::to_string),
                },
                delivery: DeliveryRow {
                    id: delivery_id,
                    target: LEAD.into(),
                    handle: "h1".into(),
                    session_id: "s1".into(),
                    session_file: "/f".into(),
                    kind: "wake".into(),
                    text: "[cataly]".into(),
                    state: "sent".into(),
                    resent: false,
                    created_ms: sent_ms,
                    sent_ms,
                    detail: None,
                },
                inbox: Vec::new(),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn blank_lane_field_falls_back_to_event_subject() {
        let (store, _writer, _dir) = open_temp("discord-rooms-event");
        let room = "123456789012345678";
        seed_lane(&store, "web-1", room).await;
        let events = store
            .append_events(vec![NewEvent {
                at_ms: 10,
                job: "watch".into(),
                subject: "web-1".into(),
                kind: "lane.held",
                severity: "attention",
                text: "held".into(),
                body: None,
                body_path: None,
                fields: Some(r#"{"lane":"   "}"#.into()),
                urgent: false,
                dry: false,
                destinations: vec!["lead".into()],
            }])
            .await
            .unwrap();
        let identity = format!("event:{}", events[0].id);
        deliver(&store, 10, "held", Some(&identity)).await;

        let home = Snowflake::parse("600000000000000001");
        assert_eq!(of_run(&store, home).await, Snowflake::parse(room));
    }

    #[tokio::test]
    async fn latest_prefix_trims_subject_and_rejects_blank_subject() {
        let (store, _writer, _dir) = open_temp("discord-rooms-latest");
        let room = "123456789012345678";
        seed_lane(&store, "web-1", room).await;
        let home = Snowflake::parse("600000000000000001");
        deliver(&store, 10, "tick", Some("latest:work.tick: web-1 ")).await;
        assert_eq!(of_run(&store, home).await, Snowflake::parse(room));

        deliver(&store, 20, "tick", Some("latest:work.tick:   ")).await;
        assert_eq!(of_run(&store, home).await, None);
        let parsed = store
            .read(|r| about(r, &r.newest_delivery_rows(LEAD)?[0]))
            .await
            .unwrap();
        assert!(matches!(parsed, About::Other));
        deliver(&store, 30, "tick", Some("latest:work.tick:missing")).await;
        assert_eq!(of_run(&store, home).await, None);
    }

    #[tokio::test]
    async fn only_local_owner_input_can_use_home_without_a_waiting_reply() {
        let (store, _writer, _dir) = open_temp("discord-rooms-owner");
        let home = Snowflake::parse("600000000000000001");
        assert_eq!(of_run(&store, home).await, None);
        deliver(&store, 1, "local wake", None).await;
        assert_eq!(of_run(&store, home).await, home);
        for (time, relay) in [(2, "telegram"), (3, "slack"), (4, "discord")] {
            let tag = crate::relay::pipeline::tag(relay, "room", "123");
            deliver(&store, time, &format!("{tag} request from the owner"), None).await;
            assert_eq!(of_run(&store, home).await, None, "{relay}");
        }
    }

    #[tokio::test]
    async fn startup_and_only_unlinked_timers_can_use_home() {
        let (store, _writer, _dir) = open_temp("discord-rooms-local");
        let home = Snowflake::parse("600000000000000001");
        let startup = event("hub", EventKind::HubResumed.name(), &[]);
        let mut timer = event("hub", EventKind::TimerFired.name(), &[]);
        timer.fields = Some(json!({"answers":"", "message":""}).to_string());
        let mut linked = timer.clone();
        linked.fields = Some(
            json!({"answers":"slack:C/123", "message":"; it answers slack:C/123"}).to_string(),
        );
        let events = store
            .append_events(vec![startup, timer, linked])
            .await
            .unwrap();
        for (e, expected) in [(&events[0], home), (&events[1], home), (&events[2], None)] {
            let identity = format!("event:{}", e.id);
            deliver(&store, e.id, &e.text, Some(&identity)).await;
            assert_eq!(of_run(&store, home).await, expected, "{e:?}");
        }
    }
}
