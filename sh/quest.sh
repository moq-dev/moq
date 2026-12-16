#!/usr/bin/env bash
# Resolve quest for repository gates and local reviews.
set -euo pipefail

if [[ -n ${ALLOW_HOST_TOOLCHAIN:-} || $OSTYPE == msys || $OSTYPE == cygwin ]]; then
    root=$(cd "${BASH_SOURCE[0]%/*}/.." && pwd)
    pin=$(bun -e 'console.log((await Bun.file(process.argv[1]).json()).nodes.quest.locked.rev)' "$root/flake.lock") || pin=unavailable
    if ! executable=$(command -v quest); then
        printf 'quest not found on PATH for the host toolchain; repository pin: %s\n' "$pin" >&2
        exit 127
    fi
    version=$(quest --version) || version=unavailable
    printf 'Host quest: %s at %s; repository pin: %s (build identity unverified)\n' "$version" "$executable" "$pin" >&2
fi
exec quest "$@"
