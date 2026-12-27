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

case "${1:-}" in
    discord) discord ;;
    issue | gate) exec bun "$SCRIPT_DIR/alert.ts" "$@" ;;
    check-coverage) bun "$SCRIPT_DIR/alert.ts" ;;
    *)
        echo "Usage: $0 {discord|issue|gate|check-coverage}" >&2
        exit 1
        ;;
esac
