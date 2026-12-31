//! The pull-request follower (WS-24, WS-25) through `gh api`: the first read records a starting
//! point; later reads report new feedback from someone else, newly failed checks on the current
//! head, a head change bringing someone else's commits (or none), merge, close and reopen. All reads
//! of one PR finish before its state changes; a failure leaves that PR untouched and warns once per
//! distinct reason. A merged PR is never fetched again. Used by `pr` jobs (PRs the owner follows)
//! and `github` jobs (the PRs they discover).

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Tick, pr_probe};
use crate::config::DISCORD_DESTINATION_PREFIX;
use crate::config::owner::{Own, Pr};
use crate::jobs::event::{Emit, EventKind, Severity, one_line};
use crate::lanes::record::Record;

const GH_TIMEOUT: Duration = Duration::from_secs(60);
const GH_CAP: u64 = 8 * 1024 * 1024;
const EXCERPT: usize = 160;
/// Memory condition of a followed PR (value: start time).
pub(crate) const FOLLOW: &str = "follow";
/// Memory condition of a followed PR linked to a work session (value: a [`Link`] as JSON), apart
/// from [`FOLLOW`], whose value earlier versions read as the start time.
pub(crate) const LINK: &str = "link";
/// Opt-in generation, scoped to one follow: `since:activation`.
pub(crate) const READY: &str = "notify_ready";

/// The thread of a link that posts in no thread.
pub(crate) const NO_THREAD: &str = "none";
const CURSOR: &str = "cursor";
const ERROR: &str = "error";
/// Failures in a row of one followed PR.
const FAILURES: &str = "failures";
/// State owned by one follow, not by the PR across separate follows.
pub(crate) const FOLLOW_STATE: [&str; 4] = [CURSOR, ERROR, FAILURES, READY];
/// Memory subject caching the authenticated `gh` login.
const OWN: &str = "_own";
/// Until when a failed change probe stays off (memory condition of [`OWN`]).
const PROBE_OFF: &str = "probe_off";
const FAILED_CHECKS: [&str; 6] = [
    "failure",
    "error",
    "timed_out",
    "cancelled",
    "action_required",
    "startup_failure",
];

pub(crate) fn ready_for_follow(ticket: &str, since: &str) -> bool {
    ticket
        .split_once(':')
        .is_some_and(|(start, activation)| start == since && !activation.is_empty())
}

pub(crate) fn ready_ticket<'a>(
    job: &super::Job,
    memory: &'a super::Memory,
    pr: &str,
) -> Option<&'a str> {
    // A reload can keep the follow but switch its job to GitHub discovery.
    if !matches!(job.work, crate::config::Work::Owner(super::Owner::Pr(_))) {
        return None;
    }
    let since = memory.get(pr, FOLLOW)?;
    memory
        .get(pr, READY)
        .filter(|ticket| ready_for_follow(ticket, since))
}

/// What the follower remembers of one PR.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cursor {
    pub(crate) state: String,
    pub(crate) head: String,
    pub(crate) commits: BTreeSet<String>,
    pub(crate) seen: BTreeSet<String>,
    pub(crate) checks: BTreeSet<String>,
    /// What the change probe saw just before the last full read ([`super::pr_probe`]); empty when
    /// it saw nothing usable, and in a cursor an earlier version wrote.
    #[serde(default)]
    pub(crate) print: String,
    /// When the pull request was last read in full.
    #[serde(default)]
    pub(crate) read_ms: i64,
    /// Last full read for this opt-in. Neither an older cursor nor a different
    /// activation can establish a transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) readiness: Option<Readiness>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Readiness {
    ticket: String,
    draft: Option<bool>,
}

impl Readiness {
    fn observed(ticket: &str, state: &str, pull: &Value) -> Self {
        let open = state == "open" && pull.get("state").and_then(Value::as_str) == Some("open");
        Self {
            ticket: ticket.to_string(),
            draft: pull.get("draft").and_then(Value::as_bool).filter(|_| open),
        }
    }

    fn became_ready(&self, previous: Option<&Self>) -> bool {
        self.draft == Some(false)
            && previous.is_some_and(|old| old.ticket == self.ticket && old.draft == Some(true))
    }
}

/// The work session a followed PR also reports to (WS req. 40).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Link {
    /// The work session's key.
    pub(crate) lane: String,
    /// `discord:<thread>` or [`NO_THREAD`]; absent: the work session's own thread, else its room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) thread: Option<String>,
    /// The start of the follow that made it. A link an earlier version left after its unfollow
    /// does not apply to a later follow.
    pub(crate) since: String,
}

impl Link {
    pub(crate) fn for_pr(memory: &super::Memory, pr: &str) -> Option<Self> {
        Self::for_follow(memory.get(pr, LINK), memory.get(pr, FOLLOW)?)
    }

    fn for_follow(value: Option<&str>, since: &str) -> Option<Self> {
        let link: Self = serde_json::from_str(value?).ok()?;
        (since == link.since).then_some(link)
    }
}

/// Finalize an explicit follow's routing with the link in the writer's transaction.
pub(crate) fn route(
    event: &mut crate::store::NewEvent,
    since: &str,
    original: Option<&str>,
    current: Option<&str>,
    destinations: usize,
) {
    // Only a link belonging to this follow, at either end of the tick, merits a snapshot.
    let unlinked = event.kind == EventKind::PrBaseline.name()
        && Link::for_follow(original, since).is_none()
        && Link::for_follow(current, since).is_none();
    let relinked = original != current;
    if relinked {
        // Keep only the job's own destinations (build appends the thread after them).
        event.destinations.truncate(destinations);
    }
    if event.kind == EventKind::PrReadyForReview.name() {
        // Ask the lead to notify the owner only if no direct delivery survives.
        event.urgent = event.destinations.is_empty();
    }
    if !relinked && !unlinked {
        return;
    }
    // No run can claim a read across a relink.
    event.fields = event.fields.take().and_then(|json| {
        let mut fields: serde_json::Map<String, Value> = serde_json::from_str(&json).ok()?;
        for name in ["lane", "run_id", "thread", "failure_ticket"] {
            fields.remove(name);
        }
        if unlinked {
            fields.remove("ci_summary");
        }
        Some(Value::Object(fields).to_string())
    });
}

/// How one pull request is visited this tick.
pub(super) struct Visit<'a> {
    /// Emit the non-urgent starting-point event on its first read.
    pub(super) announce: bool,
    /// This tick's list shows it closed.
    pub(super) listed_closed: bool,
    /// What the change probe saw of it this tick, if anything.
    pub(super) print: Option<&'a str>,
}

/// `owner/name#N` for a PR reference or a GitHub PR URL (WS req. 40); owner and name lower case.
pub(crate) fn parse_ref(text: &str) -> Option<String> {
    const PREFIX: &str = "https://github.com/";
    let text = text.trim();
    if text.contains(char::is_whitespace) || text.contains(crate::jobs::event::blanked) {
        return None;
    }
    let (repo, number) = if let Some((_, rest)) = text
        .split_at_checked(PREFIX.len())
        .filter(|(prefix, _)| prefix.eq_ignore_ascii_case(PREFIX))
    {
        let rest = rest
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/');
        let mut parts = rest.split('/');
        let (owner, name, kind, n) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let valid_tail = match parts.next() {
            None => true,
            Some("files" | "checks" | "changes" | "conflicts") => parts.next().is_none(),
            Some("commits") => match parts.next() {
                None => true,
                Some(sha) => {
                    (7..=40).contains(&sha.len())
                        && sha.bytes().all(|b| b.is_ascii_hexdigit())
                        && parts.next().is_none()
                }
            },
            Some(_) => false,
        };
        if kind != "pull" || !valid_tail {
            return None;
        }
        (format!("{owner}/{name}"), n)
    } else {
        let (repo, n) = text.split_once('#')?;
        (repo.to_string(), n)
    };
    if !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = number.parse().ok().filter(|n| *n > 0)?;
    let (owner, name) = repo.split_once('/')?;
    let ok = |p: &str| {
        !matches!(p, "" | "." | "..")
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    (ok(owner) && ok(name)).then(|| format!("{}#{n}", repo.to_ascii_lowercase()))
}

/// GitHub text is untrusted: one line, no control or direction characters, cut.
fn clean(text: &str) -> String {
    one_line(text.trim(), EXCERPT)
}

/// Discovery and feedback show only HTTPS links without spaces or invisible controls.
pub(super) fn link(url: Option<&str>) -> &str {
    url.map(str::trim)
        .filter(|u| {
            u.starts_with("https://")
                && !u.contains(char::is_whitespace)
                && !u.contains(crate::jobs::event::blanked)
        })
        .unwrap_or("-")
}

pub(super) struct Gh<'t, 'a> {
    pub(super) t: &'t Tick<'a>,
    pub(super) program: &'t str,
}

impl Gh<'_, '_> {
    /// Runs `gh` with arguments and returns its stdout as JSON.
    pub(super) async fn json(&self, args: &[&str]) -> Result<Value, String> {
        let mut line = vec![self.program.to_string()];
        line.extend(args.iter().map(|a| (*a).to_string()));
        let done = self
            .t
            .command(&line, None, &super::GH_ENV, GH_TIMEOUT, GH_CAP)
            .await?;
        super::gh_answer(args, &done)
    }

    async fn api(&self, path: &str) -> Result<Value, String> {
        self.json(&super::gh_api(path)).await
    }

    /// Every row of a list endpoint (WS req. 46); `key` names the array inside an object answer.
    async fn list(&self, path: &str, key: Option<&str>) -> Result<Vec<Value>, String> {
        let read = |page: String| async move { self.api(&page).await };
        Ok(super::gh_list(path, key, None, read).await?.0)
    }
}

/// Own identity: configured login, else the authenticated user, read once and kept.
pub(super) async fn own_login(t: &mut Tick<'_>, gh: &str, own: &Own) -> Result<String, String> {
    if let Some(login) = &own.login {
        return Ok(login.to_ascii_lowercase());
    }
    if let Some(login) = t.memory.get(OWN, "login") {
        return Ok(login.to_string());
    }
    let user = Gh { t, program: gh }.api("/user").await?;
    let login = user
        .get("login")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .ok_or("the authenticated gh user has no login; set login in the job")?;
    t.memory.transition(OWN, "login", &login);
    Ok(login)
}

fn login_of(v: &Value) -> String {
    v.get("user")
        .or_else(|| v.get("author"))
        .and_then(|u| u.get("login"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

struct Who<'a> {
    login: &'a str,
    own: &'a Own,
}

impl Who<'_> {
    fn is_own(&self, login: &str) -> bool {
        login == self.login || self.own.bots.iter().any(|b| b.eq_ignore_ascii_case(login))
    }

    fn commit_is_own(&self, c: &Value) -> bool {
        let email = c
            .pointer("/commit/author/email")
            .and_then(Value::as_str)
            .unwrap_or_default();
        self.is_own(&login_of(c))
            || self
                .own
                .emails
                .iter()
                .any(|e| e.eq_ignore_ascii_case(email))
    }
}

/// One PR's answers, all read before anything changes.
struct Read {
    pull: Value,
    head: String,
    issue_comments: Vec<Value>,
    review_comments: Vec<Value>,
    reviews: Vec<Value>,
    check_runs: Vec<Value>,
    statuses: Vec<Value>,
    commits: Option<Vec<Value>>,
}

fn state_of(pull: &Value) -> &'static str {
    if pull.get("merged").and_then(Value::as_bool) == Some(true)
        || pull.get("merged_at").is_some_and(|v| !v.is_null())
    {
        "merged"
    } else if pull.get("state").and_then(Value::as_str) == Some("closed") {
        "closed"
    } else {
        "open"
    }
}

async fn read(
    gh: &Gh<'_, '_>,
    pr: &str,
    cursor: Option<&Cursor>,
    pull: Value,
) -> Result<Read, String> {
    let (repo, n) = pr.split_once('#').ok_or("bad PR reference")?;
    let head = pull
        .pointer("/head/sha")
        .and_then(Value::as_str)
        .ok_or("the PR has no head")?
        .to_string();
    let base = format!("/repos/{repo}");
    let moved = cursor.is_none_or(|c| c.head != head);
    Ok(Read {
        issue_comments: gh
            .list(&format!("{base}/issues/{n}/comments"), None)
            .await?,
        review_comments: gh.list(&format!("{base}/pulls/{n}/comments"), None).await?,
        reviews: gh.list(&format!("{base}/pulls/{n}/reviews"), None).await?,
        check_runs: gh
            .list(
                &format!("{base}/commits/{head}/check-runs"),
                Some("check_runs"),
            )
            .await?,
        statuses: gh
            .api(&format!("{base}/commits/{head}/status"))
            .await?
            .get_mut("statuses")
            .and_then(Value::as_array_mut)
            .map_or_default(std::mem::take),
        commits: if moved {
            Some(gh.list(&format!("{base}/pulls/{n}/commits"), None).await?)
        } else {
            None
        },
        head,
        pull,
    })
}

fn id_of(v: &Value) -> String {
    v.get("id").map_or_else(String::new, ToString::to_string)
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Feedback keys with their event: issue comments, review comments, and reviews except drafts and
/// empty plain-comment reviews; a review whose state changes is new.
fn feedback(r: &Read) -> Vec<(String, String, Value)> {
    let mut out = Vec::new();
    for c in &r.issue_comments {
        out.push((format!("ic:{}", id_of(c)), "comment".to_string(), c.clone()));
    }
    for c in &r.review_comments {
        out.push((
            format!("rc:{}", id_of(c)),
            "review comment".to_string(),
            c.clone(),
        ));
    }
    for v in &r.reviews {
        let state = v.get("state").and_then(Value::as_str).unwrap_or_default();
        let body = v.get("body").and_then(Value::as_str).unwrap_or_default();
        if state == "PENDING" || (state == "COMMENTED" && body.trim().is_empty()) {
            continue;
        }
        let what = format!("review: {}", state.to_ascii_lowercase().replace('_', " "));
        out.push((format!("rv:{}:{state}", id_of(v)), what, v.clone()));
    }
    out
}

struct FailedCheck<'a> {
    name: Option<&'a str>,
    fallback: &'static str,
    conclusion: &'a str,
}

impl FailedCheck<'_> {
    fn event(&self, pr: &str, head: &str, lane: Option<&Record>) -> Emit {
        let mut event = Emit::new(EventKind::PrCheckFailed, Severity::Warning, true, pr)
            .with("pr", pr)
            .with("check", clean(self.name.unwrap_or(self.fallback)))
            .with("conclusion", self.conclusion)
            .with("head", short(head));
        // Match GitHub's original name, never the shortened notification or its fallback.
        if matches!(self.conclusion, "failure" | "error" | "startup_failure")
            && let Some(rec) = lane
            && let Some(ticket) = rec.failure_ticket(Some(self.name.unwrap_or_default()))
        {
            event.values.push(("failure_ticket", ticket.to_string()));
        }
        event
    }
}

/// Remember every failure, returning only those this cursor has not seen.
fn failed_checks<'a>(
    runs: &'a [Value],
    statuses: &'a [Value],
    head: &str,
    seen: &mut BTreeSet<String>,
) -> Vec<FailedCheck<'a>> {
    let mut out = Vec::new();
    for c in runs {
        let conclusion = c
            .get("conclusion")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if FAILED_CHECKS.contains(&conclusion) && seen.insert(format!("cr:{}", id_of(c))) {
            out.push(FailedCheck {
                name: c.get("name").and_then(Value::as_str),
                fallback: "check",
                conclusion,
            });
        }
    }
    // Older cursors and statuses without an ID identify a context on a head.
    // Retire that marker on recovery, or silently replace it with the current
    // failure's ID. A later post to the same context has its own ID.
    let legacy = !statuses.is_empty() && seen.iter().any(|key| key.starts_with("st:"));
    for s in statuses {
        let state = s.get("state").and_then(Value::as_str).unwrap_or_default();
        let context = s.get("context").and_then(Value::as_str);
        let old_key = || format!("st:{}:{head}", context.unwrap_or("status"));
        if !matches!(state, "failure" | "error") {
            if legacy {
                seen.remove(&old_key());
            }
            continue;
        }
        let fresh = match s.get("id").and_then(Value::as_u64) {
            Some(id) => {
                let migrated = legacy && seen.remove(&old_key());
                seen.insert(format!("cs:{id}")) && !migrated
            }
            None => seen.insert(old_key()),
        };
        if fresh {
            out.push(FailedCheck {
                name: context,
                fallback: "status",
                conclusion: state,
            });
        }
    }
    out
}

fn cursor_of(t: &Tick<'_>, pr: &str) -> Option<Cursor> {
    t.memory
        .get(pr, CURSOR)
        .and_then(|v| serde_json::from_str(v).ok())
}

/// Reads one PR in full and reports what is new.
pub(super) async fn follow_one(
    t: &mut Tick<'_>,
    gh: &str,
    who_login: &str,
    own: &Own,
    pr: &str,
    visit: &Visit<'_>,
) -> Result<(), String> {
    let mut cursor = cursor_of(t, pr);
    if cursor
        .as_ref()
        .is_some_and(|c| c.state == "merged" || (visit.listed_closed && c.state == "closed"))
    {
        return Ok(());
    }
    let (repo, number) = pr.split_once('#').ok_or("bad PR reference")?;
    // Bind the run before the first request. A parked lane can reopen under
    // the same key while GitHub is still answering.
    let before = linked_lane(t, pr).await.map(|(_, rec)| rec);
    let client = Gh { t, program: gh };
    let pull = client.api(&format!("/repos/{repo}/pulls/{number}")).await?;
    let state = state_of(&pull);
    if let Some(c) = &cursor
        && c.state == "closed"
        && state == "closed"
    {
        return Ok(());
    }
    let got = read(&client, pr, cursor.as_ref(), pull).await?;
    let head = got.head.as_str();
    let who = Who {
        login: who_login,
        own,
    };
    let mut next = Cursor {
        state: state.to_string(),
        head: head.into(),
        commits: cursor
            .as_ref()
            .map_or_else(Default::default, |c| c.commits.clone()),
        seen: BTreeSet::new(),
        checks: cursor
            .as_mut()
            .map_or_else(Default::default, |c| std::mem::take(&mut c.checks)),
        print: visit.print.unwrap_or_default().to_string(),
        read_ms: t.now,
        readiness: ready_ticket(t.job, &t.memory, pr)
            .map(|ticket| Readiness::observed(ticket, state, &got.pull)),
    };
    let mut emits = Vec::new();
    let feedback = feedback(&got);
    let failed = failed_checks(&got.check_runs, &got.statuses, head, &mut next.checks);
    if let Some(commits) = &got.commits {
        next.commits = commits
            .iter()
            .filter_map(|c| c.get("sha").and_then(Value::as_str).map(str::to_string))
            .collect();
    }
    if let Some(c) = &cursor {
        emits.extend(news(pr, c, &who, &feedback));
        if next
            .readiness
            .as_ref()
            .is_some_and(|r| r.became_ready(c.readiness.as_ref()))
        {
            emits.push(ready_notice(pr, repo, number, &got.check_runs));
        }
        let push = got
            .commits
            .as_deref()
            .and_then(|commits| pushed(pr, c, commits, &who, head, &next.commits));
        let change = moved(pr, &c.state, state, &got);
        if !emits.is_empty() || !failed.is_empty() || push.is_some() || change.is_some() {
            // Route using the still-open link, but match against the selection
            // from before the read. Delivery compares its ticket under the lane turn.
            let linked = linked_lane(t, pr).await;
            let lane = linked.as_ref().and(before.as_ref());
            emits.extend(failed.iter().map(|check| check.event(pr, head, lane)));
            emits.extend(push);
            emits.extend(change);
            if let Some((link, rec)) = linked {
                tell_lane(&mut emits, &link, &rec, lane);
            }
        }
    } else if visit.announce {
        let mut baseline = starting_point(pr, state, &got, failed.len());
        if let Some((link, rec)) = linked_lane(t, pr).await {
            tell_lane(
                std::slice::from_mut(&mut baseline),
                &link,
                &rec,
                before.as_ref(),
            );
        }
        emits.push(baseline);
    }
    next.seen = feedback.into_iter().map(|(k, _, _)| k).collect();
    let value = serde_json::to_string(&next).map_err(|e| e.to_string())?;
    t.memory.transition(pr, CURSOR, &value);
    t.memory.clear(pr, ERROR);
    t.emits.extend(emits);
    Ok(())
}

fn starting_point(pr: &str, state: &str, got: &Read, failures: usize) -> Emit {
    let title = got
        .pull
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut baseline = Emit::new(EventKind::PrBaseline, Severity::Info, false, pr)
        .with("pr", pr)
        .with("title", clean(title))
        .with("state", state);
    // The first link may still arrive before commit. Keep the candidate
    // private: the event body would also go to the job's destinations.
    if state == "open" && failures != 0 {
        let summary = format!(
            "CI already has {failures} failed check(s) on {pr} at {}. Verify the current head.",
            clean(&got.head)
        );
        baseline.values.push(("ci_summary", summary));
    }
    baseline
}

fn ready_notice(pr: &str, repo: &str, number: &str, checks: &[Value]) -> Emit {
    let ci = if checks
        .iter()
        .any(|run| run.get("status").and_then(Value::as_str) == Some("in_progress"))
    {
        " Checks are still running."
    } else {
        ""
    };
    Emit::new(EventKind::PrReadyForReview, Severity::Attention, true, pr)
        .with("pr", pr)
        .with("ci", ci)
        .with("url", format!("https://github.com/{repo}/pull/{number}"))
}

/// Feedback by others that the cursor has not seen.
fn news(
    pr: &str,
    before: &Cursor,
    who: &Who<'_>,
    feedback: &[(String, String, Value)],
) -> Vec<Emit> {
    let mut emits = Vec::new();
    for (key, what, item) in feedback {
        let author = login_of(item);
        if before.seen.contains(key) || who.is_own(&author) {
            continue;
        }
        let body = item.get("body").and_then(Value::as_str).unwrap_or_default();
        emits.push(
            Emit::new(EventKind::PrFeedback, Severity::Attention, true, pr)
                .with("pr", pr)
                .with("author", clean(&author))
                .with("what", what)
                .with("excerpt", clean(body))
                .with("url", link(item.get("html_url").and_then(Value::as_str))),
        );
    }
    emits
}

/// The event for a head that moved: new commits by others, or a push that added nothing known.
fn pushed(
    pr: &str,
    before: &Cursor,
    commits: &[Value],
    who: &Who<'_>,
    head: &str,
    now_commits: &BTreeSet<String>,
) -> Option<Emit> {
    let new: Vec<&Value> = commits
        .iter()
        .filter(|x| {
            x.get("sha")
                .and_then(Value::as_str)
                .is_some_and(|s| !before.commits.contains(s))
        })
        .collect();
    let rewritten = !now_commits.contains(&before.head);
    let foreign: BTreeSet<String> = new
        .iter()
        .filter(|x| !who.commit_is_own(x))
        .map(|x| {
            let login = login_of(x);
            if login.is_empty() {
                "unknown".to_string()
            } else {
                clean(&login)
            }
        })
        .collect();
    if !new.is_empty() && foreign.is_empty() {
        return None;
    }
    let authors: Vec<String> = foreign.into_iter().collect();
    Some(
        Emit::new(EventKind::PrPushed, Severity::Attention, true, pr)
            .with("pr", pr)
            .with(
                "authors",
                if authors.is_empty() {
                    "nobody".into()
                } else {
                    authors.join(", ")
                },
            )
            .with("count", new.len())
            .with("old", short(&before.head))
            .with("new", short(head))
            .with("rewritten", if rewritten { "yes" } else { "no" }),
    )
}

/// The event for a state change: merged, closed or reopened.
fn moved(pr: &str, before: &str, state: &str, got: &Read) -> Option<Emit> {
    match (before, state) {
        (s, "merged") if s != "merged" => {
            let commit = got
                .pull
                .get("merge_commit_sha")
                .and_then(Value::as_str)
                .map_or_else(|| "-".to_string(), short);
            Some(
                Emit::new(EventKind::PrMerged, Severity::Attention, true, pr)
                    .with("pr", pr)
                    .with("commit", commit),
            )
        }
        ("open", "closed") => {
            Some(Emit::new(EventKind::PrClosed, Severity::Attention, true, pr).with("pr", pr))
        }
        ("closed", "open") => {
            Some(Emit::new(EventKind::PrReopened, Severity::Attention, true, pr).with("pr", pr))
        }
        _ => None,
    }
}

/// Follows every PR this job follows; a PR that fails warns once per reason (a transient failure
/// only from the second in a row) and stays as it was.
pub(super) async fn follow_all(
    t: &mut Tick<'_>,
    gh: &str,
    own: &Own,
    announce: bool,
    listed_closed: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let followed = t.memory.with_condition(FOLLOW);
    if followed.is_empty() {
        return Ok(());
    }
    let login = own_login(t, gh, own).await?;
    let prints = probe(t, gh, &followed).await;
    for (pr, _) in followed {
        let print = prints.get(&pr);
        // A pull request whose last read failed is read again whatever the probe says.
        if t.memory.get(&pr, FAILURES).is_none()
            && cursor_of(t, &pr).is_some_and(|c| {
                pr_probe::unchanged(&c, print, t.now)
                    && (!announce
                        || ready_ticket(t.job, &t.memory, &pr)
                            == c.readiness.as_ref().map(|r| r.ticket.as_str()))
            })
        {
            continue;
        }
        let visit = Visit {
            announce,
            listed_closed: listed_closed(&pr),
            print: print.map(String::as_str),
        };
        let Err(reason) = follow_one(t, gh, &login, own, &pr, &visit).await else {
            t.memory.clear(&pr, FAILURES);
            continue;
        };
        let failures = t
            .memory
            .get(&pr, FAILURES)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
            + 1;
        t.memory.transition(&pr, FAILURES, &failures.to_string());
        if super::reported(failures, &reason) && t.memory.transition(&pr, ERROR, &reason) {
            let name = t.job.name.clone();
            t.emit(
                Emit::new(EventKind::TickFailed, Severity::Warning, false, &pr)
                    .with("job", name)
                    .with("reason", format!("{pr}: {reason}")),
            );
        }
    }
    Ok(())
}

async fn linked_lane(t: &Tick<'_>, pr: &str) -> Option<(Link, Record)> {
    let link = Link::for_pr(&t.memory, pr)?;
    // A follow can be removed or relinked while the tick holds its memory snapshot.
    let (job, subject, dry) = (t.job.name.clone(), pr.to_string(), t.dry);
    let key = link.lane.clone();
    let current = t
        .ctx
        .store
        .read(move |r| {
            Ok((
                r.lane(&key)?,
                r.memory_value(&job, &subject, LINK, dry)?,
                r.memory_value(&job, &subject, FOLLOW, dry)?,
            ))
        })
        .await;
    let rec = match current {
        Ok((Some(row), active, Some(since)))
            if active.as_deref() == t.memory.get(pr, LINK) && since == link.since =>
        {
            serde_json::from_str::<Record>(&row.record).ok()
        }
        Ok(_) => return None,
        Err(e) => {
            crate::log::warn(
                "work session of a followed PR not read; its events go to the job's destinations only",
                &[("pr", &pr), ("lane", &link.lane), ("error", &e)],
            );
            return None;
        }
    };
    Some((link, rec.filter(Record::open)?))
}

/// Urgent events also go to the thread the follow named, else the session's own thread,
/// else the room it started from, as its alerts do ([`Record::room`]).
fn tell_lane(emits: &mut [Emit], link: &Link, rec: &Record, before: Option<&Record>) {
    let (thread, room) = match link.thread.as_deref() {
        Some(NO_THREAD) => (None, None),
        Some(given) => (Some(given), given.strip_prefix("discord:")),
        None => (rec.thread.as_deref(), rec.room()),
    };
    for emit in emits {
        emit.values.push(("lane", link.lane.clone()));
        if let Some(before) = before {
            emit.values.push(("run_id", before.run_id.clone()));
        }
        if let Some(thread) = thread {
            emit.values.push(("thread", thread.to_string()));
        }
        if let Some(room) = room.filter(|_| emit.urgent) {
            emit.also
                .push(format!("{DISCORD_DESTINATION_PREFIX}{room}"));
        }
    }
}

/// What the change probe sees of the pull requests a full read is due for: those never read and
/// the open ones. Nothing while an earlier failure of the probe keeps it off, or when it fails
/// now: every pull request is then read in full, as without a probe.
async fn probe(
    t: &mut Tick<'_>,
    gh: &str,
    followed: &[(String, String)],
) -> HashMap<String, String> {
    let off = t
        .memory
        .get(OWN, PROBE_OFF)
        .and_then(|until| until.parse::<i64>().ok())
        .is_some_and(|until| (1..=pr_probe::RETRY_MS).contains(&(until - t.now)));
    let due: Vec<String> = followed
        .iter()
        .map(|(pr, _)| pr)
        .filter(|pr| cursor_of(t, pr).is_none_or(|c| c.state == "open"))
        .cloned()
        .collect();
    if off || due.is_empty() {
        return HashMap::new();
    }
    let read = pr_probe::read(&Gh { t, program: gh }, &due).await;
    if let Ok(prints) = read {
        t.memory.clear(OWN, PROBE_OFF);
        prints
    } else {
        let until = t.now.saturating_add(pr_probe::RETRY_MS).to_string();
        t.memory.transition(OWN, PROBE_OFF, &until);
        HashMap::new()
    }
}

pub(super) async fn tick(t: &mut Tick<'_>, p: &Pr) -> Result<(), String> {
    follow_all(t, &p.gh, &p.own, true, |_| false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_needs_two_known_open_observations_in_the_same_subscription() {
        let observed =
            |ticket: &str, pull: Value| Readiness::observed(ticket, state_of(&pull), &pull);
        let draft = observed("1:2", serde_json::json!({"state": "open", "draft": true}));
        let ready = observed("1:2", serde_json::json!({"state": "open", "draft": false}));
        assert!(ready.became_ready(Some(&draft)));
        assert!(!ready.became_ready(None));
        assert!(!ready.became_ready(Some(&ready)));
        assert!(!draft.became_ready(Some(&ready)));
        assert!(!ready.became_ready(Some(&observed(
            "1:3",
            serde_json::json!({"state": "open", "draft": true})
        ))));
        for pull in [
            serde_json::json!({"state": "closed", "draft": false}),
            serde_json::json!({"state": "open", "merged": true, "draft": false}),
            serde_json::json!({"draft": false}),
            serde_json::json!({"state": "open", "draft": "false"}),
        ] {
            assert!(!observed("1:2", pull).became_ready(Some(&draft)));
        }
    }

    #[test]
    fn status_upgrade_does_not_replay_or_hide_the_next_post() {
        let mut seen = BTreeSet::from(["st:ci:linux:abc".to_string(), "st:lint:abc".to_string()]);
        let mut fresh = |context: &str, id: u64, state: &str| {
            let status = serde_json::json!({"context": context, "id": id, "state": state});
            !failed_checks(&[], &[status], "abc", &mut seen).is_empty()
        };
        assert!(!fresh("ci:linux", 42, "failure"));
        assert!(!fresh("ci:linux", 42, "failure"));
        assert!(fresh("ci:linux", 43, "failure"));
        assert!(!fresh("ci:linux", 43, "failure"));
        assert!(!fresh("lint", 44, "success"));
        assert!(fresh("lint", 45, "error"));
    }

    #[test]
    fn references_and_urls() {
        assert_eq!(parse_ref("Me/Tool#12").as_deref(), Some("me/tool#12"));
        assert_eq!(
            parse_ref("https://github.com/Me/Tool/pull/7").as_deref(),
            Some("me/tool#7")
        );
        for url in [
            "https://github.com/Me/Tool/pull/7/files",
            "https://github.com/Me/Tool/pull/7/commits",
            "https://github.com/Me/Tool/pull/7/commits/a1b2c3d",
            "https://github.com/Me/Tool/pull/7/checks",
            "https://github.com/Me/Tool/pull/7/changes",
            "https://github.com/Me/Tool/pull/7/conflicts",
            "https://github.com/Me/Tool/pull/7#discussion_r99",
            "https://github.com/Me/Tool/pull/7/files?diff=split#r1",
            "https://GitHub.com/Me/Tool/pull/7/",
        ] {
            assert_eq!(parse_ref(url).as_deref(), Some("me/tool#7"), "{url}");
        }
        assert_eq!(parse_ref("https://github.com/Me/Tool/issues/7"), None);
        for bad in [
            "tool#1",
            "me/tool#0",
            "me/tool#x",
            "me/to ol#1",
            "a/b/c#1",
            "https://github.com/Me/Tool/pull/7/unknown",
            "https://github.com/Me/Tool/pull/7/files/extra",
            "https://github.com/Me/Tool/pull/7/commits/not-hex",
            "https://github.com/Me/Tool/pull/7/commits/abc",
        ] {
            assert_eq!(parse_ref(bad), None, "{bad}");
        }
        assert_eq!(link(Some("https://x/y")), "https://x/y");
        assert_eq!(link(Some("http://x")), "-");
        assert_eq!(link(Some("https://x y")), "-");
    }
}
