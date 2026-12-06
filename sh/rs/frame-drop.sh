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

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi

cd "$(git rev-parse --show-toplevel)"
mir=$(mktemp)
trap 'rm -f "$mir"' EXIT

# Only kuic gets `--emit`, so its dependencies build as usual. The extra flag
# changes kuic's fingerprint, so a target dir of its own keeps the gate's other
# builds from rebuilding kuic and its dependents after this one.
cargo rustc --locked --target-dir "${CARGO_TARGET_DIR:-$PWD/target}/frame-drop" -p kuic --lib -- --emit "mir=$mir"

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
        if (!nframes) {
            print "error: no local of type frame::Frame in kuic'"'"'s process_payload MIR; update sh/rs/frame-drop.sh" > "/dev/stderr"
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
