#!/usr/bin/env bash
#
# Alerting for cron, release, and deployment failures.
# Usage:
#   alert.sh discord          Post the current workflow_run failure to Discord.
#   alert.sh issue            File a failed publishing run as a GitHub issue.
#   alert.sh gate             Track Weekly release's Gate in one GitHub issue, open while it fails.
#   alert.sh check-coverage   Verify alert.yml watches every alertable workflow.
#
# Environment (discord):
#   DISCORD_WEBHOOK   Required. The #alerts channel webhook URL.
#   RUN_NAME          Workflow name (github.event.workflow_run.name).
#   RUN_URL           Run html_url.
#   RUN_CONCLUSION    failure / timed_out / cancelled.
#   RUN_EVENT         What triggered the failed run (push, schedule, ...).
#   RUN_REF           head_branch: a branch name, or a tag for tag-triggered runs.
#   RUN_TITLE         display_title, usually the commit subject.
#   RUN_ACTOR         Triggering actor login.
#
# Environment (issue): the RUN_* values above (RUN_NAME, RUN_EVENT, and
# RUN_REF required), plus
#   GH_TOKEN            A token with issues: write.
#   GITHUB_REPOSITORY   owner/repo.
# `gate` takes these two, RUN_URL, and GATE_RESULT, the job's needs.<job>.result.

set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Mark the issues `issue` and `gate` file, so each finds its own again.
ISSUE_LABEL=release-failure
GATE_LABEL=nightly-failure

# Post a red embed naming the workflow, what it was reacting to, and a link.
# jq builds the body so a commit subject with quotes or newlines can't produce
# malformed JSON.
discord() {
    : "${DISCORD_WEBHOOK:?DISCORD_WEBHOOK is required}"

    local payload
    payload=$(jq --binary -n \
        --arg title "${RUN_NAME:-workflow} ${RUN_CONCLUSION:-failed}" \
        --arg url "${RUN_URL:-}" \
        --arg desc "${RUN_TITLE:-}" \
        --arg ref "${RUN_REF:-unknown}" \
        --arg event "${RUN_EVENT:-unknown}" \
        --arg actor "${RUN_ACTOR:-unknown}" \
        '{
            embeds: [{
                title: $title,
                url: $url,
                description: $desc,
                color: 15548997,
                fields: [
                    { name: "Ref", value: $ref, inline: true },
                    { name: "Trigger", value: $event, inline: true },
                    { name: "Actor", value: $actor, inline: true }
                ]
            }]
        }')

    # Fail the step on a non-2xx so a rotated/rejected webhook surfaces as a
    # red run rather than silently dropping every future alert. Bounded so a
    # stalled endpoint fails in seconds instead of holding a runner until the
    # job timeout.
    curl -sS --fail-with-body -X POST \
        --connect-timeout 5 --max-time 15 \
        -H "Content-Type: application/json" \
        -d "$payload" \
        "$DISCORD_WEBHOOK"
}

# Print the number of the open issue with exactly this label and title, if any.
# Look up by label through the issues listing, not search: the search index
# lags, so a run right after another could miss the issue it just opened.
open_issue() {
    local label=$1 title=$2 found
    found=$(gh api --paginate "repos/$GITHUB_REPOSITORY/issues?state=open&labels=$label&per_page=100" \
        --jq '.[] | select(.pull_request == null) | "\(.number)\t\(.title)"')
    awk -F '\t' -v title="$title" '$2 == title { print $1; exit }' <<<"$found"
}

# A failed publish leaves a release missing from a channel, and a Discord post
# alone let one sit for days. File it as an issue, which triage picks up: one
# per workflow and ref, so a further failure comments on the open one. The ref
# is the tag for a tag push, or `main`/`release` for a publisher chained by
# workflow_run or dispatched. Cron suites (`schedule`) get only the Discord post.
issue() {
    : "${GH_TOKEN:?GH_TOKEN is required}"
    : "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"
    : "${RUN_NAME:?RUN_NAME is required}"
    : "${RUN_EVENT:?RUN_EVENT is required}"
    : "${RUN_REF:?RUN_REF is required}"

    if [[ "$RUN_EVENT" == schedule || "$RUN_NAME" == "Shipping sizes" ]]; then
        echo "$RUN_NAME is a cron run; no issue filed"
        return 0
    fi

    local title="$RUN_NAME failed on $RUN_REF"
    local line="- [${RUN_CONCLUSION:-failed}](${RUN_URL:-})"
    local open
    open=$(open_issue "$ISSUE_LABEL" "$title")

    if [[ -n "$open" ]]; then
        gh issue comment "$open" --repo "$GITHUB_REPOSITORY" --body "$line"
        return 0
    fi

    local body
    body=$(printf '%s\n' \
        "\`$RUN_NAME\` failed on \`$RUN_REF\`, so a release may be missing from its channel." \
        "" \
        "$line" \
        "" \
        "Rerun the failed jobs if the cause was transient. Otherwise fix it on \`main\`, backport it to \`release\`, and ship the next release: a tag's code cannot change.")
    gh issue create --repo "$GITHUB_REPOSITORY" --title "$title" --label "$ISSUE_LABEL" --body "$body"
}

# The merge queue builds `main` on arm64 only, so Weekly release's Gate is the one check
# that catches an x86-64 break there. The Discord post names just the run, which
# any other suite can turn red, so Gate also gets an issue of its own: opened by
# a failure, commented on by further ones, and closed by the next pass.
gate() {
    : "${GH_TOKEN:?GH_TOKEN is required}"
    : "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"
    : "${RUN_URL:?RUN_URL is required}"
    : "${GATE_RESULT:?GATE_RESULT is required}"

    local title="Weekly release's Gate is failing on main"
    local line="- [$GATE_RESULT]($RUN_URL)"
    local open
    open=$(open_issue "$GATE_LABEL" "$title")

    if [[ "$GATE_RESULT" == success ]]; then
        [[ -z "$open" ]] || gh issue close "$open" --repo "$GITHUB_REPOSITORY" --comment "$line"
        return 0
    fi
    if [[ -n "$open" ]]; then
        gh issue comment "$open" --repo "$GITHUB_REPOSITORY" --body "$line"
        return 0
    fi

    local body
    body=$(printf '%s\n' \
        "\`just gate\` failed on x86-64, which the merge queue does not build for \`main\`." \
        "" \
        "$line" \
        "" \
        "If it also fails on arm64, the queue's diff scope missed it. The next scheduled Weekly release whose Gate passes closes this.")
    gh issue create --repo "$GITHUB_REPOSITORY" --title "$title" --label "$GATE_LABEL" --body "$body"
}

case "${1:-}" in
    discord) discord ;;
    issue) issue ;;
    gate) gate ;;
    check-coverage) bun "$SCRIPT_DIR/alert.ts" ;;
    *)
        echo "Usage: $0 {discord|issue|gate|check-coverage}" >&2
        exit 1
        ;;
esac
