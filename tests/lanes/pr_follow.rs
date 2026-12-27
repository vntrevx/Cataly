//! WS req. 40: a pull request followed for a work session reports in that session's thread too.
//! A `pr` job beside the fake Discord reads the PR from the fake `gh`; its own destination is the
//! owner's room. Each tick changes the job's period, which runs it at once.

use super::*;

/// The `pr` job `prs` added to the config the hub started with.
struct PrJob {
    base: String,
    gh: PathBuf,
    minutes: std::cell::Cell<i64>,
}

impl PrJob {
    fn new(hub: &TestHub) -> Self {
        let job = Self {
            base: std::fs::read_to_string(hub.config_path()).unwrap(),
            gh: hub.install_fake("gh"),
            minutes: std::cell::Cell::new(10),
        };
        comments(hub, &[]);
        job.tick(hub);
        job
    }

    /// One live tick, returned once it has finished: a finished tick sets the next one a whole
    /// period ahead.
    fn tick(&self, hub: &TestHub) {
        self.tick_with(hub, || {});
    }

    fn tick_with(&self, hub: &TestHub, during: impl FnOnce()) {
        let minutes = self.minutes.get() + 1;
        self.minutes.set(minutes);
        hub.write_config(&format!(
            "{}[destinations.room]\nkind = \"discord\"\nchannel = \"{CH}\"\n\
             [jobs.prs]\nkind = \"pr\"\ngh = \"{}\"\nlogin = \"me\"\nevery = \"{minutes}m\"\n\
             destinations = [\"room\"]\n",
            self.base,
            self.gh.display()
        ));
        let before = epoch_ms();
        assert!(hub.cli(&["config", "reload"]).status.success());
        during();
        hub.until(WAIT, || {
            let due = hub.job("prs")["next_due_ms"].as_i64()?;
            (due >= before + minutes * 60_000).then_some(())
        });
    }
}

fn epoch_ms() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

/// The fake `gh`'s PR o/r#1: open, quiet but for these comments by someone else.
fn comments(hub: &TestHub, bodies: &[&str]) {
    let fixture = |file: &str, value: Value| {
        hub.fixture("gh", &format!("{file}.json"), Some(&value.to_string()));
    };
    let sha = "1".repeat(40);
    fixture(
        "repos_o_r_pulls_1",
        json!({ "number": 1, "state": "open", "merged": false, "title": "Change 1",
                "head": { "sha": sha } }),
    );
    for list in ["comments", "reviews", "commits"] {
        fixture(&format!("repos_o_r_pulls_1_{list}"), json!([]));
    }
    let comments: Vec<Value> = (10..)
        .zip(bodies)
        .map(|(id, body)| {
            json!({ "id": id, "user": { "login": "alice" }, "body": body,
                    "html_url": format!("https://github.com/o/r/pull/1#c{id}") })
        })
        .collect();
    fixture("repos_o_r_issues_1_comments", json!(comments));
    fixture(
        &format!("repos_o_r_commits_{sha}_check-runs"),
        json!({ "check_runs": [] }),
    );
    fixture(
        &format!("repos_o_r_commits_{sha}_status"),
        json!({ "statuses": [] }),
    );
}

/// The lead, which follows o/r#1 with its tool.
struct Lead {
    bridge: Bridge,
    session: Value,
    calls: usize,
}

impl Lead {
    fn new(hub: &TestHub) -> Self {
        let (bridge, meta) = lead_bridge(hub);
        Self {
            bridge,
            session: meta["session"].clone(),
            calls: 0,
        }
    }

    /// `op` on o/r#1 with `more` inputs: the tool's text, as an error when it refused.
    fn pr(&mut self, op: &str, more: &Value) -> Result<String, String> {
        let mut input = json!({ "op": op, "pr": "o/r#1" });
        for (k, v) in more.as_object().unwrap() {
            input[k] = v.clone();
        }
        self.calls += 1;
        let call = format!("pr{}", self.calls);
        match lead_tool(&mut self.bridge, &self.session, &call, input) {
            (text, false) => Ok(text),
            (text, true) => Err(text),
        }
    }
}

/// Where the feedback event quoting `words` went, once every delivery of it is settled, with the
/// work session and thread it names.
fn routes(hub: &TestHub, words: &str) -> (Vec<String>, Option<String>, Option<String>) {
    let db = recovery::db(hub);
    let like = format!("%{words}%");
    let (session, thread, run): (Option<String>, Option<String>, Option<String>) = db
        .query_row(
            "SELECT json_extract(fields, '$.lane'), json_extract(fields, '$.thread'), \
             json_extract(fields, '$.run_id') FROM events WHERE kind = 'pr.feedback' AND text LIKE ?1",
            [&like],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    if let Some(key) = &session {
        assert_eq!(run.as_deref(), stored_record(hub, key)["run_id"].as_str());
    }
    let target = session.as_deref().unwrap_or("lead");
    hub.until(WAIT, || {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM inbox WHERE target = ?1 AND owner = 0 \
             AND state = 'delivered' AND text LIKE ?2)",
            [target, &like],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
        .then_some(())
    });
    let to = hub.until(WAIT, || {
        let mut stmt = db
            .prepare(
                "SELECT d.destination, d.state FROM event_deliveries d \
                 JOIN events e ON e.id = d.event_id \
                 WHERE e.kind = 'pr.feedback' AND e.text LIKE ?1 ORDER BY d.destination",
            )
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([&like], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows.iter()
            .all(|(_, state)| state == "sent")
            .then(|| rows.into_iter().map(|(to, _)| to).collect::<Vec<_>>())
    });
    (to, session, thread)
}

fn said_in(fake: &FakeDiscord, room: &str, words: &str) -> usize {
    fake.bot_messages(room)
        .iter()
        .filter(|m| m["content"].as_str().unwrap_or_default().contains(words))
        .count()
}

/// Followed for an open work session, new feedback reaches its thread as well as the job's room;
/// followed again with `thread: none` it names the session but reaches the room only, as it does
/// once the session is closed, when following it for that session is refused too.
#[test]
fn a_pr_followed_for_a_work_session_reports_in_its_thread() {
    let (fake, mut hub, work) = discord_lane_hub();
    let job = PrJob::new(&hub);
    let mut lead = Lead::new(&hub);
    open(
        &hub,
        "pr-work",
        &json!({ "thread": format!("discord:{THREAD}"), "cwd": work }),
    );
    let refused = lead
        .pr("pr.follow", &json!({ "thread": "none" }))
        .unwrap_err();
    assert!(refused.contains("needs the work session"), "{refused}");
    lead.pr("pr.follow", &json!({ "key": "pr-work" })).unwrap();
    job.tick(&hub);
    comments(&hub, &["please rename"]);
    job.tick(&hub);
    let (to, session, named) = routes(&hub, "please rename");
    assert_eq!(to, [format!("@discord:{THREAD}"), "room".to_string()]);
    assert_eq!(session.as_deref(), Some("pr-work"));
    assert_eq!(named, Some(format!("discord:{THREAD}")));
    assert_eq!(said_in(&fake, THREAD, "please rename"), 1);
    assert_eq!(said_in(&fake, CH, "please rename"), 1);

    let none = json!({ "key": "pr-work", "thread": "none" });
    lead.pr("pr.follow", &none).unwrap();
    comments(&hub, &["please rename", "and the docs"]);
    job.tick(&hub);
    let (to, session, named) = routes(&hub, "and the docs");
    assert_eq!(to, ["room"], "no thread");
    assert_eq!(session.as_deref(), Some("pr-work"));
    assert_eq!(named, None);
    assert_eq!(said_in(&fake, THREAD, "and the docs"), 0);
    let work = hub.until(WAIT, || {
        let work = record(&hub, "pr-work");
        (work["agent"] == "idle").then_some(work)
    });
    assert!(holds(&work["session_file"], "please rename"));
    assert!(holds(&work["session_file"], "and the docs"));

    lead.pr("pr.follow", &json!({ "key": "pr-work" })).unwrap();
    lane(&hub, "close", &json!({ "key": "pr-work", "note": "done" })).unwrap();
    let refused = lead
        .pr("pr.follow", &json!({ "key": "pr-work" }))
        .unwrap_err();
    assert!(refused.contains("no open work session"), "{refused}");
    comments(&hub, &["please rename", "and the docs", "after the close"]);
    job.tick(&hub);
    let (to, session, _) = routes(&hub, "after the close");
    assert_eq!(to, ["room"], "a closed work session hears nothing more");
    assert_eq!(session, None);
    let (_, transcript) = lead_received(&hub, "after the close");
    assert!(!transcript.contains("please rename"));
    assert!(!transcript.contains("and the docs"));
    assert!(!holds(&work["session_file"], "after the close"));
    hub.stop();
}

fn model_pr() -> (FakeDiscord, TestHub, PrJob) {
    let (fake, hub, work) = discord_lane_hub();
    let job = PrJob::new(&hub);
    let mut lead = Lead::new(&hub);
    open(&hub, "m-1", &json!({ "cwd": work }));
    lead.pr("pr.follow", &json!({ "key": "m-1", "thread": "none" }))
        .unwrap();
    (fake, hub, job)
}

fn arm_build(hub: &TestHub, model: &str) {
    lane(
        hub,
        "model.on_failure",
        &json!({ "key": "m-1", "model": model, "name": "build" }),
    )
    .unwrap();
}

fn commit_file(endpoint: &str) -> String {
    format!("repos_o_r_commits_{}_{endpoint}.json", "1".repeat(40))
}

fn check_runs(hub: &TestHub, checks: &Value) {
    hub.fixture(
        "gh",
        &commit_file("check-runs"),
        Some(&json!({ "check_runs": checks }).to_string()),
    );
}

/// A finished tick has stored its events, but the lead router may not have processed their
/// tickets yet. Wait for it before checking that a choice is still armed.
fn failure_counts(hub: &TestHub) -> (i64, i64) {
    let db = recovery::db(hub);
    let (counts, last) = db
        .query_row(
            "SELECT count(*), count(json_extract(fields, '$.failure_ticket')), coalesce(max(id), 0) \
             FROM events WHERE kind = 'pr.check_failed' AND json_extract(fields, '$.lane') = 'm-1'",
            [],
            |row| Ok(((row.get(0)?, row.get(1)?), row.get::<_, i64>(2)?)),
        )
        .unwrap();
    hub.until(WAIT, || {
        db.query_row(
            "SELECT CAST(value AS INTEGER) >= ?1 FROM meta WHERE key = 'lead_cursor'",
            [last],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
        .then_some(counts)
    })
}

#[test]
fn only_a_new_matching_pr_failure_switches_the_lane_once() {
    let (_fake, mut hub, job) = model_pr();
    let tick = |checks: &Value| {
        check_runs(&hub, checks);
        job.tick(&hub);
    };
    tick(&json!([{ "id": 1, "name": "Build", "conclusion": "failure" }]));
    let before = record(&hub, "m-1");
    arm_build(&hub, "fake/second:low");
    tick(&json!([
        { "id": 1, "name": "Build", "conclusion": "failure" },
        { "id": 2, "name": "lint", "conclusion": "failure" },
        { "id": 3, "name": "Build", "conclusion": "cancelled" },
        { "id": 4, "name": " Build ", "conclusion": "failure" },
        { "id": 5, "name": "Build", "conclusion": "timed_out" },
        { "id": 6, "name": "Build", "conclusion": "action_required" }
    ]));
    assert_eq!(failure_counts(&hub), (5, 0));
    assert_eq!(record(&hub, "m-1")["model_on_failure"], "fake/second:low");
    let failed = json!([{ "id": 7, "name": "Build", "conclusion": "failure" }]);
    tick(&failed);
    await_lane_model(&hub, &before, "fake/second", "low");
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());
    arm_build(&hub, "fake/primary:low");
    tick(&failed);
    assert_eq!(failure_counts(&hub), (6, 1));
    let status = record(&hub, "m-1");
    assert_eq!(status["model"], "fake/second");
    assert_eq!(status["model_on_failure"], "fake/primary:low");
    hub.stop();
}

fn during_status(hub: &TestHub, job: &PrJob, action: impl FnOnce()) {
    use rustix::fs::{Mode, OFlags, open};

    // The follower reads /status after /check-runs. Only a pending reader lets us open
    // the FIFO for writing; closing the writer releases that same response.
    let gate = hub
        .root
        .join("bin/gh-data")
        .join(format!("{}.gate", commit_file("status")));
    assert!(
        Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    job.tick_with(hub, || {
        let writer = hub.until(WAIT, || {
            let flags = OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
            match open(&gate, flags, Mode::empty()) {
                Err(rustix::io::Errno::NXIO) => None,
                result => Some(result.unwrap()),
            }
        });
        action();
        drop(writer);
    });
    std::fs::remove_file(gate).unwrap();
}

#[test]
fn a_pr_read_in_progress_cannot_wake_a_reopened_run() {
    let (_fake, mut hub, job) = model_pr();
    job.tick(&hub);
    comments(&hub, &["review for the previous run"]);
    check_runs(
        &hub,
        &json!([{ "id": 1, "name": "Build", "conclusion": "failure" }]),
    );
    during_status(&hub, &job, || {
        lane(&hub, "stop", &json!({"key":"m-1", "reason":"pause"})).unwrap();
        lane(&hub, "reopen", &json!({"key":"m-1"})).unwrap();
    });
    let work = record(&hub, "m-1");
    for words in ["review for the previous run", "check Build failure"] {
        lead_received(&hub, words);
        assert!(!holds(&work["session_file"], words));
    }
    hub.stop();
}

#[test]
fn a_pr_failure_already_read_cannot_spend_a_replacement_choice() {
    let (_fake, mut hub, job) = model_pr();
    job.tick(&hub);
    let before = record(&hub, "m-1");
    arm_build(&hub, "fake/first:low");
    let failed = |id| json!([{ "id": id, "name": "Build", "conclusion": "failure" }]);
    check_runs(&hub, &failed(1));
    during_status(&hub, &job, || arm_build(&hub, "fake/second:low"));
    assert_eq!(failure_counts(&hub).0, 1);
    let status = record(&hub, "m-1");
    assert_eq!(status["model"], "fake/primary");
    assert!(status["pending_model"].is_null());
    assert_eq!(status["model_on_failure"], "fake/second:low");

    check_runs(&hub, &failed(2));
    job.tick(&hub);
    await_lane_model(&hub, &before, "fake/second", "low");
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());
    hub.stop();
}

#[test]
fn only_a_new_commit_status_failure_switches_the_lane_once() {
    let (_fake, mut hub, job) = model_pr();
    // A check run and a commit status can have the same numeric ID.
    check_runs(
        &hub,
        &json!([{ "id": 11, "name": "Build", "conclusion": "failure" }]),
    );
    let tick = |id, state: &str| {
        let status = json!({ "statuses": [{ "id": id, "context": "Build", "state": state }] });
        hub.fixture("gh", &commit_file("status"), Some(&status.to_string()));
        job.tick(&hub);
    };
    tick(10, "failure");
    let before = record(&hub, "m-1");
    arm_build(&hub, "fake/second:low");
    tick(10, "failure");
    assert_eq!(failure_counts(&hub), (0, 0));
    assert_eq!(record(&hub, "m-1")["model_on_failure"], "fake/second:low");

    tick(11, "failure");
    assert_eq!(
        model::answer_model(&hub, &before["session_file"], "check Build failure"),
        "second"
    );
    await_lane_model(&hub, &before, "fake/second", "low");
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());
    arm_build(&hub, "fake/first:low");
    tick(11, "failure");
    tick(12, "success");
    assert_eq!(failure_counts(&hub), (1, 1));
    assert_eq!(record(&hub, "m-1")["model_on_failure"], "fake/first:low");

    tick(13, "failure");
    await_lane_model(&hub, &before, "fake/first", "low");
    tick(13, "failure");
    assert_eq!(failure_counts(&hub), (2, 2));
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());
    let switches = std::fs::read_to_string(data(&hub).join("models-set")).unwrap();
    assert!(
        switches.lines().eq(["fake/second", "fake/first"]),
        "{switches}"
    );
    hub.stop();
}

/// A PR followed again for no work session reports to the job's own destination only, as one
/// never linked does; once unfollowed it reports nothing.
#[test]
fn a_pr_followed_again_for_no_work_session_reports_as_before() {
    let (fake, mut hub, work) = discord_lane_hub();
    let job = PrJob::new(&hub);
    let mut lead = Lead::new(&hub);
    open(
        &hub,
        "pr-work",
        &json!({ "thread": format!("discord:{THREAD}"), "cwd": work }),
    );
    lead.pr("pr.follow", &json!({ "key": "pr-work" })).unwrap();
    job.tick(&hub);
    lead.pr("pr.follow", &json!({})).unwrap();
    let listed = hub.call("pr.list", json!({})).unwrap();
    assert_eq!(listed["prs"][0]["pr"], "o/r#1");
    assert!(listed["prs"][0].get("lane").is_none(), "{listed}");
    comments(&hub, &["a remark"]);
    job.tick(&hub);
    let (to, session, thread) = routes(&hub, "a remark");
    assert_eq!(to, ["room"]);
    assert_eq!((session, thread), (None, None));
    assert_eq!(said_in(&fake, THREAD, "a remark"), 0);
    assert_eq!(said_in(&fake, CH, "a remark"), 1);

    lead.pr("pr.follow", &json!({ "key": "pr-work" })).unwrap();
    lead.pr("pr.unfollow", &json!({})).unwrap();
    comments(&hub, &["a remark", "after the unfollow"]);
    job.tick(&hub);
    let told = hub
        .events()
        .iter()
        .filter(|e| e["text"].as_str().unwrap().contains("after the unfollow"))
        .count();
    assert_eq!(told, 0, "an unfollowed PR is not read");
    hub.stop();
}
