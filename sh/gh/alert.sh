#!/usr/bin/env bash
#
# Alerting for cron, release, and deployment failures.
# Usage:
#   alert.sh discord          Send the workflow failure to T3 or Discord.
#   alert.sh issue            File a failed publishing run as a GitHub issue.
#   alert.sh check-coverage   Verify alert.yml watches every alertable workflow.
#
# Environment (discord):
#   ALERT_TOKEN       Optional bearer token for T3.
#   RUN_REPO          Repository name (owner/repo).
#   DISCORD_WEBHOOK   Required for fallback. The #alerts channel webhook URL.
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

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKFLOWS_DIR="$(cd "$SCRIPT_DIR/../../.github/workflows" && pwd)"
# Marks the issues `issue` files, so it finds them again.
ISSUE_LABEL=release-failure

# Deliver to kixel.quest's T3 alert receiver first when ALERT_TOKEN is set;
# fall back to Discord if the token is missing or the receiver fails.
# jq builds the body so a commit subject with quotes or newlines can't produce
# malformed JSON.
discord() {
    local t3_url="${ALERT_T3_URL:-https://kixel.quest/alerts}"
    if [[ -n "${ALERT_TOKEN:-}" ]]; then
        local t3_payload status
        t3_payload=$(jq --binary -cn \
            --arg repo "${RUN_REPO:-moq-dev/moq}" \
            --arg workflow "${RUN_NAME:-workflow}" \
            --arg conclusion "${RUN_CONCLUSION:-failed}" \
            --arg title "${RUN_NAME:-workflow} ${RUN_CONCLUSION:-failed}" \
            --arg url "${RUN_URL:-}" \
            --arg body "${RUN_TITLE:-}" \
            --arg ref "${RUN_REF:-unknown}" \
            --arg event "${RUN_EVENT:-unknown}" \
            --arg actor "${RUN_ACTOR:-unknown}" \
            '{
                source: "ci",
                repo: $repo,
                workflow: $workflow,
                conclusion: $conclusion,
                ref: $ref,
                event: $event,
                actor: $actor,
                url: $url,
                title: $title,
                body: $body
            }')
        # Read the header literally from stdin to keep the token out of argv.
        if status=$(curl -sS -o /dev/null -w '%{http_code}' \
            --connect-timeout 5 --max-time 30 \
            -H "Content-Type: application/json" -H @- \
            -d "$t3_payload" "$t3_url" <<<"Authorization: Bearer $ALERT_TOKEN") &&
            [[ "$status" == 2?? ]]; then
            return 0
        fi
        echo "warning: t3-alerts delivery failed; falling back to Discord" >&2
    fi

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
    # Look up by label through the issues listing, not search: the search index
    # lags, so a run right after another could miss the issue it just opened.
    local found open
    found=$(gh api --paginate "repos/$GITHUB_REPOSITORY/issues?state=open&labels=$ISSUE_LABEL&per_page=100" \
        --jq '.[] | select(.pull_request == null) | "\(.number)\t\(.title)"')
    open=$(awk -F '\t' -v title="$title" '$2 == title { print $1; exit }' <<<"$found")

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

# Watch cron and publishing workflows. Ordinary CI stays on GitHub, avoiding
# both Discord noise and a skipped Alert run on every CI completion.
#
# This is the guard against the list going stale: adding a workflow, or adding
# a push/schedule trigger to a PR-only one, fails here until alert.yml matches.
check_coverage() {
    local expected actual
    # Not `alertable_workflow_names | sort -u`: a failure inside a pipeline would
    # be swallowed and read as "no workflows need watching", which is the
    # silent pass this whole guard exists to prevent. Capture, propagate, then
    # sort.
    expected=$(alertable_workflow_names) || return 2
    expected=$(sort -u <<<"$expected")
    actual=$(watched_workflow_names) || return 2
    actual=$(sort -u <<<"$actual")

    if [[ "$expected" == "$actual" ]]; then
        echo "alert.yml watches all $(wc -l <<<"$expected" | tr -d ' ') alertable workflows"
        return 0
    fi

    echo "alert.yml's workflow list is out of sync with .github/workflows/" >&2
    comm -23 <(echo "$expected") <(echo "$actual") | sed 's/^/  missing (add to alert.yml):  /' >&2
    comm -13 <(echo "$expected") <(echo "$actual") | sed 's/^/  stale (remove, CI-only):    /' >&2
    return 1
}

# Names of cron and publishing workflows.
#
# The YAML is parsed rather than pattern-matched. GitHub accepts `on:` as a
# block map, block sequence, flow sequence or bare scalar, any of which may wrap
# across lines, and it runs both .yml and .yaml. A matcher covering only some of
# those shapes reports "no non-PR triggers" for a workflow it did not actually
# read, which is the silent gap this guard exists to close. bun is already a
# hard dependency (baseDeps in flake.nix, `bun install` in CI), so its YAML parser
# costs nothing new. Bun parses a bare `on:` key as boolean true (YAML 1.1), so
# both readers below fall back from `doc.on` to `doc.true`.
#
# A workflow with no `name:` is an error, not a skip: GitHub falls back to the
# file path, which alert.yml cannot reference, and skipping it would put the
# workflow past this check unwatched.
alertable_workflow_names() {
    local f files=()
    shopt -s nullglob
    for f in "$WORKFLOWS_DIR"/*.yml "$WORKFLOWS_DIR"/*.yaml; do
        # alert.yml watches the others; watching itself would be a trigger loop.
        [[ "$(basename "$f")" =~ ^alert\.ya?ml$ ]] && continue
        files+=("$f")
    done

    printf "%s\n" "${files[@]}" | bun -e '
const files = (await Bun.stdin.text()).split("\n").filter(Boolean);
// PR and merge group events report their failure as a check on the PR itself, and
// workflow_call runs inside the run that called it, so a workflow triggered
// only by these needs no entry.
const UNWATCHED = new Set(["pull_request", "pull_request_target", "merge_group", "workflow_call"]);
// These workflows validate branches or run an agent on request; none publishes.
// Queue builds merge groups and the main candidate, reporting its verdict on the commit.
// A Queue (pull request) dispatch only reports the skipped merge queue context on a branch head.
// QUIC interop runs on a schedule only as a call from Nightly signal.
const CI_ONLY = new Set(["Platform", "QUIC interop", "Quest", "Queue", "Queue (pull request)", "Runner VM"]);
const names = [];
for (const file of files) {
    const doc = Bun.YAML.parse(await Bun.file(file).text());
    if (doc === null || typeof doc !== "object" || Array.isArray(doc)) {
        console.error("alert.sh: " + file + " is not a YAML mapping");
        process.exit(2);
    }
    const on = doc.on ?? doc.true;
    let triggers;
    if (typeof on === "string") triggers = [on];
    else if (Array.isArray(on)) triggers = on;
    else if (on !== null && typeof on === "object") triggers = Object.keys(on);
    else {
        console.error("alert.sh: cannot read the on: value of " + file);
        process.exit(2);
    }
    if (!triggers.some((t) => !UNWATCHED.has(t))) continue;

    const name = doc.name;
    if (typeof name !== "string" || name.trim() === "") {
        console.error("alert.sh: " + file + " has no top-level name:, so alert.yml cannot reference it");
        process.exit(2);
    }
    if (CI_ONLY.has(name.trim()) && !triggers.includes("schedule")) continue;
    names.push(name.trim());
}
if (names.length) console.log(names.join("\n"));
'
}

# Names listed under alert.yml's `on.workflow_run.workflows:`.
watched_workflow_names() {
    ALERT_YML="$WORKFLOWS_DIR/alert.yml" bun -e '
const doc = Bun.YAML.parse(await Bun.file(Bun.env.ALERT_YML).text());
const list = (doc?.on ?? doc?.true)?.workflow_run?.workflows;
if (!Array.isArray(list)) {
    console.error("alert.sh: alert.yml has no on.workflow_run.workflows list");
    process.exit(2);
}
// GitHub reads each entry as a glob, so a literal name like "C++" is an invalid
// pattern and GitHub refuses to load alert.yml at all: every watched run then
// spawns a startup failure instead of an alert. Name workflows without these.
const glob = list.filter((name) => /[*?+\[\]!]/.test(name));
if (glob.length) {
    console.error("alert.sh: glob characters in alert.yml workflow names: " + glob.join(", "));
    process.exit(2);
}
if (list.length) console.log(list.join("\n"));
'
}

case "${1:-}" in
    discord) discord ;;
    issue) issue ;;
    check-coverage) check_coverage ;;
    *)
        echo "Usage: $0 {discord|issue|check-coverage}" >&2
        exit 1
        ;;
esac
