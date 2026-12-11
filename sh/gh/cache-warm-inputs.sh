#!/usr/bin/env bash
# Whether a push changed anything cache.yml's warm job builds or publishes: reads the push's
# changed paths on stdin and exits 0 when any is an input, else 1.
#
# The dev shell is flake.nix, flake.lock, and what nix/ imports; @moq/libav is js/libav/. The
# rest is the job's own machinery, so editing it republishes. Crate sources are not inputs:
# the runtime job publishes those on every push.
set -euo pipefail

grep -Eq '^(flake\.(nix|lock)$|nix/|js/libav/|infra/nix/|sh/gh/cache(-warm-inputs)?\.sh$|\.github/(workflows/cache\.yml$|actions/(nix|just)/|justfile$))'
