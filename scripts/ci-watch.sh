#!/bin/sh
# Runs failed ci jobs of open pull requests and of main again. `.github/workflows/ci-watch.yml`
# runs it when a ci run finishes, every 15 minutes and on dispatch:
#
#   sh scripts/ci-watch.sh [--dry-run]
#
# For each open pull request whose newest ci run on its head commit ended in failure or timed out on
# its first or second attempt, any failed jobs run again. A run with no failed jobs or a third
# failure stays for a person to read. It never merges: merging is the owner's decision.
#
# Main gets the same retries: the newest ci run of a push to main (not a nightly, dispatch or
# workflow_call run) that failed or timed out on its first or second attempt runs its failed jobs
# again. A run still going, cancelled by a newer push or skipped is left alone. When it fails on its
# third attempt, the issue "main CI fails after 3 attempts" opens, or the open one is updated, with
# the commit, the run and the failed jobs of that attempt. A later main run that passes closes it.
#
# The 15-minute sweep is what follows a rerun: a run started with the workflow token does not start
# this workflow again when it finishes.
#
# --dry-run changes nothing: it prints each rerun and issue change it would make.
#
# Needs gh (authenticated through GH_TOKEN), jq and GITHUB_REPOSITORY=<owner>/<name>.
set -eu
export LC_ALL=C

ATTEMPTS=3
TITLE="main CI fails after $ATTEMPTS attempts"

dry=
[ "${1:-}" = --dry-run ] && dry=1
repo=${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Runs the command, or prints it with --dry-run.
act() {
	if [ -n "$dry" ]; then
		echo "dry run: $*"
	else
		"$@"
	fi
}

# Read the selected attempt, not an older attempt's failed jobs. GitHub can report a failed run
# even though every job in the attempt passed; its failed-jobs endpoint cannot retry that run.
failed_jobs() {
	gh api --paginate "repos/$repo/actions/runs/$1/attempts/$2/jobs?per_page=100" >"$tmp/jobs.json" || return
	jq -rs '[.[].jobs[] | select(.conclusion == "failure" or .conclusion == "timed_out")
		| "- " + .name] | .[]' "$tmp/jobs.json"
}

rerun_failed() {
	echo "$1: ci run $2 attempt $3 $4; running its failed jobs again"
	act gh run rerun "$2" -R "$repo" --failed
}

tab=$(printf '\t')
gh pr list -R "$repo" --state open --limit 200 --json number,headRefOid >"$tmp/prs.json"
prs=$(jq -r 'unique_by(.headRefOid)[] | [.number, .headRefOid] | @tsv' "$tmp/prs.json")

while IFS=$tab read -r pr sha; do
	[ -n "$pr" ] || continue
	gh api "repos/$repo/actions/workflows/ci.yml/runs?head_sha=$sha&event=pull_request&per_page=1" >"$tmp/runs.json"
	run=$(jq -r '.workflow_runs[] | select(.event == "pull_request") | [.id, .status, (.conclusion // "-"), .run_attempt] | @tsv' \
		"$tmp/runs.json")
	[ -n "$run" ] || continue
	IFS=$tab read -r id status conclusion attempt <<-RUN
		$run
	RUN
	if [ "$status" != completed ] || [ "$attempt" -ge "$ATTEMPTS" ]; then
		continue
	fi
	case $conclusion in
	failure | timed_out)
		jobs=$(failed_jobs "$id" "$attempt")
		if [ -n "$jobs" ]; then
			rerun_failed "#$pr" "$id" "$attempt" "$conclusion"
		else
			echo "#$pr: ci run $id attempt $attempt $conclusion; no failed jobs to retry"
		fi
		;;
	esac
done <<EOF
$prs
EOF

# Main: the newest ci run of a push to main.
gh api "repos/$repo/actions/workflows/ci.yml/runs?branch=main&event=push&per_page=1" >"$tmp/runs.json"
run=$(jq -r '[.workflow_runs[] | select(.event == "push" and .head_branch == "main")][0] // empty
		| [.id, .status, (.conclusion // "-"), .run_attempt, .head_sha, .html_url] | @tsv' "$tmp/runs.json")
[ -n "$run" ] || exit 0
IFS=$tab read -r id status conclusion attempt sha url <<-RUN
	$run
RUN
[ "$status" = completed ] || exit 0
commit="https://github.com/$repo/commit/$sha"
short=$(printf '%.7s' "$sha")

# The number of the open issue titled $TITLE, if any.
open_issue() {
	gh api --paginate "repos/$repo/issues?state=open&per_page=100" >"$tmp/issues.json"
	jq -rs --arg t "$TITLE" 'add // [] | map(select(.pull_request == null and .title == $t))[0].number // empty' \
		"$tmp/issues.json"
}

case $conclusion in
failure | timed_out)
	jobs=$(failed_jobs "$id" "$attempt")
	if [ "$attempt" -lt "$ATTEMPTS" ]; then
		if [ -n "$jobs" ]; then
			rerun_failed main "$id" "$attempt" "$conclusion"
		else
			echo "main: ci run $id attempt $attempt $conclusion; no failed jobs to retry ($url)"
		fi
		exit 0
	fi
	{
		echo "The ci run of a push to main failed on all $attempt attempts."
		echo
		echo "- Commit: [$short]($commit)"
		echo "- Run: $url"
		echo "- Attempts: $attempt"
		echo
		echo "Failed jobs of the last attempt:"
		echo
		echo "${jobs:-- (none reported)}"
		echo
		echo "This issue closes by itself when a later ci run on main passes."
	} >"$tmp/body.md"
	if [ -n "$dry" ]; then
		echo "--- issue body"
		cat "$tmp/body.md"
		echo "---"
	fi
	issue=$(open_issue)
	if [ -n "$issue" ]; then
		act gh issue edit "$issue" -R "$repo" --body-file "$tmp/body.md"
	else
		act gh issue create -R "$repo" --title "$TITLE" --body-file "$tmp/body.md"
	fi
	;;
success)
	issue=$(open_issue)
	[ -n "$issue" ] || exit 0
	act gh issue close "$issue" -R "$repo" --comment "main passes again: ci run $url on [$short]($commit)."
	;;
esac
