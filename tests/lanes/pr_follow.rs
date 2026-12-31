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
    pull(hub, 1, bodies, &json!([]));
}

fn head(number: u8) -> String {
    number.to_string().repeat(40)
}

fn pull_info(hub: &TestHub, number: u8, draft: Option<bool>) {
    let mut info = json!({ "number": number, "state": "open", "merged": false,
                           "title": format!("Change {number}"),
                           "head": { "sha": head(number) } });
    if let Some(draft) = draft {
        info["draft"] = json!(draft);
    }
    hub.fixture(
        "gh",
        &format!("repos_o_r_pulls_{number}.json"),
        Some(&info.to_string()),
    );
}

fn pull(hub: &TestHub, number: u8, bodies: &[&str], checks: &Value) {
    let fixture = |file: &str, value: Value| {
        hub.fixture("gh", &format!("{file}.json"), Some(&value.to_string()));
    };
    let sha = head(number);
    pull_info(hub, number, None);
    for list in ["comments", "reviews", "commits"] {
        fixture(&format!("repos_o_r_pulls_{number}_{list}"), json!([]));
    }
    let comments: Vec<Value> = (10..)
        .zip(bodies)
        .map(|(id, body)| {
            json!({ "id": id, "user": { "login": "alice" }, "body": body,
                    "html_url": format!("https://github.com/o/r/pull/{number}#c{id}") })
        })
        .collect();
    fixture(
        &format!("repos_o_r_issues_{number}_comments"),
        json!(comments),
    );
    fixture(
        &format!("repos_o_r_commits_{sha}_check-runs"),
        json!({ "check_runs": checks }),
    );
    fixture(
        &format!("repos_o_r_commits_{sha}_status"),
        json!({ "statuses": [] }),
    );
}

/// The lead, which follows pull requests with its tool.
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

    /// Follow and unfollow default to o/r#1. A refusal returns the tool's text as an error.
    fn pr(&mut self, op: &str, more: &Value) -> Result<String, String> {
        let mut input = json!({ "op": op });
        if op != "pr.list" {
            input["pr"] = json!("o/r#1");
        }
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

#[test]
fn a_follow_reports_ready_once_for_a_draft_transition_on_the_same_head() {
    let (_fake, mut hub, _) = discord_lane_hub();
    let job = PrJob::new(&hub);
    let mut lead = Lead::new(&hub);
    lead.pr("pr.follow", &json!({ "notify_ready": true }))
        .unwrap();
    let listed = hub.call("pr.list", json!({})).unwrap();
    assert_eq!(listed["prs"][0]["notify_ready"], true);

    let observe = |draft: Option<bool>| {
        pull_info(&hub, 1, draft);
        let probe = json!({"data": {"p0": {"pullRequest": {
            "state": "OPEN", "isDraft": draft,
            "reviews": {"pageInfo": {"hasNextPage": false}},
            "reviewThreads": {"pageInfo": {"hasNextPage": false}},
            "commits": {"nodes": [{"commit": {"statusCheckRollup": null}}]}
        }}}});
        hub.fixture("gh", "graphql.json", Some(&probe.to_string()));
        job.tick(&hub);
    };
    // Already ready at baseline, then a draft interrupted by an unknown flag: neither counts.
    for draft in [Some(false), Some(true), None, Some(false), Some(true)] {
        observe(draft);
    }
    assert_eq!(events_of(&hub, "pr.ready_for_review"), Vec::<Value>::new());
    check_runs(&hub, &json!([{ "status": "in_progress" }]));
    observe(Some(false));
    let ready = events_of(&hub, "pr.ready_for_review");
    assert_eq!(ready.len(), 1, "{ready:?}");
    assert_eq!(ready[0]["subject"], "o/r#1");
    assert_eq!(
        ready[0]["text"],
        "o/r#1 is ready for review. Checks are still running. https://github.com/o/r/pull/1"
    );
    let calls = || std::fs::read_to_string(hub.root.join("bin/gh-data/calls.log")).unwrap();
    let count = calls().lines().count();
    job.tick(&hub);
    assert_eq!(calls().lines().count(), count + 1, "only the change probe");
    assert_eq!(events_of(&hub, "pr.ready_for_review").len(), 1);
    check_runs(&hub, &json!([]));
    for draft in [true, false] {
        observe(Some(draft));
    }
    let ready = events_of(&hub, "pr.ready_for_review");
    assert_eq!(ready.len(), 2);
    assert!(
        ready
            .iter()
            .any(|e| e["text"] == "o/r#1 is ready for review. https://github.com/o/r/pull/1")
    );

    let db = recovery::db(&hub);
    hub.until(WAIT, || {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM event_deliveries d JOIN events e ON e.id = d.event_id \
             WHERE e.kind = 'pr.ready_for_review' AND d.destination = 'room' AND d.state = 'sent')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
        .then_some(())
    });
    // Notification only: no `gh pr review`, write method or GraphQL mutation.
    let calls = calls();
    assert!(calls.contains("isDraft"));
    let write_flags = [
        "-X",
        "--method",
        "-f",
        "-F",
        "--field",
        "--raw-field",
        "--input",
    ];
    for call in calls.lines() {
        let read = call.starts_with("api ")
            && !call
                .split_whitespace()
                .any(|arg| write_flags.contains(&arg));
        assert!(read || call.starts_with("api -f query=query"), "{call}");
    }
    hub.stop();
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

fn model_pr() -> (FakeDiscord, TestHub, PrJob, Lead) {
    let (fake, hub, work) = discord_lane_hub();
    let job = PrJob::new(&hub);
    let mut lead = Lead::new(&hub);
    open(&hub, "m-1", &json!({ "cwd": work }));
    lead.pr("pr.follow", &json!({ "key": "m-1", "thread": "none" }))
        .unwrap();
    (fake, hub, job, lead)
}

fn arm_build(hub: &TestHub, model: &str) {
    lane(
        hub,
        "model.on_failure",
        &json!({ "key": "m-1", "model": model, "name": "build" }),
    )
    .unwrap();
}

fn commit_file(number: u8, endpoint: &str) -> String {
    let sha = head(number);
    format!("repos_o_r_commits_{sha}_{endpoint}.json")
}

fn check_runs(hub: &TestHub, checks: &Value) {
    hub.fixture(
        "gh",
        &commit_file(1, "check-runs"),
        Some(&json!({ "check_runs": checks }).to_string()),
    );
}

#[test]
fn without_a_pr_job_a_follow_survives_reload_and_restart_and_reports_ci_to_its_lane() {
    let (mut hub, work) = lane_hub("");
    let base = std::fs::read_to_string(hub.config_path()).unwrap();
    let config = format!(
        "{base}[lead]\nmodel = 'fake/primary'\ncwd = '{}'\n",
        work.display()
    );
    hub.write_config(&config);
    hub.install_fake("gh");
    let path = std::env::join_paths(
        std::iter::once(hub.root.join("bin"))
            .chain(std::env::split_paths(&support::path_without_omp())),
    )
    .unwrap();
    hub.env.push(("PATH".into(), path.into()));
    hub.fixture("gh", "user.json", Some(r#"{"login":"me"}"#));
    comments(&hub, &[]);
    pull_info(&hub, 1, Some(true));
    start(&mut hub);
    open(&hub, "pr-work", &json!({ "cwd": work }));
    let file = record(&hub, "pr-work")["session_file"].clone();
    let mut lead = Lead::new(&hub);
    lead.pr(
        "pr.follow",
        &json!({ "key": "pr-work", "notify_ready": true }),
    )
    .unwrap();
    let listed = hub.until(WAIT, || {
        let list = hub.call("pr.list", json!({})).unwrap();
        (list["prs"][0]["state"] == "open").then_some(list)
    });
    assert_eq!(listed["prs"][0]["pr"], "o/r#1");
    assert_eq!(listed["prs"][0]["lane"], "pr-work");
    assert_eq!(listed["prs"][0]["notify_ready"], true);
    let text = lead.pr("pr.list", &json!({})).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), listed);
    assert_eq!(events_of(&hub, "pr.baseline").len(), 1);
    assert!(hub.cli(&["config", "reload"]).status.success());
    assert_eq!(hub.json(&["pr", "list", "--json"]), listed);
    drop(lead);
    hub.stop();

    // Make the next scheduled read due at startup without waiting three minutes.
    let job = listed["prs"][0]["job"].as_str().unwrap();
    assert_eq!(
        recovery::db(&hub)
            .execute(
                "UPDATE jobs SET next_due_ms = 0 WHERE name = ?1 AND next_due_ms > ?2",
                rusqlite::params![job, epoch_ms()],
            )
            .unwrap(),
        1
    );
    check_runs(
        &hub,
        &json!([{ "id": 1, "name": "Build", "conclusion": "failure" }]),
    );
    pull_info(&hub, 1, Some(false));
    // A notice that beats session recovery belongs to the lead. Release GitHub's
    // response when the original run can take it, regardless of startup speed.
    let gate = status_gate(&hub, 1);
    start(&mut hub);
    let writer = pending_status(&hub, &gate);
    hub.until(WAIT, || {
        let lane = record(&hub, "pr-work");
        (lane["live"] == true && lane["agent"] == "idle").then_some(())
    });
    drop(writer);
    hub.until(WAIT, || holds(&file, "check Build failure").then_some(()));
    let mut lead = Lead::new(&hub);
    let text = lead.pr("pr.list", &json!({})).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), listed);
    assert_eq!(events_of(&hub, "pr.check_failed").len(), 1);
    assert_eq!(events_of(&hub, "pr.ready_for_review").len(), 1);
    lead_received(&hub, "pr.ready_for_review");
    assert!(!holds(&file, "ready for review"));
    assert_eq!(events_of(&hub, "pr.baseline").len(), 1);
    assert_eq!(hub.json(&["pr", "list", "--json"]), listed);
    lead.pr("pr.unfollow", &json!({})).unwrap();
    drop(lead);
    assert_eq!(hub.json(&["pr", "list", "--json"])["prs"], json!([]));
    assert_eq!(std::fs::read_to_string(hub.config_path()).unwrap(), config);
    hub.stop();
}

#[test]
fn a_red_head_at_follow_time_reaches_work_once_without_triggering_a_model_switch() {
    let (_fake, mut hub, job, _) = model_pr();
    let file = record(&hub, "m-1")["session_file"].clone();
    arm_build(&hub, "fake/second:low");
    check_runs(
        &hub,
        &json!([{ "id": 1, "name": "Build", "conclusion": "failure" }]),
    );
    job.tick(&hub);
    let notice = "CI already has 1 failed check";
    hub.until(WAIT, || holds(&file, notice).then_some(()));
    job.tick(&hub);
    assert_eq!(events_of(&hub, "pr.baseline").len(), 1);
    assert_eq!(failure_counts(&hub), (0, 0));
    let transcript = std::fs::read_to_string(file.as_str().unwrap()).unwrap();
    assert_eq!(transcript.matches(notice).count(), 1);
    assert!(transcript.contains(&"1".repeat(40)));
    assert_eq!(record(&hub, "m-1")["model_on_failure"], "fake/second:low");
    hub.stop();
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
    let (_fake, mut hub, job, _) = model_pr();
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

fn status_gate(hub: &TestHub, number: u8) -> PathBuf {
    let gate = hub
        .root
        .join("bin/gh-data")
        .join(format!("{}.gate", commit_file(number, "status")));
    assert!(
        Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    gate
}

// The follower reads /status after /check-runs. Only a pending reader lets us open
// the FIFO for writing; closing the writer releases that same response.
fn pending_status(hub: &TestHub, gate: &Path) -> std::os::fd::OwnedFd {
    use rustix::fs::{Mode, OFlags, open};

    let writer = hub.until(WAIT, || {
        let flags = OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        match open(gate, flags, Mode::empty()) {
            Err(rustix::io::Errno::NXIO) => None,
            result => Some(result.unwrap()),
        }
    });
    std::fs::remove_file(gate).unwrap();
    writer
}

fn during_status(hub: &TestHub, job: &PrJob, number: u8, action: impl FnOnce()) {
    let gate = status_gate(hub, number);
    job.tick_with(hub, || {
        let _writer = pending_status(hub, &gate);
        action();
    });
}

#[test]
fn a_ready_transition_belongs_only_to_the_opt_in_that_observed_it() {
    let (_fake, mut hub, _) = discord_lane_hub();
    let job = PrJob::new(&hub);
    let mut lead = Lead::new(&hub);
    let on = json!({ "notify_ready": true });
    let off = json!({ "notify_ready": false });
    lead.pr("pr.follow", &json!({})).unwrap();
    for draft in [true, false] {
        pull_info(&hub, 1, Some(draft));
        job.tick(&hub);
    }
    assert_eq!(events_of(&hub, "pr.ready_for_review"), Vec::<Value>::new());

    // The read has seen ready, but the owner cancels and replaces the opt-in before commit.
    lead.pr("pr.follow", &on).unwrap();
    pull_info(&hub, 1, Some(true));
    job.tick(&hub);
    pull_info(&hub, 1, Some(false));
    during_status(&hub, &job, 1, || {
        lead.pr("pr.follow", &off).unwrap();
        let listed = hub.call("pr.list", json!({})).unwrap();
        assert!(listed["prs"][0].get("notify_ready").is_none(), "{listed}");
        lead.pr("pr.follow", &on).unwrap();
    });
    job.tick(&hub);
    assert_eq!(events_of(&hub, "pr.ready_for_review"), Vec::<Value>::new());

    pull_info(&hub, 1, Some(true));
    job.tick(&hub);
    pull_info(&hub, 1, Some(false));
    during_status(&hub, &job, 1, || {
        lead.pr("pr.unfollow", &json!({})).unwrap();
    });
    lead.pr("pr.follow", &json!({})).unwrap();
    job.tick(&hub);
    let listed = hub.call("pr.list", json!({})).unwrap();
    assert!(listed["prs"][0].get("notify_ready").is_none(), "{listed}");
    assert_eq!(events_of(&hub, "pr.ready_for_review"), Vec::<Value>::new());
    hub.stop();
}

#[test]
fn a_red_baseline_reaches_the_lead_when_the_link_changes_or_the_run_closes() {
    let (_fake, mut hub, job, mut lead) = model_pr();
    let file = record(&hub, "m-1")["session_file"].clone();
    let link = json!({ "key": "m-1" });
    lead.pr("pr.follow", &link).unwrap();
    let red = json!({ "id": 1, "name": "Build", "conclusion": "failure" });
    check_runs(&hub, &json!([red]));
    during_status(&hub, &job, 1, || {
        lead.pr("pr.follow", &json!({ "key": "m-1", "thread": "none" }))
            .unwrap();
    });
    let notice = "CI already has 1 failed check";
    lead_received(&hub, notice);
    assert!(!holds(&file, notice));
    job.tick(&hub);
    assert_eq!(events_of(&hub, "pr.baseline").len(), 1);
    let listed = hub.call("pr.list", json!({})).unwrap();
    assert_eq!(listed["prs"][0]["thread"], "none");

    lead.pr("pr.unfollow", &json!({})).unwrap();
    lead.pr("pr.follow", &link).unwrap();
    check_runs(&hub, &json!([red, { "id": 2, "conclusion": "failure" }]));
    during_status(&hub, &job, 1, || {
        lane(&hub, "close", &json!({ "key": "m-1", "note": "done" })).unwrap();
    });
    lead_received(&hub, "CI already has 2 failed check");
    assert_eq!(events_of(&hub, "pr.baseline").len(), 2);
    assert_eq!(events_of(&hub, "pr.check_failed"), Vec::<Value>::new());
    hub.stop();
}

#[test]
fn a_red_baseline_relinked_while_reading_the_next_pr_goes_to_the_lead() {
    relink_during_other_read(2, 1);
}

#[test]
fn a_red_baseline_linked_while_reading_the_previous_pr_goes_to_the_lead() {
    relink_during_other_read(1, 2);
}

// The same tick visits #1 (linked to m-1) then #2 (unlinked) before committing either.
fn relink_during_other_read(blocked: u8, changed: u8) {
    let (fake, mut hub, job, mut lead) = model_pr();
    open(&hub, "alt", &json!({}));
    lead.pr("pr.follow", &json!({ "pr": "o/r#2" })).unwrap();
    for number in [1, 2] {
        let red = json!([{ "id": number, "name": "Build", "conclusion": "failure" }]);
        pull(&hub, number, &[], &red);
    }
    let pr = format!("o/r#{changed}");
    during_status(&hub, &job, blocked, || {
        lead.pr(
            "pr.follow",
            &json!({ "pr": pr, "key": "alt", "thread": "none" }),
        )
        .unwrap();
    });

    // Check the transaction itself: neither a silent cursor nor a stale work target
    // is safe, even if delivery to that work session would happen to fail.
    let db = recovery::db(&hub);
    let lead_snapshot = |subject: &str| {
        db.query_row(
            "SELECT json_extract(fields, '$.ci_summary') IS NOT NULL FROM events \
             WHERE kind = 'pr.baseline' AND subject = ?1 AND body IS NULL \
             AND json_extract(fields, '$.lane') IS NULL \
             AND json_extract(fields, '$.run_id') IS NULL \
             AND json_extract(fields, '$.failure_ticket') IS NULL",
            [subject],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    assert!(lead_snapshot(&pr), "{pr} needs a private lead snapshot");
    let sha = head(changed);
    let notice = format!("CI already has 1 failed check(s) on {pr} at {sha}");
    let first = record(&hub, "m-1")["session_file"].clone();
    if changed == 1 {
        assert!(!lead_snapshot("o/r#2"), "unlinked PR stays quiet");
    } else {
        hub.until(WAIT, || {
            holds(&first, "CI already has 1 failed check(s) on o/r#1").then_some(())
        });
    }
    job.tick(&hub);
    let (_, transcript) = lead_received(&hub, &notice);
    assert_eq!(transcript.matches("CI already has").count(), 1);
    assert!(!holds(&first, &notice));
    assert!(!holds(&record(&hub, "alt")["session_file"], &notice));
    // Both configured baseline posts must arrive, without the private CI detail.
    hub.until(WAIT, || {
        (said_in(&fake, CH, "following o/r#") == 2).then_some(())
    });
    assert_eq!(said_in(&fake, CH, "CI already has"), 0);
    assert_eq!(events_of(&hub, "pr.baseline").len(), 2);
    assert_eq!(events_of(&hub, "pr.check_failed"), Vec::<Value>::new());
    hub.stop();
}

#[test]
fn unfollow_during_a_pr_read_discards_its_events_cursor_and_failure_state() {
    let (_fake, mut hub, job, mut lead) = model_pr();
    check_runs(
        &hub,
        &json!([{ "id": 1, "name": "Build", "conclusion": "failure" }]),
    );
    during_status(&hub, &job, 1, || {
        lead.pr("pr.unfollow", &json!({})).unwrap();
    });
    let db = recovery::db(&hub);
    let rows = || {
        db.query_row(
            "SELECT count(*) FROM job_memory WHERE job='prs' AND subject='o/r#1'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(rows(), 0);
    lead.pr("pr.follow", &json!({ "key": "m-1" })).unwrap();
    for broken in [false, true] {
        during_status(&hub, &job, 1, || {
            lead.pr("pr.unfollow", &json!({})).unwrap();
            lead.pr("pr.follow", &json!({ "key": "m-1", "thread": "none" }))
                .unwrap();
            if broken {
                hub.fixture("gh", &commit_file(1, "status"), Some("invalid JSON"));
            }
        });
        assert_eq!(rows(), 2, "only the new follow and link");
        let listed = hub.call("pr.list", json!({})).unwrap();
        assert_eq!(listed["prs"][0]["state"], "not read yet");
        assert_eq!(listed["prs"][0]["thread"], "none");
        assert!(!hub.events().iter().any(|e| e["subject"] == "o/r#1"));
    }
    hub.fixture("gh", &commit_file(1, "status"), Some(r#"{"statuses":[]}"#));
    job.tick(&hub);
    let file = record(&hub, "m-1")["session_file"].clone();
    hub.until(WAIT, || {
        holds(&file, "CI already has 1 failed check").then_some(())
    });
    assert_eq!(events_of(&hub, "pr.baseline").len(), 1);
    hub.stop();
}

#[test]
fn a_pr_read_in_progress_cannot_wake_a_reopened_run() {
    let (_fake, mut hub, job, _) = model_pr();
    job.tick(&hub);
    let previous = record(&hub, "m-1");
    comments(&hub, &["review for the previous run"]);
    check_runs(
        &hub,
        &json!([{ "id": 1, "name": "Build", "conclusion": "failure" }]),
    );
    during_status(&hub, &job, 1, || {
        lane(&hub, "stop", &json!({"key":"m-1", "reason":"pause"})).unwrap();
        lane(&hub, "reopen", &json!({"key":"m-1"})).unwrap();
    });
    let work = record(&hub, "m-1");
    assert_ne!(work["run_id"], previous["run_id"]);
    let run = previous["run_id"].as_str().unwrap();
    for words in ["review for the previous run", "check Build failure"] {
        let (_, transcript) = lead_received(&hub, words);
        let notice = transcript
            .lines()
            .find(|line| line.contains(words))
            .unwrap();
        assert!(notice.contains(&format!("Linked work: m-1, run_id: {run}")));
        assert!(!holds(&work["session_file"], words));
    }
    hub.stop();
}

#[test]
fn a_pr_failure_already_read_cannot_spend_a_replacement_choice() {
    let (_fake, mut hub, job, _) = model_pr();
    job.tick(&hub);
    let before = record(&hub, "m-1");
    arm_build(&hub, "fake/first:low");
    let failed = |id| json!([{ "id": id, "name": "Build", "conclusion": "failure" }]);
    check_runs(&hub, &failed(1));
    during_status(&hub, &job, 1, || arm_build(&hub, "fake/second:low"));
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
    let (_fake, mut hub, job, _) = model_pr();
    // A check run and a commit status can have the same numeric ID.
    check_runs(
        &hub,
        &json!([{ "id": 11, "name": "Build", "conclusion": "failure" }]),
    );
    let tick = |id, state: &str| {
        let status = json!({ "statuses": [{ "id": id, "context": "Build", "state": state }] });
        hub.fixture("gh", &commit_file(1, "status"), Some(&status.to_string()));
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
