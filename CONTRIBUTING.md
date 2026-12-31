# Contributing

This repository holds Cataly's source, its releases and its front page (`README.md`).

## Build from source

You need the Rust toolchain from `rust-toolchain.toml`, a C toolchain and CMake for the
bundled native libraries, and [Bun](https://bun.sh) for the OMP extension in `extension/`.

```sh
cargo build --release
```

The binary in `target/release/cataly` includes Discord voice, carrier calls and the live
Discord panel. `sh scripts/third-party-notices.sh` writes the
third-party licences, `THIRD-PARTY-NOTICES.txt`, that every release ships per target as
`THIRD-PARTY-NOTICES-<target>.txt`.

## Build and test

```sh
cargo build
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --no-fail-fast --workspace
cd extension && bun install --frozen-lockfile && bun run typecheck && bun test
cd extension && bun run model            # needs Node 22 or later on PATH
```

`bun run model` model checks the bounded models in `spec/models/` with
[TLA-ts](https://tla-ts.com), which runs on Node, not Bun. `spec/models/proof.tla.mts` mirrors
how a submission is proven and closed (`src/lanes/proof.rs`, `src/lanes/life.rs`); its header
names what it leaves out. Change it with the code it mirrors, and keep its invariants: a passing run
covers only the model within its bounds, and a weakened invariant passes as easily.

Every test works in its own temporary directory: `/tmp/cy-<pid>-<n>` for a hub sandbox from
`tests/support`, `cataly-unit-<tag>-<pid>-<n>` in the temp folder for a unit test's `scratch`. A
guard removes it when the test ends, after stopping the processes it started, read-only install
folders included; a directory it cannot remove fails the test. To keep a failed test's directory
for debugging, set `CATALY_TEST_KEEP=1`: the test prints the kept path. New tests take their
directory from `TestHub`, `support::TempRoot` or `scratch`, never from `std::env::temp_dir()`
directly.

`cargo deny check` checks advisories and dependency licences against `deny.toml`. Every new
dependency is recorded in `docs/third-party.md` with its licence and source. Read
`docs/provenance.md` ("How new code stays clean") and `docs/principles.md` before you write code.

An optional pre-commit hook runs the format check and clippy before each commit:

```sh
git config core.hooksPath .githooks
```

### Verify a reported problem by user action

Start with the [report](.github/ISSUE_TEMPLATE/bug_report.yml): version, platform, steps,
expected result and observation. Pick the matching row, not the entire table. Run
`cargo test --locked --test TARGET FILTER` before and after the change; check that the
named test actually ran. If it already passed before, it doesn't demonstrate the fix.
Repeat the original trigger safely and check a neighboring case. For intermittent failures
or slowdowns, keep conditions fixed and give counts or timings, not just a passing run.

| Trigger | What to observe | Target | Filter |
|---|---|---|---|
| A thread opens between request and answer | The answer goes to the thread and settles the original request. | `discord_relay` | `an_answer_goes_into_the_thread_started_from_the_request` |
| A connection drops during delivery | Uncertain input isn't sent twice; the next message gets through. | `workers` | `a_delivery_in_flight_at_a_drop_ends_in_doubt` |
| A worker reconnects | It resumes the same session, not a new checkout. | `workers` | `a_dropped_worker_lane_resumes_on_its_session` |
| The owner stops one of two sessions | Only the receiving session accepts the instruction. | `discord_relay` | `thread_owner_controls_only_the_receiving_work_session` |
| The owner changes direction after a report | The earlier report doesn't settle the later request. | `lanes` | `an_earlier_report_does_not_answer_a_later_thread_steer` |
| A thread assigns work to another PC | The named worker runs the check and appears in its receipt. | `workers` | `a_worker_lane_runs_from_a_thread_and_checks_there` |
| Work is submitted, then reopened | The note and check results are distinct; the new run inherits no proof. | `lanes` | `submission_returns_failures_and_close_survives_a_crash` |
| The hub dies after recording private proof | Cataly gets one result; nothing leaks to a relay. | `lanes` | `quiet_proof_reaches_the_lead_once_after_a_crash_before_the_stream_wake` |
| The hub restarts after a reply | An answered request stays answered and isn't run again. | `discord_relay` | `a_tool_answer_before_terminal_refusal_stays_answered_after_restart` |

These fixtures don't prove live Discord or SSH delivery. For real network changes use the
[two-PC checklist](docs/workers-checklist.md) (A6–10, B9–10) on authorized test machines.
Report which path you observed and which environment you couldn't check.

## Continuous integration

`.github/workflows/ci.yml` runs on every pull request, every push to `main`, nightly and on a
manual dispatch, on the four release targets: `linux-x64` (`ubuntu-latest`), `linux-arm64`
(`ubuntu-24.04-arm`), `darwin-arm64` (`macos-latest`) and
`windows-x64` (`windows-latest`).

- Pull requests default to `targets`, `cargo deny`, and the workspace build and minimum OMP
  contract on both Linux architectures. `provenance` runs separately. Add `windows` or `macos`
  for extended checks on Linux and Windows or Apple Silicon respectively. `ci:all`
  runs all four targets.
  After changing labels, re-run all jobs so `targets` reads the new labels.
- `ci:perf` alone adds a Linux x64 comparison, without expanding the platform matrix.
  It builds the event's base and head commits separately on the same hosted runner,
  verifies the binaries' commit IDs and reports bytes and five alternating idle samples
  per side in the Actions summary. Each fresh hub settles for ten seconds. Compare the
  medians and ranges; a difference within the spread isn't evidence of a regression.
  This compares the two revisions, not the merge result. It doesn't change the release
  limits or gate on the delta. A toolchain mismatch or missing measurement fails the
  comparison instead of reporting a number.
- Pushes to `main` and manual dispatches with `os=release` (the default) run all checks on
  both Linux architectures, Apple Silicon and Windows.
  A dispatch can instead select one family: `linux`, `macos` or `windows`.
- Nightly runs check the minimum and latest OMP contracts on all four targets.

Every job sets up through `.github/actions/setup`: the toolchain from `rust-toolchain.toml`, the
Cargo cache per OS, CPU, target and `Cargo.lock`, and Bun with its cache per `extension/bun.lock`.

- `build (<target>)`: the workspace format check, clippy and tests, plus the Bun tests and
  type check of the extension. `scripts/ci-test.sh` runs one test target per CPU at once on GitHub's
  Linux runners, three at once on the self-hosted runners below (which share one machine) and
  one at a time per macOS runner. On Apple Silicon, `lanes` and `workers` run once in the
  minimum OMP job after the contracts. Nightly runs check only the OMP contracts.
  The Linux ARM build also runs `python3 scripts/ci-docs-check.py` (UTF-8, relative
  links, changelog and release notes), ShellCheck, the npm launcher syntax check,
  `bun audit --audit-level=critical` and, on Node 24, `bun run model` in `extension/`. It checks
  workspace documentation with `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --workspace`.
  The Windows build parses the PowerShell scripts under PowerShell 5.1 and 7.
- `release build (<target>)`: builds Cataly and checks binary size and idle memory.
- `cargo deny`: advisories, bans, licences and sources (cargo-deny 0.22.1, checked against its
  published SHA-256), then `scripts/dependency-count.sh`: the number of release dependencies
  (proc macros included) on each target must match its line in `scripts/dependency-ceilings`.
  A pull request that changes a count sets it there, and one that adds a dependency says why.
- `contract against OMP (<target>)`: every `contract*` test against stock OMP 19.1.1, the
  minimum supported release.
- `contract against latest OMP (<target>)`: the same tests against the latest stock release,
  resolved once per extended run by the `targets` job. Both contract jobs verify the
  executable against the release's `SHA256SUMS.txt` before running it.
- `release smoke (<target>)`, on pushes to `main` and dispatches, plus Windows and Apple Silicon
  on extended pull requests and Linux on `release/` pull requests: the release binary built
  with a throwaway key and installed from a signed local folder via the platform installer.
  Linux checks both static musl builds, including packed relative relocations on x64.
  Unix checks `cataly version`, hub status and health. On Apple Silicon this is a required step of
  `release build (darwin-arm64)` rather than a separate macOS job. Release builds wait for
  `cargo deny` to finish so the longer builds and contracts can queue first.

A newer push to a pull request or to `main` cancels the older run's checks, so on `main` only the
newest commit is tested to the end. A release requires all four release-check targets to pass
in one successful run on its exact tagged commit; it never starts another CI run.
Closing or merging a pull request cancels its running
checks. On macOS the tests' waits for something to happen are three times as long (`CATALY_TEST_PATIENCE`, read
by `tests/support`); Windows runs native executable, named pipe and stock OMP tests, not POSIX
shell and terminal fixtures. Debug and test builds keep line
tables only (`CARGO_PROFILE_DEV_DEBUG=line-tables-only`): panics keep their file and line, at
half the build size. The Windows x64 target always uses GitHub-hosted `windows-latest` and
`x86_64-pc-windows-msvc`; don't register a personal Windows PC as a runner.

With the repository variable `CUE_RUNNER` set to `on`, `targets`, `cargo deny` and
`build (linux-x64)` run on the owner's self-hosted runners (labels `self-hosted`, `linux`,
`x64`, `cue`; several instances on one machine) instead of `ubuntu-latest`, for pushes and for
pull requests from branches of this repository. The `linux-x64` release build, release smoke and
contract jobs stay on `ubuntu-latest`, where they take about half as long. A fork's pull request
always runs on GitHub's runners. Each runner keeps its own
Cargo target folders on the machine's disk (`~/.cache/cataly-ci/targets`), per job, target and
`Cargo.lock`, shared by every branch (Cargo rebuilds what a branch changed), at most 5 per runner;
one unused for 7 days goes, and while less than 16 GiB is free the least recently used go first.
The machine needs a disk with room for that floor besides the system and three runners' build
folders (about 9 GiB each), so that three jobs starting together after a `Cargo.lock` change do
not fill it. It also needs, besides
the Actions runner: `rustup` owned by the runner user, a C toolchain with `cmake`, `git`, `curl`,
`unzip`, `jq`, `gh`, `openssl` and `flock`. Unset the variable (or set it to anything else) and
the jobs go back to `ubuntu-latest`.

Between jobs, `scripts/cue/disk-guard.sh` keeps the same 16 GiB free on that machine: every
5 minutes it removes the least recently used target folders no job is using, then the runner
user's files in `/tmp` older than 6 hours. Install it as root:

```sh
install -D -m 0755 scripts/cue/disk-guard.sh /usr/local/lib/cataly-ci/disk-guard.sh
install -m 0644 scripts/cue/cataly-ci-disk-guard.service scripts/cue/cataly-ci-disk-guard.timer /etc/systemd/system/
systemctl daemon-reload && systemctl enable --now cataly-ci-disk-guard.timer
```

In a fork, no workflow runs (each would spend the fork owner's Actions minutes, macOS at ten
times the rate) unless the fork sets the repository variable `FORK_CI` to `on`. A pull request
from a fork into `vntrevx/Cataly` still runs the same PR checks here, in this repository.

### Reruns

By default failures stay visible without automatic retries. Re-run a specific job on GitHub,
or dispatch `ci watch` to sweep all open pull requests and the latest push to `main` once.
Set the repository variable `CI_AUTO_RETRY` to `on` to also run the sweep after CI and every
15 minutes. `.github/workflows/ci-watch.yml` runs `scripts/ci-watch.sh` on the cue runners
while `CUE_RUNNER` is `on`. For each open pull
request it runs the failed jobs of a failed ci run again until the run's third attempt; a third
failure stays for a person to read. It never merges, and it never runs pull request code.

Main gets the same retries for the newest ci run of a push to `main`; a run cancelled by a newer
push is left alone. When that run fails on its third attempt, the issue "main CI fails after 3
attempts" opens with the commit, the run and the failed jobs, or the open one is updated. The next
main run that passes closes it, so it never needs a pull request.

### Following OMP releases

`.github/workflows/omp-follow.yml` runs after each nightly or manually dispatched ci run on `main`
(never after a pull request or push run) and reads that run's `contract against latest OMP` jobs.
`TESTED` in `src/omp/mod.rs` is the one place that names the newest OMP the contract suite passed
on; `cataly health` uses it for its "untested above" note. For a release newer than `TESTED`:

- passed on all four targets: the pull request "Mark OMP vX.Y.Z as tested" from the branch
  `omp/tested` raises `TESTED`, and closes the open issue for that release when it merges. It is
  opened with `GITHUB_TOKEN`, so CI does not run on it by itself; its body links the contract run
  as the evidence. Close and reopen it to run CI.
- failed on any target: the issue "OMP vX.Y.Z breaks the contract suite" lists the failing tests
  of each failed target with its job link and log excerpt, and says whether the minimum OMP failed
  on the same run. Cataly then adapts to that release; it never patches OMP.

An open pull request or issue is updated, never duplicated; a pull request for a release closed
without merging is left alone. A run that skipped or cancelled a target raises nothing. Only the
job that writes the pull request has `contents: write` and `pull-requests: write`, and only the
one that writes the issue has `issues: write`. The logic is `scripts/omp-follow.sh`; its
`--dry-run` prints every change instead of making it, and `cargo test --test omp_follow` runs it
against the fake `gh`.

### Weekly soak

`.github/workflows/soak.yml` runs `hub_soak` (`tests/soak.rs`, release build) on one linux-x64
runner every Monday and on a manual dispatch, never on a pull request, with the allocator settings
the service unit gives the hub. Besides the descriptors, threads and live tasks the test always
holds level, the workflow sets `CATALY_SOAK_ANON_KIB`, a budget for the anonymous memory's slope
after the warm-up; a soak over it fails the run. The figure the budget comes from is in
`docs/measurements.md`. To run the same check by hand, set the variables of the workflow's `env`
and run `cargo test --release --test soak -- --ignored --nocapture --test-threads=1 hub_soak`.

## Releasing

Apple signing and notarization are optional. Leave the six Apple settings unset to ship
the Apple Silicon binary with Cataly's signed checksums alone. If your distribution
requires Apple signing, configure the `CATALY_MACOS_TEAM_ID` Actions repository variable with the
10-character Apple Team ID. Set `CATALY_MACOS_CERTIFICATE` (base64 Developer ID Application
PKCS#12 containing the private key) and `CATALY_MACOS_CERTIFICATE_PASSWORD` as Actions secrets.
For Apple notarization, set the `CATALY_MACOS_NOTARY_KEY` (base64 App Store Connect team API
key `.p8`), `CATALY_MACOS_NOTARY_KEY_ID`, and `CATALY_MACOS_NOTARY_ISSUER_ID` secrets. Keep the
same team when renewing the certificate. For unsigned builds the workflow warns, and
`CHANGELOG.md` and the release notes must disclose the absence of Apple signing and notarization
and possible prompts for approval or renewed privacy permissions. Setting any of them requires all of them: an
incomplete configuration, a signing failure or a rejected submission fails the release job. There
is never an ad-hoc signature, and Cataly's signed checksums, the exact-commit CI gate and the
reproducibility comparison apply either way.

1. Merge the release pull request (version in `Cargo.toml`, `CHANGELOG.md`, and the GitHub
   release notes as `release-notes/v<version>.md`) and wait until the required `ci` checks on
   `main` pass for the exact commit you will tag. If you tagged too early, let that CI
   finish and rerun the failed release jobs. If it was cancelled or no full run exists for the
   tagged commit, run `gh workflow run ci.yml --ref v<version> -f os=release` once, wait for it to
   pass, then rerun the failed release jobs. Do not dispatch another CI while one is running.
2. Tag that commit `v<version>` and push the tag. `.github/workflows/release.yml` checks the tag
   and that the commit is on `main`, and links to the CI run that passed the required checks.
   Without that run it fails before starting the builds. It builds each target twice and
   compares the results byte for byte. If configured, Apple signing and notarization follow
   the comparison. Each `binary-<target>` artifact contains one Cataly executable, its notices
   and, on Windows, the Setup wizard. The summary lists the executable digests and the next command.
3. In a clean checkout of the tag, on Linux x64, with `gh` and `npm` logged in and the release key
   in `~/.config/cataly-release`: `sh scripts/publish.sh <version>` (add `--prerelease` for a
   version such as `1.2.0-rc.1`, `--notes <file>` for notes kept elsewhere). It checks the run and
   the digests, then signs with `scripts/release.sh` into `release-local/v<version>`. Only this
   final package adds the `-core` filename required by the 0.3.0 updater, with identical bytes
   and a matching line in the signed checksums. The publisher checks all npm tarballs are
   present before publishing anything. In empty homes it checks fresh installs and upgrades,
   including rollback to the original 0.3.0 executables and another upgrade from each.
   It then uploads and reads back the GitHub draft. It publishes and
   verifies the platform packages before the launcher on npm, then publishes the GitHub release.
   Fix a failed step and run the same command again; it continues
   where it stopped. `--dry-run` shows every change to GitHub and npm without making it, and
   `cargo test --test publish` runs both scripts against the fake `gh` and `npm`.

### Supported range

A release supports `cataly update` straight from the two releases before it, and `cataly rollback`
to them: it reads what they wrote (the store, the config file, session records), and what it writes
they can read. Code that only an older release needs may be removed; the changelog says so when it
is.

## Hosted-tool safety

Cataly's hosted-tool policy table controls availability and denial together. In chat and work
sessions, `eval = "omp"` (the default) inherits kernel availability and approvals from OMP.
`"on"` enables both kernels with the owner's OMP approvals, `"ask"` requires approval for
each call and `"deny"` hides the tool and its helper guidance. Look-only work
sessions always deny it. Debug and LSP remain offered when enabled by the owner, with the owner's
approvals intact. Owner-installed MCP servers and extensions are trusted
code, not sandboxed plugins; the startup report identifies their live non-stock tools.

OMP owns shell permissions. Cataly does not parse commands or classify billing prompts.
`NO_REDEEM` disables only OMP's
automatic reset redemption; explicit CLI/API redemption, metered fallback, auxiliary model tools and
already-enabled overage are separate paths. A hard no-spend guarantee needs credential isolation,
an endpoint-restricted inference gateway with server-side budgets, and protection of owner state and
hub controls. That isolation is not built. Do not describe tool denial or a cost ceiling as a billing
firewall. See [`DESIGN.md` 9.2](DESIGN.md#92-accidental-spend-guards-fallback-allowed).

## Licence

Cataly is licensed under the MIT License (see `LICENSE` and `NOTICE`), and so is every
contribution: by opening a pull request you license your change under MIT. Bring in only code you
wrote or may license under MIT. The `provenance` check (`scripts/provenance-check.sh`) refuses
history or names from projects Cataly takes nothing from
([`docs/provenance.md`](docs/provenance.md)).
