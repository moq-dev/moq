#!/usr/bin/env bash
#
# Publish and tag crates, then propose the next release: `just rs release`.
# Publishing comes first so merged versions aren't proposed again. It builds no tarball:
# `just rs verify-packages` must pass first.

set -euo pipefail

# A failed run may have published crates without tagging them, so tag before giving up.
status=0
release-plz release --no-verify --git-token "$GITHUB_TOKEN" || status=$?
python3 sh/rs/release-tags.py || status=$((status ? status : $?))
((status == 0)) || exit "$status"

release-plz release-pr --git-token "$GITHUB_TOKEN"
