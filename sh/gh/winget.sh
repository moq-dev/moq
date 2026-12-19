#!/usr/bin/env bash
#
# WinGet release steps for .github/workflows/release-winget.yml.
# Usage:
#   winget.sh dry-run   Verify the release has a Windows installer; submit nothing.
#   winget.sh sync      Fast-forward the token owner's winget-pkgs fork.
#
# Environment (dry-run):
#   GH_TOKEN, GITHUB_REPOSITORY   Read the release.
#   TAG, IDENTIFIER, VERSION      What would be submitted.
#   INSTALLERS_REGEX              Asset names the submission matches.
#
# Environment (sync):
#   GH_TOKEN      WINGET_TOKEN: a classic PAT with `public_repo` and `workflow`.
#   GITHUB_OUTPUT Receives `user=<fork owner>`.
#
# Each failure prints a GitHub annotation titled by what failed, so a sync
# failure never reads as a manifest-submission failure.

set -euo pipefail

UPSTREAM=microsoft/winget-pkgs
BRANCH=master

fail() {
    echo "::error title=$1::$2"
    exit 1
}

dry_run() {
    : "${TAG:?}" "${IDENTIFIER:?}" "${VERSION:?}" "${INSTALLERS_REGEX:?}" "${GITHUB_REPOSITORY:?}"
    local names matched
    names=$(gh release view "$TAG" --repo "$GITHUB_REPOSITORY" --json assets --jq '.assets[].name')
    matched=$(grep -E -e "$INSTALLERS_REGEX" <<<"$names" || true)
    if [[ -z "$matched" ]]; then
        echo "Available assets:" >&2
        echo "$names" >&2
        fail "WinGet dry run failed" "No asset on $TAG matches $INSTALLERS_REGEX"
    fi
    echo "Dry run OK. Would submit $IDENTIFIER $VERSION with installer(s):"
    echo "$matched"
}

sync() {
    : "${GH_TOKEN:?}" "${GITHUB_OUTPUT:?}"
    local title="WinGet fork sync failed"
    local response user scopes compare
    # --include prints the response headers, then the --jq result last.
    response=$(gh api --include user --jq .login | tr -d '\r') || fail "$title" "Could not read the WINGET_TOKEN owner."
    user=$(tail -n 1 <<<"$response")
    scopes=$(sed -n 's/^[Xx]-[Oo][Aa]uth-[Ss]copes://p' <<<"$response" | tr -d '[:space:]')
    # winget-pkgs changes its own workflows, and GitHub refuses to move a fork
    # branch onto commits that touch `.github/workflows/` without `workflow`
    # (classic `repo` includes `public_repo`).
    if [[ ",$scopes," != *",workflow,"* ]] || [[ ",$scopes," != *",public_repo,"* && ",$scopes," != *",repo,"* ]]; then
        fail "$title" "WINGET_TOKEN (owner $user) needs classic scopes public_repo and workflow; it has: ${scopes:-none}."
    fi
    echo "user=$user" >>"$GITHUB_OUTPUT"

    local fork="$user/winget-pkgs" ahead behind
    compare=$(gh api "repos/$UPSTREAM/compare/$BRANCH...$user:winget-pkgs:$BRANCH" \
        --jq '"\(.ahead_by) \(.behind_by)"') || fail "$title" "Could not compare $fork:$BRANCH with $UPSTREAM."
    read -r ahead behind <<<"$compare"
    # Syncing a fork with its own commits would merge rather than fast-forward;
    # leave those commits for a person to keep or drop.
    if [[ "$ahead" != 0 ]]; then
        fail "$title" "$fork:$BRANCH has $ahead commit(s) not in $UPSTREAM; refusing to merge over them."
    fi
    if [[ "$behind" == 0 ]]; then
        echo "$fork:$BRANCH is up to date with $UPSTREAM."
        return
    fi

    local merge_type
    merge_type=$(gh api --method POST "repos/$fork/merge-upstream" -f branch="$BRANCH" --jq .merge_type) ||
        fail "$title" "GitHub refused to fast-forward $fork:$BRANCH by $behind commit(s); see the error above."
    # `none`: another tag's run synced the shared fork first.
    case "$merge_type" in
        fast-forward) echo "Fast-forwarded $fork:$BRANCH by $behind commit(s)." ;;
        none) echo "$fork:$BRANCH was already synced by another run." ;;
        *) fail "$title" "GitHub synced $fork:$BRANCH by '$merge_type', not a fast-forward." ;;
    esac
}

case "${1:-}" in
    dry-run) dry_run ;;
    sync) sync ;;
    *)
        echo "usage: $0 dry-run|sync" >&2
        exit 2
        ;;
esac
