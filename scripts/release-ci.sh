#!/usr/bin/env bash
# Read-only CI gate for a tagged release. Never starts or reruns CI.
set -euo pipefail

api="repos/$GITHUB_REPOSITORY/actions"
required=$(jq -nc '["targets", "cargo deny"] + (["linux-x64", "linux-arm64", "darwin-arm64", "darwin-x64", "windows-x64"]
    | map("build (\(.))", "build with voice (\(.))", "release build (\(.))", "contract against OMP (\(.))", "contract against latest OMP (\(.))", "release smoke (\(.))"))')
runs=$(gh api "$api/workflows/ci.yml/runs?head_sha=$GITHUB_SHA&per_page=100" |
    jq -r --arg sha "$GITHUB_SHA" '.workflow_runs[]
        | select(.head_sha == $sha and ((.event == "push" and .head_branch == "main") or .event == "workflow_dispatch"))
        | [.id, .html_url, .status, .conclusion] | @tsv')

active=""
failed=""
while IFS=$'\t' read -r id url status conclusion; do
    [[ -n $id ]] || continue
    if [[ $status != completed ]]; then
        printf 'CI %s is %s\n' "$url" "$status"
        active=$url
        continue
    fi
    if [[ $conclusion != success ]]; then
        printf 'CI %s ended %s\n' "$url" "$conclusion"
        if [[ $conclusion == failure || $conclusion == timed_out ]]; then
            failed=$url
        fi
        continue
    fi
    missing=$(gh api "$api/runs/$id/jobs?per_page=100" | jq -r --argjson required "$required" \
        '$required - [.jobs[] | select(.conclusion == "success") | .name] | join(", ")')
    if [[ -z $missing ]]; then
        printf '::notice title=CI reused::%s\n' "$url"
        printf "CI: reused the green run %s on \`%s\`.\n" "$url" "$GITHUB_SHA" >> "$GITHUB_STEP_SUMMARY"
        exit 0
    fi
    printf 'CI %s did not pass every required job; missing: %s\n' "$url" "$missing"
done <<< "$runs"

if [[ -n $active ]]; then
    printf '::error::CI is already running: %s. Let it finish, then rerun the failed release jobs.\n' "$active"
elif [[ -n $failed ]]; then
    printf '::error::CI did not pass: %s. Resolve its failures; rerun failed CI jobs, then the release.\n' "$failed"
else
    printf '::error::No green full CI for %s. Run ci.yml on %s with os=all, then rerun the failed release jobs.\n' \
        "$GITHUB_SHA" "$GITHUB_REF_NAME"
fi
exit 1
