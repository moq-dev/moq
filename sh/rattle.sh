#!/usr/bin/env bash
# Check the Rattle crates under rattle/ with the pinned `snek`, without credentials: that
# the Rust they port is what their ported.txt pins, that the public store has the MIR each commits the hash of, and, where `snek` proves (x86-64 and
# ARM64 Linux and ARM64 macOS), that the crates prove and their committed records match.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
# shellcheck source-path=SCRIPTDIR source=jq.sh
source sh/jq.sh

# The dev shell takes `snek` from flake.lock and other hosts from .github/actions/snek,
# which reads snek.toml, so both have to name one release.
read -r tag rev < <(jq --binary -r '.nodes[.nodes.root.inputs.rattle2] | "\(.original.ref) \(.locked.rev)"' flake.lock)
if ! grep -qxF "pins = { \"$tag\" = \"$rev\" }" snek.toml; then
    echo "error: flake.lock pins rattle2 to $tag ($rev), but [upstream.snek] in snek.toml does not; bump both together" >&2
    exit 1
fi

# A port is only as good as the Rust it was read from, so an edit there has to reach it.
stale=
for ported in rattle/*/ported.txt; do
    while read -r pinned path; do
        now=$(git hash-object "$path")
        [[ "$now" != "$pinned" ]] || continue
        echo "error: $path is not what ${ported%/*} ports; carry its changes over, then pin $now in $ported" >&2
        stale=1
    done <"$ported"
done
[[ -z "$stale" ]] || exit 1

snek --version
snek fetch
snek upload --check

# Exits with 1 where this host only fetches, and with anything else if it broke.
prove=0
snek toolchain --can-prove || prove=$?
case "$prove" in
    0)
        snek toolchain
        snek prove --check
        ;;
    1) echo "rattle: this host fetches MIR but cannot prove it" ;;
    *) exit "$prove" ;;
esac
