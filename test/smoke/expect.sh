#!/usr/bin/env bash
# Fail unless the installed moq-relay or moq is at least the version a release tag
# names, so a registry still serving an older package cannot pass for the release.
# A newer version is fine: a later release can land first.
#
# Usage: expect.sh <moq-relay|moq-cli|moq-gst>-v<version>
# Reads the binaries smoke.sh runs: RELAY_BIN and CLI_BIN, else PATH. smoke.sh
# downloads the moq-gst plugin itself, so for that tag this checks the release it picks.
set -euo pipefail

tag="${1:-}"
[[ $# -eq 1 && "$tag" =~ ^(moq-relay|moq-cli|moq-gst)-v([0-9]+\.[0-9]+\.[0-9]+)$ ]] || {
    echo "usage: $0 <moq-relay|moq-cli|moq-gst>-v<version>, got '$tag'" >&2
    exit 2
}
crate=${BASH_REMATCH[1]}
want=${BASH_REMATCH[2]}

case "$crate" in
    moq-relay) reported=$("${RELAY_BIN:-moq-relay}" --version) ;;
    moq-cli) reported=$("${CLI_BIN:-moq}" --version) ;;
    moq-gst) reported=$("$(dirname "${BASH_SOURCE[0]}")/release.sh" moq-gst-v | jq -r .tag_name) ;;
esac
# `moq 1.2.3` or `moq-gst-v1.2.3`, on the first line.
[[ "${reported%%$'\n'*}" =~ (^|[ v])([0-9]+\.[0-9]+\.[0-9]+)$ ]] || {
    echo "error: no version in what $crate reports: $reported" >&2
    exit 1
}
got=${BASH_REMATCH[2]}

if [[ "$(printf '%s\n' "$want" "$got" | sort -V | head -n 1)" != "$want" ]]; then
    echo "error: installed $crate $got is older than $tag: the channel does not serve the release yet" >&2
    exit 1
fi
echo "$crate $got satisfies $tag"
