//! The OMP follow script (`scripts/omp-follow.sh`, DESIGN 10.5) with `--dry-run` against the fake
//! `gh`: which ci runs raise TESTED and which open an issue, nothing for a release at or below
//! TESTED or for a run that is not a nightly or dispatch on main, and an open pull request or issue
//! for the same release updated instead of duplicated. Nothing contacts GitHub or changes a file.

#![cfg(unix)] // The follow workflow itself runs on Ubuntu.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};
use support::TempRoot;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const RUN_URL: &str = "https://github.com/o/r/actions/runs/7";
const ALL: [&str; 5] = [
    "linux-x64",
    "linux-arm64",
    "darwin-arm64",
    "darwin-x64",
    "windows-x64",
];

/// A failed contract job's log as GitHub serves it: a byte-order mark, timestamps, CRLF.
const FAILED_LOG: &str = "\u{feff}2026-11-30T03:20:00.0000000Z ##[group]Run cargo test --locked --release --no-fail-fast --test 'contract*' -- --nocapture\r
2026-11-30T03:21:00.0000000Z      Running tests/contract.rs (target/release/deps/contract-1)\r
2026-11-30T03:21:01.0000000Z test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.14s\r
2026-11-30T03:21:02.0000000Z      Running tests/contract_hosted_optional.rs (target/release/deps/contract_hosted_optional-2)\r
2026-11-30T03:21:03.0000000Z thread 'public_stock_catalog_has_no_unclassified_optional_name' (57317) panicked at tests/contract_hosted_optional.rs:211:5:\r
2026-11-30T03:21:03.1000000Z Surface { purpose: Coding, tools: {\"ask\", \"new_tool\"} }\r
2026-11-30T03:21:03.2000000Z note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\r
2026-11-30T03:21:03.3000000Z test public_stock_catalog_has_no_unclassified_optional_name ... FAILED\r
2026-11-30T03:21:04.0000000Z     indented output of a passing test\r
2026-11-30T03:21:05.0000000Z failures:\r
2026-11-30T03:21:05.0000000Z \r
2026-11-30T03:21:05.0000000Z failures:\r
2026-11-30T03:21:05.0000000Z     public_stock_catalog_has_no_unclassified_optional_name\r
2026-11-30T03:21:05.0000000Z \r
2026-11-30T03:21:05.0000000Z test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 25.07s\r
2026-11-30T03:21:05.0000000Z error: test failed, to rerun pass `--test contract_hosted_optional`\r
2026-11-30T03:21:06.0000000Z      Running tests/contract_session.rs (target/release/deps/contract_session-3)\r
2026-11-30T03:21:07.0000000Z test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 28.54s\r
2026-11-30T03:21:08.0000000Z ##[error]Process completed with exit code 101.\r
";

/// TESTED as `X.Y.Z`, read from the source line the script reads.
fn tested() -> String {
    let text = std::fs::read_to_string(format!("{ROOT}/src/omp/mod.rs")).unwrap();
    let line = text
        .lines()
        .find(|l| l.starts_with("pub(crate) const TESTED: Version = Version("))
        .unwrap();
    line.trim_start_matches("pub(crate) const TESTED: Version = Version(")
        .trim_end_matches(");")
        .replace(", ", ".")
}

/// The fake `gh` in a temporary folder, with its answers for the repository `o/r` and ci run 7.
struct Fake {
    root: TempRoot,
}

impl Fake {
    fn new() -> Self {
        let root = TempRoot::new("ompf");
        let gh = root.join("gh");
        std::fs::copy(format!("{ROOT}/tests/support/fake-gh"), &gh).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(root.join("gh-data")).unwrap();
        std::fs::write(root.join("gh-data/calls.log"), "").unwrap();
        Self { root }
    }

    /// The answer to `gh api <path>`.
    fn answer(&self, path: &str, body: &str) {
        let file = format!("{}.json", path.replace('/', "_"));
        std::fs::write(self.root.join("gh-data").join(file), body).unwrap();
    }

    /// Ci run 7 of `event` on `branch`, whose `targets` job resolved `tag` as the latest OMP: one
    /// `contract against latest OMP` job per (target, conclusion), each `contract against OMP` job
    /// of the five targets with `minimum`.
    fn ci_run(&self, event: &str, branch: &str, tag: &str, latest: &[(&str, &str)], minimum: &str) {
        self.answer(
            "repos/o/r/actions/runs/7",
            &json!({
                "event": event, "head_branch": branch, "html_url": RUN_URL,
                "head_sha": "0123456789abcdef0123", "head_repository": { "full_name": "o/r" }
            })
            .to_string(),
        );
        let mut jobs = vec![json!({
            "id": 1, "name": "targets", "conclusion": "success",
            "html_url": format!("{RUN_URL}/job/1"), "steps": []
        })];
        for (n, (target, conclusion)) in (100..).zip(latest) {
            let failed = *conclusion == "failure";
            jobs.push(json!({
                "id": n, "name": format!("contract against latest OMP ({target})"),
                "conclusion": conclusion, "html_url": format!("{RUN_URL}/job/{n}"),
                "steps": [
                    { "name": "Install stock OMP, checked against SHA256SUMS.txt", "conclusion": "success" },
                    { "name": "Contract tests", "conclusion": if failed { "failure" } else { "success" } }
                ]
            }));
            if failed {
                self.answer(&format!("repos/o/r/actions/jobs/{n}/logs"), FAILED_LOG);
            }
        }
        for (n, target) in (200..).zip(ALL) {
            if minimum == "missing" {
                break;
            }
            jobs.push(json!({
                "id": n, "name": format!("contract against OMP ({target})"),
                "conclusion": minimum, "html_url": format!("{RUN_URL}/job/{n}"), "steps": []
            }));
        }
        self.answer(
            "repos/o/r/actions/runs/7/jobs",
            &json!({ "total_count": jobs.len(), "jobs": jobs }).to_string(),
        );
        self.answer(
            "repos/o/r/actions/jobs/1/logs",
            &format!(
                "\u{feff}2026-11-30T03:17:01.0000000Z ##[group]Run set -euo pipefail\r\n\
                 2026-11-30T03:17:01.0000000Z echo \"OMP latest release: $latest\"\r\n\
                 2026-11-30T03:17:02.0000000Z OMP latest release: {tag}\r\n"
            ),
        );
    }

    /// The open issues and pull requests (GitHub lists both as issues).
    fn issues(&self, items: &Value) {
        self.answer("repos/o/r/issues", &items.to_string());
    }

    /// The pull requests from the branch omp/tested.
    fn pulls(&self, items: &Value) {
        self.answer("repos/o/r/pulls", &items.to_string());
    }

    /// Runs the script with `--dry-run`: exit success, stdout, stderr.
    fn script(&self, args: &[&str]) -> (bool, String, String) {
        let path = format!("{}:{}", self.root.display(), std::env::var("PATH").unwrap());
        let out = Command::new("sh")
            .arg(format!("{ROOT}/scripts/omp-follow.sh"))
            .arg("--dry-run")
            .args(args)
            .env("PATH", path)
            .env("GITHUB_REPOSITORY", "o/r")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    /// `decide 7`: the action, the version and the body.
    fn decide(&self) -> (String, String, String) {
        let (ok, out, err) = self.script(&["decide", "7"]);
        assert!(ok, "{out}{err}");
        let field = |key: &str| {
            out.lines()
                .find_map(|l| l.strip_prefix(&format!("{key}=")))
                .unwrap_or_default()
                .to_string()
        };
        let body = out.split_once("body<<").map_or_default(|(_, rest)| {
            let (delimiter, rest) = rest.split_once('\n').unwrap();
            let (body, after) = rest.rsplit_once(&format!("{delimiter}\n")).unwrap();
            assert!(after.is_empty(), "{out}");
            body.to_string()
        });
        (field("action"), field("version"), body)
    }

    /// Writes `text` as a body file and returns its path.
    fn body(&self, text: &str) -> PathBuf {
        let path = self.root.join("body.md");
        std::fs::write(&path, text).unwrap();
        path
    }

    /// `bump` or `report` of `version` with a short body: exit success and stdout.
    fn act(&self, verb: &str, version: &str) -> (bool, String) {
        let body = self.body("The evidence.\n");
        let (ok, out, err) = self.script(&[verb, version, body.to_str().unwrap()]);
        (ok, format!("{out}{err}"))
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.root.join("gh-data/calls.log")).unwrap()
    }
}

fn passing(conclusion: &str) -> Vec<(&'static str, &str)> {
    ALL.iter().map(|t| (*t, conclusion)).collect()
}

#[test]
fn a_newer_release_passing_on_every_target_raises_tested() {
    let fake = Fake::new();
    fake.ci_run(
        "schedule",
        "main",
        "v99.0.0",
        &passing("success"),
        "success",
    );
    let (action, version, body) = fake.decide();
    assert_eq!((action.as_str(), version.as_str()), ("bump", "99.0.0"));
    assert!(body.starts_with(&format!(
        "Cataly's contract suite passed against stock OMP v99.0.0 on all five targets in the \
         nightly ci run on main (commit 0123456789ab): {RUN_URL}\n"
    )));
    for (n, target) in (100..).zip(ALL) {
        assert!(
            body.contains(&format!("- {target}: {RUN_URL}/job/{n}\n")),
            "{body}"
        );
    }
    assert!(
        body.contains(&format!("from {} to 99.0.0", tested())),
        "{body}"
    );
    assert!(body.contains("CI does not run on it by itself"), "{body}");

    // No pull request yet; the open issue for this release, not the one for another release or a
    // pull request with that title, is closed by the pull request.
    fake.pulls(&json!([]));
    fake.issues(&json!([
        { "number": 11, "title": "OMP v98.0.0 breaks the contract suite" },
        { "number": 12, "title": "OMP v99.0.0 breaks the contract suite" },
        { "number": 13, "title": "OMP v99.0.0 breaks the contract suite", "pull_request": {} }
    ]));
    let (ok, out) = fake.act("bump", "99.0.0");
    assert!(ok, "{out}");
    assert!(out.contains("The evidence.\n\nCloses #12.\n"), "{out}");
    assert!(
        out.contains("\n+pub(crate) const TESTED: Version = Version(99, 0, 0);\n"),
        "{out}"
    );
    assert!(
        out.contains("'commit' '--quiet' '-m' 'Mark OMP v99.0.0 as tested' 'src/omp/mod.rs'"),
        "{out}"
    );
    assert!(
        out.contains("'push' '--quiet' '--force' 'origin' 'HEAD:refs/heads/omp/tested'"),
        "{out}"
    );
    assert!(
        out.contains(
            "dry-run: 'gh' 'pr' 'create' '-R' 'o/r' '--base' 'main' '--head' 'omp/tested' \
             '--title' 'Mark OMP v99.0.0 as tested'"
        ),
        "{out}"
    );
    // Only reads reached gh; the source is unchanged.
    assert!(
        fake.calls().lines().all(|l| l.starts_with("api ")),
        "{}",
        fake.calls()
    );
    assert!(
        std::fs::read_to_string(format!("{ROOT}/src/omp/mod.rs"))
            .unwrap()
            .contains(&format!("Version({});", tested().replace('.', ", ")))
    );
}

#[test]
fn an_open_pull_request_is_updated_not_duplicated() {
    let fake = Fake::new();
    fake.issues(&json!([]));

    // Open for this release: only its body changes.
    fake.pulls(&json!([{ "number": 40, "state": "open", "title": "Mark OMP v99.0.0 as tested" }]));
    let (ok, out) = fake.act("bump", "99.0.0");
    assert!(ok, "{out}");
    assert!(
        out.contains("dry-run: 'gh' 'pr' 'edit' '40' '-R' 'o/r' '--body-file'"),
        "{out}"
    );
    assert!(!out.contains("'git'") && !out.contains("'create'"), "{out}");

    // Open for an older release: the branch moves to this release and the title follows.
    fake.pulls(&json!([
        { "number": 39, "state": "closed", "merged_at": "2026-11-01T00:00:00Z", "title": "Mark OMP v97.0.0 as tested" },
        { "number": 40, "state": "open", "title": "Mark OMP v98.0.0 as tested" }
    ]));
    let (ok, out) = fake.act("bump", "99.0.0");
    assert!(ok, "{out}");
    assert!(out.contains("'push' '--quiet' '--force'"), "{out}");
    assert!(
        out.contains(
            "dry-run: 'gh' 'pr' 'edit' '40' '-R' 'o/r' '--title' 'Mark OMP v99.0.0 as tested'"
        ),
        "{out}"
    );
    assert!(!out.contains("'create'"), "{out}");

    // Closed without merging for this release: the owner declined it, left alone.
    fake.pulls(&json!([{ "number": 40, "state": "closed", "merged_at": null, "title": "Mark OMP v99.0.0 as tested" }]));
    let (ok, out) = fake.act("bump", "99.0.0");
    assert!(ok, "{out}");
    assert!(
        !out.contains("dry-run:") && out.contains("left alone"),
        "{out}"
    );
}

#[test]
fn a_windows_contract_failure_names_the_test_binary() {
    let fake = Fake::new();
    let mut latest = passing("success");
    latest.last_mut().unwrap().1 = "failure";
    fake.ci_run("schedule", "main", "v99.0.0", &latest, "success");
    fake.answer(
        "repos/o/r/actions/jobs/104/logs",
        &FAILED_LOG.replace("Running tests/", "Running tests\\"),
    );
    let (action, _, body) = fake.decide();
    assert_eq!(action, "report");
    assert!(body.contains("Failed on: windows-x64."), "{body}");
    assert!(
        body.contains(
            "- `contract_hosted_optional::public_stock_catalog_has_no_unclassified_optional_name`"
        ),
        "{body}"
    );
}

#[test]
fn a_newer_release_failing_on_a_target_opens_one_issue() {
    let fake = Fake::new();
    let latest = [
        ("linux-x64", "failure"),
        ("linux-arm64", "success"),
        ("darwin-arm64", "success"),
        ("darwin-x64", "cancelled"),
        ("windows-x64", "success"),
    ];
    fake.ci_run("workflow_dispatch", "main", "v99.0.0", &latest, "success");
    let (action, version, body) = fake.decide();
    assert_eq!((action.as_str(), version.as_str()), ("report", "99.0.0"));
    for part in [
        format!(
            "Cataly's contract suite failed against stock OMP v99.0.0 in the manually dispatched \
             ci run on main (commit 0123456789ab): {RUN_URL}\n"
        ),
        "Failed on: linux-x64. Passed on: linux-arm64 darwin-arm64 windows-x64. \
         Did not finish: darwin-x64.\n"
            .into(),
        "the failures below are new in v99.0.0.\n".into(),
        format!("### linux-x64\n\n[Job log]({RUN_URL}/job/100). Failed steps: Contract tests.\n"),
        "- `contract_hosted_optional::public_stock_catalog_has_no_unclassified_optional_name`\n"
            .into(),
        "````text\nthread 'public_stock_catalog_has_no_unclassified_optional_name' (57317) \
         panicked at tests/contract_hosted_optional.rs:211:5:\nSurface { purpose: Coding, \
         tools: {\"ask\", \"new_tool\"} }\nnote: run with `RUST_BACKTRACE=1` environment variable \
         to display a backtrace\nerror: test failed, to rerun pass `--test \
         contract_hosted_optional`\n##[error]Process completed with exit code 101.\n````\n"
            .into(),
    ] {
        assert!(body.contains(&part), "{part}\n---\n{body}");
    }
    assert!(
        !body.contains("indented output") && !body.contains("### linux-arm64"),
        "{body}"
    );

    // No open issue for this release: one is opened.
    fake.issues(&json!([{ "number": 11, "title": "OMP v98.0.0 breaks the contract suite" }]));
    let (ok, out) = fake.act("report", "99.0.0");
    assert!(ok, "{out}");
    assert!(
        out.contains(
            "dry-run: 'gh' 'issue' 'create' '-R' 'o/r' '--title' 'OMP v99.0.0 breaks the contract suite'"
        ),
        "{out}"
    );
    assert!(
        fake.calls().lines().all(|l| l.starts_with("api ")),
        "{}",
        fake.calls()
    );

    // Open: it is updated, not duplicated.
    fake.issues(&json!([
        { "number": 11, "title": "OMP v98.0.0 breaks the contract suite" },
        { "number": 31, "title": "OMP v99.0.0 breaks the contract suite" }
    ]));
    let (ok, out) = fake.act("report", "99.0.0");
    assert!(ok, "{out}");
    assert!(
        out.contains("dry-run: 'gh' 'issue' 'edit' '31' '-R' 'o/r' '--body-file'"),
        "{out}"
    );
    assert!(!out.contains("'create'"), "{out}");
}

#[test]
fn incomplete_minimum_does_not_establish_a_new_regression() {
    for minimum in ["cancelled", "skipped", "timed_out", "missing"] {
        let fake = Fake::new();
        fake.ci_run("schedule", "main", "v99.0.0", &passing("failure"), minimum);
        let (action, _, body) = fake.decide();
        assert_eq!(action, "report");
        assert!(
            body.contains("No completed minimum OMP comparison on: linux-x64"),
            "{body}"
        );
        assert!(!body.contains("failures below are new"), "{body}");
    }
}

#[test]
fn a_failing_minimum_says_main_may_be_broken() {
    let fake = Fake::new();
    fake.ci_run(
        "schedule",
        "main",
        "v99.0.0",
        &passing("failure"),
        "failure",
    );
    let (action, _, body) = fake.decide();
    assert_eq!(action, "report");
    assert!(
        body.contains(
            "also failed on: linux-x64 linux-arm64 darwin-arm64 darwin-x64 windows-x64, \
             so main may be broken by itself."
        ),
        "{body}"
    );
    let headings: Vec<_> = body
        .lines()
        .filter_map(|line| line.strip_prefix("### "))
        .collect();
    assert_eq!(
        headings,
        [
            "linux-x64",
            "linux-arm64",
            "darwin-arm64",
            "darwin-x64",
            "windows-x64"
        ],
        "{body}"
    );
}

#[test]
fn nothing_for_a_tested_release_or_another_run() {
    let tested = tested();
    // The tested release and an older one, passing or failing.
    for (tag, conclusion) in [
        (format!("v{tested}"), "success"),
        (format!("v{tested}"), "failure"),
        ("v1.0.0".to_string(), "failure"),
    ] {
        let fake = Fake::new();
        fake.ci_run("schedule", "main", &tag, &passing(conclusion), "success");
        assert_eq!(fake.decide(), ("none".into(), String::new(), String::new()));
    }
    // A pull request or push run, a run on another branch: not even its jobs are read.
    for (event, branch) in [
        ("pull_request", "main"),
        ("push", "main"),
        ("schedule", "feature"),
    ] {
        let fake = Fake::new();
        fake.ci_run(event, branch, "v99.0.0", &passing("success"), "success");
        assert_eq!(fake.decide().0, "none");
        assert_eq!(fake.calls(), "api repos/o/r/actions/runs/7\n");
    }
    // An old four-target run without Windows, or a new run with a cancellation, raises nothing.
    for latest in [
        ALL[..4].iter().map(|t| (*t, "success")).collect(),
        vec![
            ("linux-x64", "success"),
            ("linux-arm64", "success"),
            ("darwin-arm64", "cancelled"),
            ("darwin-x64", "success"),
            ("windows-x64", "success"),
        ],
    ] {
        let fake = Fake::new();
        fake.ci_run("workflow_dispatch", "main", "v99.0.0", &latest, "success");
        assert_eq!(fake.decide().0, "none");
    }
    // bump and report of a release at or below TESTED change nothing.
    let fake = Fake::new();
    for verb in ["bump", "report"] {
        let (ok, out) = fake.act(verb, &tested);
        assert!(
            ok && !out.contains("dry-run:") && out.contains("TESTED is already"),
            "{out}"
        );
    }
    assert_eq!(fake.calls(), "");
}
