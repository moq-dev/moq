#!/usr/bin/env bash
# Prove kuic's receive loop never drops a decoded `Frame` outside unwinding: in
# `Conn::process_payload`'s MIR, no drop outside a cleanup block may start from
# a local of type `frame::Frame`. Such a drop means some variant that needs
# dropping reaches the end of the loop body unmoved, and then every frame calls
# `Frame`'s drop glue (see `frame::Frame`'s doc). Drop elaboration happens in
# MIR, so an unoptimized build shows it.
#
# usage: frame-drop.sh
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi

cd "$(git rev-parse --show-toplevel)"

# Only kuic gets `--emit`, which cargo hashes into an artifact of its own, so
# the gate's other kuic builds stay fresh. With no path, rustc writes the MIR
# beside that artifact's `.rmeta`, so the arguments, and the artifact, stay the
# same from run to run, and a fresh build keeps the MIR it last wrote.
rmeta=$(cargo rustc --locked -p kuic --lib --message-format=json-render-diagnostics -- --emit mir |
    jq --binary -r 'select(.reason == "compiler-artifact" and .target.name == "kuic") | .filenames[] | gsub("\\\\"; "/") | select(endswith(".rmeta"))')
mir=$(dirname "$rmeta")/$(basename "$rmeta" .rmeta | sed 's/^lib//').mir
if [[ ! -f $mir ]]; then
    echo "error: kuic's build left no MIR at $mir; rerun after \`cargo clean -p kuic\`" >&2
    exit 1
fi

# rustc prints the body as `fn connection::<impl at ...>::process_payload(...) {`,
# each local as `let [mut] _N: frame::Frame;`, each block as `bbN: {` or
# `bbN (cleanup): {`, and each drop as `drop(PLACE) -> ...` with PLACE rooted at
# one local, such as `((_31 as Ack).0: frame::Ack)`.
awk '
    /^fn .*::process_payload\(/ { inside = 1; found = 1; next }
    !inside { next }
    /^}/ { inside = 0; next }
    match($0, /let (mut )?_[0-9]+: frame::Frame;/) {
        decl = substr($0, RSTART, RLENGTH)
        sub(/^let (mut )?/, "", decl); sub(/:.*/, "", decl)
        frames[decl] = 1
        nframes++
        next
    }
    /^ +bb[0-9]+( \(cleanup\))?: \{/ { cleanup = ($0 ~ /\(cleanup\)/); next }
    /drop\(/ { ndrops++ }
    !cleanup && match($0, /drop\([^_]*_[0-9]+/) {
        root = substr($0, RSTART, RLENGTH)
        sub(/^drop\([^_]*/, "", root)
        if (root in frames) { sub(/^ +/, ""); bad = bad "\n  " $0 }
    }
    END {
        if (!found) {
            print "error: no Conn::process_payload in kuic'"'"'s MIR; update sh/rs/frame-drop.sh" > "/dev/stderr"
            exit 1
        }
        # The body always drops something, if only while unwinding, so finding no
        # drop at all means the printer changed.
        if (!nframes || !ndrops) {
            print "error: no local of type frame::Frame, or no drop, in kuic'"'"'s process_payload MIR; update sh/rs/frame-drop.sh" > "/dev/stderr"
            exit 1
        }
        if (bad != "") {
            print "error: kuic'"'"'s process_payload drops a decoded Frame outside unwinding:" bad > "/dev/stderr"
            print "Move each variant that needs dropping out in an arm of its own, unconditionally (see frame::Frame)." > "/dev/stderr"
            exit 1
        }
        print "kuic: process_payload drops no Frame outside unwinding"
    }
' "$mir"
