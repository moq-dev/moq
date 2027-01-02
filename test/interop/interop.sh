#!/usr/bin/env bash
# Cross-language media interop test against THIS checkout.
#
# Unlike test/smoke (which installs each client from its
# public registry to catch packaging breakage), this builds every client from
# the workspace source. It proves the code in the tree interoperates across
# implementations before anything is published: a relay built from rs/moq-relay,
# clients built from rs/moq-cli, py/, go/, kt/, swift/, cpp/moq, js/, and rs/libmoq, all
# talking to each other. There's no apt/brew/npm/PyPI here, just
# cargo/bun/uv/go/gradle/swiftc/cmake/cc.
#
# It stands up a moq-relay, then for each publisher language publishes an H.264
# broadcast with an Opus tone per audio channel (the Rust CLI an AAC one too), and
# confirms every subscriber sees video and decodes that tone in every rendition,
# contiguous and in phase with its timestamps (see phase_checked), before the
# timeout (tone.py judges the decode; the browser judges its own playback). A
# publisher with its channels' tones swapped must then fail every subscriber's
# check. The browser subscriber
# also verifies rendered WebCodecs output and player pause/resume, then that a
# session the relay refuses hands Chromium the close code and reason.
#
# Every client dials with a token minted for its cell and verified by
# `moq auth serve`. Clients that print the grant the relay sent back over AUTH
# must report exactly what their token implies, and a final round per enforcing
# publisher mints a token that excludes its broadcast: the publisher must fail
# loud with Unauthorized and no subscriber may see data. AUTH is only on
# moq-lite-07, so those clients dial it alone while the rest keep their
# defaults, and the matrix also crosses versions through the relay.
#
# `--versions` reruns the matrix and the tails with every client pinned to one
# version per pass, such as each even moq-transport draft (`--versions ietf`).
set -euo pipefail

# Printing the selection builds and runs nothing, so it waits for no gate.
if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 && " $* " != *" --print-scope "* ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi

INTEROP_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$INTEROP_DIR/../.." && pwd)
CLIENTS="$INTEROP_DIR/clients"
# The native-JS subscriber. A released-compat run swaps in its own client, which runs
# against either the checkout's or the released packages (see compat/client.ts).
NATIVE_DIR="${INTEROP_COMPAT_CLIENT:-$CLIENTS/js-native}"
NATIVE_SCRIPT=subscribe.ts
[[ -z "${INTEROP_COMPAT_CLIENT:-}" ]] || NATIVE_SCRIPT=client.ts

# Run directory, reserved ports, and process-group ownership. See test/README.md.
# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$INTEROP_DIR/../lib/harness.sh"

# Captured before the parse below consumes it, so the rerun command carries every
# flag and every environment override this run was actually given.
RERUN="$(harness_env INTEROP_TIMEOUT INTEROP_FPS INTEROP_SIZE INTEROP_PORT INTEROP_PROFILE RELAY_BIN CLI_BIN INTEROP_SUB_MOQ INTEROP_VERSION INTEROP_COMPAT_CLIENT INTEROP_DECODE INTEROP_PUB_LIVE INTEROP_PUB_ANNEXB INTEROP_FETCH_DATA INTEROP_FETCH_TRACK)just test interop$(harness_argv "$@")"

PUBLISHERS="rust"
SUBSCRIBERS="rust"
WITH=""
PRINT_SCOPE=0
# The idle-out check and the finite-tail lanes guard this checkout's relay and clients. A
# run that swaps in other binaries or JS clients (the wire-compat lanes run released ones)
# can't be held to them: a released client may not close cleanly, a released relay names no
# connection when one closes, and the tail clients are built from this checkout only.
IN_TREE=1
if [[ -n "${RELAY_BIN:-}${CLI_BIN:-}${INTEROP_SUB_MOQ:-}${INTEROP_COMPAT_CLIENT:-}" ]]; then
    IN_TREE=0
fi
TIMEOUT="${INTEROP_TIMEOUT:-20}"
FPS="${INTEROP_FPS:-30}"
SIZE="${INTEROP_SIZE:-320x240}"
# Empty means "any reserved port"; INTEROP_PORT pins one instead.
PORT="${INTEROP_PORT:-}"
URL=""
KEY=""         # the HMAC key every cell's token is signed with (set once the relay's auth server starts)
METRICS_URL="" # the relay's internal /metrics, served only by an in-tree run's relay
NEGATIVE=0
MEDIA=0
MEDIA_CASES=""
MEDIA_ENGINES="chromium"
MEDIA_PUBLISHER="chromium"
TAIL_ONLY=0
FINISH_ONLY=0
SHARDING=auto
WIDE_MATRIX=0
# The versions the matrix runs on, one pass each. `auto` leaves every client its defaults,
# except the clients the harness reads a grant from, which offer $AUTH_VERSION alone. Any other
# entry pins every client in its pass to that version, and `ietf` expands to IETF_VERSIONS.
VERSIONS="auto"
IETF_VERSIONS="moq-transport-18,moq-transport-20,moq-transport-22"

# Cargo profile for the relay/cli/libmoq builds. Debug compiles faster, which is
# what an interop test wants; the workload (320x240@30) is trivial either way.
PROFILE="${INTEROP_PROFILE:-debug}"

# Binaries under test. Built from source below unless overridden to point at a
# prebuilt (mirrors test/smoke's RELAY_BIN/CLI_BIN escape hatch).
RELAY="${RELAY_BIN:-}"
MOQ="${CLI_BIN:-}"
# `--linger 0s` when the CLI takes it; see `build_cargo`.
CLI_LINGER=()

require_value() {
    # require_value <flag> "$@": the flag plus the rest of the argv. Ensures a
    # non-flag value follows, so `set -u` doesn't abort on a bare `--timeout`.
    if [[ $# -lt 2 || -z "${2:-}" || "$2" == -* ]]; then
        echo "error: $1 requires a value" >&2
        exit 2
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --publishers)
            require_value "$@"
            PUBLISHERS="$2"
            shift 2
            ;;
        --subscribers)
            require_value "$@"
            SUBSCRIBERS="$2"
            shift 2
            ;;
        # Add clients to both axes, skipping the publishers that don't exist (c, gst, js-native-*).
        --with)
            require_value "$@"
            WITH="$2"
            shift 2
            ;;
        # Print the selected axes and exit.
        --print-scope)
            PRINT_SCOPE=1
            shift
            ;;
        --timeout)
            require_value "$@"
            TIMEOUT="$2"
            shift 2
            ;;
        --negative)
            NEGATIVE=1
            shift
            ;;
        --finish)
            FINISH_ONLY=1
            shift
            ;;
        --tail)
            TAIL_ONLY=1
            shift
            ;;
        --parallel)
            SHARDING=parallel
            shift
            ;;
        --serial)
            SHARDING=serial
            shift
            ;;
        --versions)
            require_value "$@"
            VERSIONS="$2"
            shift 2
            ;;
        --media)
            MEDIA=1
            shift
            ;;
        --media-cases)
            require_value "$@"
            MEDIA_CASES="$2"
            shift 2
            ;;
        --media-engines)
            require_value "$@"
            MEDIA_ENGINES="$2"
            MEDIA=1
            shift 2
            ;;
        --media-publisher)
            require_value "$@"
            MEDIA_PUBLISHER="$2"
            MEDIA=1
            shift 2
            ;;
        # Every client, or every one but GStreamer and the frozen bindings (Go, Kotlin,
        # Swift), which Nightly's --all covers. --timeout 30 gives headless Chromium
        # cold-start headroom; flags after either still override.
        --all | --active)
            WIDE_MATRIX=1
            PUBLISHERS="rust,python,cpp,js"
            SUBSCRIBERS="rust,python,cpp,js,js-native-node,js-native-bun,c"
            if [[ "$1" == --all ]]; then
                PUBLISHERS="rust,python,go,kt,swift,cpp,js"
                SUBSCRIBERS="rust,python,go,kt,swift,cpp,js,js-native-node,js-native-bun,c,gst"
            fi
            TIMEOUT=30
            shift
            ;;
        *)
            echo "unknown arg: $1" >&2
            exit 2
            ;;
    esac
done

IFS=',' read -r -a with <<<"$WITH"
for client in ${with[@]+"${with[@]}"}; do
    case "$client" in
        rust | python | go | kt | swift | cpp | js) [[ ",$PUBLISHERS," == *",$client,"* ]] || PUBLISHERS+=",$client" ;;
        c | gst | js-native-node | js-native-bun) ;;
        *)
            echo "error: unknown client '$client' in --with" >&2
            exit 2
            ;;
    esac
    [[ ",$SUBSCRIBERS," == *",$client,"* ]] || SUBSCRIBERS+=",$client"
done

if [[ -n "$MEDIA_CASES" && "$MEDIA" -ne 1 ]]; then
    echo "error: --media-cases requires --media" >&2
    exit 2
fi

if [[ "$NEGATIVE" -eq 1 || "$MEDIA" -eq 1 || "$TAIL_ONLY" -eq 1 ||
    "$FINISH_ONLY" -eq 1 || "$IN_TREE" -eq 0 || -n "${INTEROP_VERSION:-}" ]]; then
    if [[ "$SHARDING" == parallel ]]; then
        echo "error: --parallel requires an in-tree matrix and its tail lanes" >&2
        exit 2
    fi
elif [[ "$SHARDING" == auto && "$WIDE_MATRIX" -eq 1 && "${GITHUB_ACTIONS:-}" != true ]]; then
    SHARDING=parallel
fi

# Numeric guards so a fat-fingered --timeout / INTEROP_PORT fails clearly here
# instead of surfacing later as a cryptic `timeout` or relay-bind error.
[[ "$TIMEOUT" =~ ^[0-9]+(\.[0-9]+)?$ ]] || {
    echo "error: timeout must be a positive number (got '$TIMEOUT')" >&2
    exit 2
}
[[ -z "$PORT" || "$PORT" =~ ^[0-9]+$ ]] || {
    echo "error: port must be numeric (got '$PORT')" >&2
    exit 2
}

if [[ "$FINISH_ONLY" -eq 1 ]]; then
    if [[ "$NEGATIVE" -eq 1 || "$MEDIA" -eq 1 || "$TAIL_ONLY" -eq 1 || "$IN_TREE" -eq 0 ]]; then
        echo "error: --finish requires in-tree clients and is separate from --tail, --media, and --negative" >&2
        exit 2
    fi
fi

if [[ "$TAIL_ONLY" -eq 1 ]]; then
    if [[ "$NEGATIVE" -eq 1 || "$MEDIA" -eq 1 ]]; then
        echo "error: --tail, --media, and --negative are separate runs" >&2
        exit 2
    fi
    if [[ "$IN_TREE" -eq 0 ]]; then
        echo "error: --tail builds its clients from this checkout; drop the binary and client overrides" >&2
        exit 2
    fi
    PUBLISHERS="rust,js-native-node,js-native-bun"
    SUBSCRIBERS="$PUBLISHERS"
fi

# The media checks drive both roles from the browser client and never touch the matrix, so they
# pick their own axes rather than accepting --publishers / --subscribers.
if [[ "$MEDIA" -eq 1 ]]; then
    if [[ "$NEGATIVE" -eq 1 ]]; then
        echo "error: --media and --negative are separate runs" >&2
        exit 2
    fi
    PUBLISHERS="js"
    SUBSCRIBERS="js"
fi

if [[ ! "$MEDIA_ENGINES" =~ ^(chromium|firefox|webkit)(,(chromium|firefox|webkit))*$ ]]; then
    echo "error: media engines must be a comma-separated list of chromium,firefox,webkit" >&2
    exit 2
fi
IFS=',' read -r -a MEDIA_ENGINE_LIST <<<"$MEDIA_ENGINES"
# WebKit's publishing stays with the Safari work; Playwright's WebKit is not Safari.
if [[ ! "$MEDIA_PUBLISHER" =~ ^(chromium|firefox)$ ]]; then
    echo "error: the media publisher must be chromium or firefox" >&2
    exit 2
fi

IFS=',' read -r -a PUB_LIST <<<"$PUBLISHERS"
IFS=',' read -r -a SUB_LIST <<<"$SUBSCRIBERS"

if [[ "$VERSIONS" != auto ]] && [[ "$MEDIA" -eq 1 || "$NEGATIVE" -eq 1 || -n "${INTEROP_VERSION:-}" ]]; then
    echo "error: --versions applies to the matrix and the tails, not --media, --negative, or wire-compat" >&2
    exit 2
fi
# A version the relay does not offer could only fail its pass, so refuse it here.
VERSION_LIST=()
IFS=',' read -r -a requested <<<"$VERSIONS"
for version in "${requested[@]}"; do
    if [[ "$version" == ietf ]]; then
        IFS=',' read -r -a expanded <<<"$IETF_VERSIONS"
        VERSION_LIST+=("${expanded[@]}")
    elif [[ "$version" == auto ]] || grep -qx "    \"$version\"," "$INTEROP_DIR/interop.toml"; then
        VERSION_LIST+=("$version")
    else
        echo "error: unknown version '$version': use auto, ietf, or a version interop.toml offers" >&2
        exit 2
    fi
done
# The pass running now.
VERSION=auto

if [[ "$PRINT_SCOPE" -eq 1 ]]; then
    printf '%s\n' "publishers=$PUBLISHERS" "subscribers=$SUBSCRIBERS"
    exit 0
fi

needs() {
    # needs <lang>: true if <lang> appears in either list.
    local lang="$1" x
    for x in "${PUB_LIST[@]}" "${SUB_LIST[@]}"; do [[ "$x" == "$lang" ]] && return 0; done
    return 1
}

# True if any browser/native JS client is in play (they share one bun install).
needs_js() {
    needs js || needs js-native || needs js-native-node || needs js-native-bun
}

# Released-wire compatibility (compat.sh) pins one version and may run released
# binaries that predate AUTH, so it runs anonymous: it compares the wire, and the
# default matrix covers auth.
COMPAT=0
[[ -n "${INTEROP_VERSION:-}" ]] && COMPAT=1

# The clients that print the grant they received as an `auth granted` line. The
# binding clients read it through moq-ffi; libmoq's frozen ABI and
# GStreamer expose none, and the browser's shared connection keeps its session private.
# Grants are checked on $AUTH_VERSION, so only in the `auto` pass.
prints_grant() {
    [[ "$COMPAT" -eq 0 && "$VERSION" == auto ]] || return 1
    case "$1" in
        rust | python | go | kt | swift | cpp | js-native-node | js-native-bun) return 0 ;;
        *) return 1 ;;
    esac
}

# The publishers whose withholding the harness can read: each logs moq-net's error.
# The browser driver reports no session error.
enforces_grant() {
    [[ "$COMPAT" -eq 0 && "$VERSION" == auto ]] || return 1
    case "$1" in
        rust | python | go | kt | swift | cpp) return 0 ;;
        *) return 1 ;;
    esac
}

# The version every client offers alone in this pass, or nothing in the `auto` pass.
pinned_version() {
    [[ "$VERSION" == auto ]] || printf '%s' "$VERSION"
}

# The version a case reading a finished track's history pins in this pass, or nothing to skip it:
# a relay's copy over moq-lite-05/06 serves live media alone, so the `auto` pass pins lite-07.
history_version() {
    case "$VERSION" in
        auto) printf '%s' moq-lite-07 ;;
        moq-lite-05 | moq-lite-06) ;;
        *) printf '%s' "$VERSION" ;;
    esac
}

# The one version <lang> offers in this pass, or nothing for its defaults.
# shellcheck disable=SC2329  # reached from functions 'harness_spawn' invokes
cell_version() {
    if [[ "$VERSION" != auto ]]; then
        printf '%s' "$VERSION"
    elif [[ "$1" == rust ]] || prints_grant "$1"; then
        printf '%s' "$AUTH_VERSION"
    fi
}

# Set FLAGS to <lang>'s version flag in this pass, plus `--grant` for the binding clients when their grant is checked.
FLAGS=()
# shellcheck disable=SC2329  # reached from functions 'harness_spawn' invokes
client_flags() {
    local version
    version=$(cell_version "$1")
    FLAGS=()
    [[ -z "$version" ]] || FLAGS+=(--version "$version")
    case "$1" in
        python | go | kt | swift | cpp) ! prints_grant "$1" || FLAGS+=(--grant) ;;
    esac
}

harness_begin interop "$RERUN"
# Where the matrix and tail logs go: the run directory, or one of its own per pinned pass.
LOGS="$HARNESS_RUN"

# ── results ─────────────────────────────────────────────────────────────────
# Each mode is its own suite in the CI report.
SUITE=interop
[[ "$NEGATIVE" -eq 0 ]] || SUITE=interop-negative
[[ "$MEDIA" -eq 0 ]] || SUITE=media

# The lite drafts the finite-track drop lanes cross between Rust and Node. They read the track
# from group 0, which a relay's copy over moq-lite-05/06 cannot serve.
DROP_VERSIONS=(moq-lite-07)
# The lite drafts the compressed-track lanes cross: lite-07 carries the flag. They read from group 0
# too; the compressed catalog lanes cover a lite-06 reader of inflated bytes.
COMPRESS_VERSIONS=(moq-lite-07)
# The compressed catalog's concurrent readers: lite-07 carries the flag, and lite-06 and a
# moq-transport reader that does not offer FLATE share the relay's one inflated copy.
CATALOG_VERSIONS=(moq-lite-07 moq-lite-06 moq-transport-22)

# Every publisher in this checkout sends a tone per audio channel, and every subscriber decodes
# AUDIO_MS of it for tone.py (the browser: its page) to check against the publisher's list. This
# is the one place the tones are chosen. A stereo publisher sends a different tone per channel, so a
# channel swap fails too. A run that swaps in released CLIs or JS clients (the wire-compat lanes)
# checks audio only in its decoding media lanes, and the bindings' clients, which always check it,
# refuse to run in the rest.
AUDIO=1
[[ -z "${CLI_BIN:-}${INTEROP_SUB_MOQ:-}${INTEROP_COMPAT_CLIENT:-}" || "${INTEROP_DECODE:-0}" == 1 ]] || AUDIO=0
if [[ "$AUDIO" -eq 0 ]]; then
    for sub in "${SUB_LIST[@]}"; do
        case "$sub" in
            rust) ;;
            js-native-node | js-native-bun) [[ -n "${INTEROP_COMPAT_CLIENT:-}" ]] || sub_needs_audio="$sub" ;;
            *) sub_needs_audio="$sub" ;;
        esac
        if [[ -n "${sub_needs_audio:-}" ]]; then
            echo "error: the $sub subscriber always checks audio, which a run with CLI_BIN, INTEROP_SUB_MOQ, or INTEROP_COMPAT_CLIENT turns off without INTEROP_DECODE" >&2
            exit 2
        fi
    done
fi
AUDIO_MS=600
STEREO_TONE="440,660"
publisher_tone() {
    case "$1" in
        python | cpp) echo 440 ;;
        *) echo "$STEREO_TONE" ;;
    esac
}
# The wrong-tone control's publisher sends the stereo tone with its channels swapped.
SWAPPED_TONE="660,440"
# The audio renditions <lang> sends the tone in, by codec: the catalog codec up to its first `.`.
# Every subscriber decodes each one, the native ones to <prefix>.<codec>.{txt,pcm}. The wire-compat
# lanes send Opus alone: the released @moq/hang's libav fallback has no AAC decoder.
publisher_codecs() {
    case "$1" in
        rust) if [[ -n "${INTEROP_COMPAT_CLIENT:-}" ]]; then echo opus; else echo "opus,mp4a"; fi ;;
        *) echo opus ;;
    esac
}
# phase_checked <round> <subscriber> <codec>: whether tone.py also holds the tone's phase to the
# decode's timestamps, which fails a misapplied pre-skip. Every publisher's tone starts at
# timestamp zero except the browser's, which stamps its file from its own page clock, and a CLI_BIN
# whose fMP4 import restamps on arrival (INTEROP_PUB_LIVE=1: a released CLI's live import). The native-JS
# subscriber hands WebCodecs raw Opus without the OpusHead, as the player does, which keeps the
# pre-skip for the player to trim, and its libav fallback stamps milliseconds. GStreamer's AAC is
# skipped for its decoder: `faad`, which decodebin picks, drops the first frame's output and stamps
# the rest a frame early, so it reads the priming 1024 samples early whatever the timestamps say.
# shellcheck disable=SC2329  # reached from run_cell, which 'harness_spawn' invokes
phase_checked() {
    [[ "$1" != js* && ("$1" != rust || "${INTEROP_PUB_LIVE:-0}" != 1) && "$2" != js-native-* && ("$2" != gst || "$3" == opus) ]]
}

# Record a case for the CI report: `record <outcome> case=C [field=value...]` (see
# harness_result). Every session in a case dials the same relay with each client's own
# transport choice, and the version of its pass, unless compat.sh pins one for the whole run.
record() {
    harness_result "$1" suite="$SUITE" transport=auto version="${INTEROP_VERSION:-$VERSION}" "${@:2}"
}

# Call <action> <name> <media.ts args...> for each media run on <engine>. The planning
# pass and the real one share it, so they cannot disagree on which runs exist.
media_runs() {
    local action="$1" engine="$2" who="$2"
    local roles=(--publisher-engine "$MEDIA_PUBLISHER" --player-engine "$engine")
    # Chromium publishing keeps the names earlier reports used.
    [[ "$MEDIA_PUBLISHER" == chromium ]] || who="$MEDIA_PUBLISHER to $engine"
    if [[ -n "$MEDIA_CASES" ]]; then
        "$action" "$who: media cases: $MEDIA_CASES" "${roles[@]}" --cases "$MEDIA_CASES" --focused
        return
    fi
    "$action" "$who: media output + lifecycle" "${roles[@]}"
    "$action" "$who: control: frozen video" "${roles[@]}" --fault frozen-video --cases none --expect-fail "video progress"
    "$action" "$who: control: silent audio" "${roles[@]}" --fault silent-audio --cases none --expect-fail "audio tone"
    "$action" "$who: control: offset audio" "${roles[@]}" --fault audio-offset --cases none --expect-fail "audio/video sync"
    "$action" "$who: control: stalled video" "${roles[@]}" --fault stall-video --cases none --expect-fail "quality stall"
    "$action" "$who: control: leaked session" "${roles[@]}" --leak --cases detach --expect-fail "resource baseline"
    "$action" "$who: control: lagging latecomer" "${roles[@]}" --lag --cases late-join --expect-fail "late join reaches live"
    # Skipped where the publisher has no AAC encoder, which for Chromium is every Linux build.
    "$action" "$who: AAC publish and codec change" "${roles[@]}" --cases aac,audio-codec --focused
    # The native runs have no browser publisher, so only the default Chromium-publisher pass runs them.
    [[ "$MEDIA_PUBLISHER" == chromium ]] || return 0
    # The Rust CLI publishing the same pattern from ffmpeg (src/native.ts), so the player grades a
    # native importer's timestamps: one rendition per codec, switched between, then AAC alone.
    "$action" "$engine: native publisher: opus + AAC" --native opus,mp4a --player-engine "$engine" --cases audio-switch
    "$action" "$engine: native publisher: AAC" --native mp4a --player-engine "$engine" --cases none
    # The fixture's audio-offset fault as ffmpeg's -itsoffset: OFFSET_STEPS (4) steps of 200 ms.
    "$action" "$engine: control: native offset audio" --native opus --native-offset 0.8 --player-engine "$engine" --cases none --expect-fail "audio/video sync"
}

# The native media publisher: ffmpeg's rendering of the media QA pattern, in each of <codecs>, with
# the audio delayed <offset> seconds, imported by the Rust CLI as <broadcast>.
# shellcheck disable=SC2329  # reached from a function 'harness_spawn' invokes
run_native_media() {
    local codecs="$1" offset="$2" broadcast="$3" video audio connect
    video=$(cd "$CLIENTS/js" && bun src/native.ts video) || return 1
    audio=$(cd "$CLIENTS/js" && bun src/native.ts audio) || return 1
    rust_connect "$MEDIA_URL"
    ffmpeg_fmp4 "$audio" "$codecs" "$video" "$offset" |
        RUST_LOG="$CLI_LOG" "$MOQ" "${connect[@]}" --broadcast "$broadcast" import --max-age 5s ${CLI_LINGER[@]+"${CLI_LINGER[@]}"} fmp4
}

# shellcheck disable=SC2329  # invoked indirectly via media_runs
plan_media() {
    record "not run" case="$1" publisher="$(media_publisher "${@:2}")" subscriber=js
}

# The publisher a media run's <args> name: the Rust CLI for a native run, else the browser fixture.
# shellcheck disable=SC2329  # invoked indirectly via media_runs
media_publisher() {
    case " $* " in
        *" --native "* | *" --publisher native "*) echo rust ;;
        *) echo js ;;
    esac
}

# Record every case this run will reach as `not run`, before any build, so one the run
# never reaches still shows in the report. Mirrors the dispatch at the end of this file.
plan_cases() {
    local sub engine
    if [[ "$MEDIA" -eq 1 ]]; then
        for engine in "${MEDIA_ENGINE_LIST[@]}"; do media_runs plan_media "$engine"; done
        return
    fi
    if [[ "$NEGATIVE" -eq 1 ]]; then
        for sub in "${SUB_LIST[@]}"; do record "not run" case="no publisher" publisher=none subscriber="$sub"; done
        return
    fi
    for VERSION in "${VERSION_LIST[@]}"; do plan_pass; done
    VERSION=auto
}

# One version's share of plan_cases.
plan_pass() {
    local pub sub runtime version transport engine
    if [[ "$TAIL_ONLY" -eq 0 && "$FINISH_ONLY" -eq 0 ]]; then
        for pub in "${PUB_LIST[@]}"; do
            for sub in "${SUB_LIST[@]}"; do record "not run" case=media publisher="$pub" subscriber="$sub"; done
            [[ "$IN_TREE" -eq 0 ]] || record "not run" case="relay close" publisher="$pub"
            [[ "$VERSION" == auto ]] || record "not run" case="negotiated version" publisher="$pub"
            ! prints_grant "$pub" || record "not run" case=grant publisher="$pub"
        done
        for pub in "${PUB_LIST[@]}"; do
            enforces_grant "$pub" || continue
            for sub in "${SUB_LIST[@]}"; do record "not run" case=unauthorized publisher="$pub" subscriber="$sub"; done
            record "not run" case="withheld publisher" publisher="$pub"
        done
        if [[ "$AUDIO" -eq 1 && "$VERSION" == auto ]]; then
            for sub in "${SUB_LIST[@]}"; do record "not run" case="wrong tone" publisher=rust subscriber="$sub"; done
        fi
        if [[ "$VERSION" == auto ]] && needs js; then
            record "not run" case="refused session" subscriber=js
        fi
    fi
    [[ "$IN_TREE" -eq 1 ]] || return 0
    if [[ "$TAIL_ONLY" -eq 0 ]]; then
        for pub in "${PUB_LIST[@]}"; do
            for sub in "${SUB_LIST[@]}"; do record "not run" case=finish publisher="$pub" subscriber="$sub"; done
        done
    fi
    [[ "$FINISH_ONLY" -eq 0 ]] || return 0
    for pub in rust js-native-node js-native-bun; do
        [[ "$pub" == rust ]] || needs "$pub" || continue
        for sub in rust js-native-node js-native-bun; do
            [[ "$sub" == rust ]] || needs "$sub" || continue
            record "not run" case="CLI FETCH" publisher="$pub" subscriber="$sub"
        done
    done
    record "not run" case="late join" publisher=rust subscriber=rust
    record "not run" case=tail publisher=rust subscriber=rust
    for runtime in js-native-node js-native-bun; do
        needs "$runtime" || continue
        for sub in rust js-native-node js-native-bun; do
            [[ "$sub" == rust ]] || needs "$sub" || continue
            record "not run" case="CLI FETCH history" publisher="$runtime" subscriber="$sub"
        done
        record "not run" case="late join" publisher=rust subscriber="$runtime"
        record "not run" case="late join" publisher="$runtime" subscriber=rust
        record "not run" case=tail publisher=rust subscriber="$runtime"
        record "not run" case=tail publisher="$runtime" subscriber=rust
        if [[ "$VERSION" == moq-transport-* ]]; then
            record "not run" case=datagram publisher=rust subscriber="$runtime"
            record "not run" case=datagram publisher="$runtime" subscriber=rust
            record "not run" case="wire track status" publisher=rust subscriber="$runtime"
            record "not run" case=goaway publisher=rust subscriber="$runtime"
            [[ "$runtime" != js-native-bun ]] || record "not run" case=goaway publisher="$runtime" subscriber=rust
            record "not run" case="track status" publisher="$runtime" subscriber=rust
        fi
    done
    [[ "$VERSION" == auto ]] || return 0
    record "not run" case=lite07 publisher=rust subscriber=rust version=moq-lite-07
    for runtime in js-native-node js-native-bun; do
        needs "$runtime" || continue
        record "not run" case=lite07 publisher=rust subscriber="$runtime" version=moq-lite-07
        record "not run" case=lite07 publisher="$runtime" subscriber=rust version=moq-lite-07
    done
    record "not run" case=meta publisher=rust subscriber=rust version=moq-lite-07
    record "not run" case="datagram from moq-lite-07" publisher=rust subscriber=rust version=moq-transport-22
    for runtime in js-native-node js-native-bun; do
        needs "$runtime" || continue
        record "not run" case="datagram from moq-lite-07" publisher=rust subscriber="$runtime" version=moq-transport-22
        record "not run" case=meta publisher=rust subscriber="$runtime" version=moq-lite-07
        record "not run" case=meta publisher="$runtime" subscriber=rust version=moq-lite-07
        for version in "${COMPRESS_VERSIONS[@]}"; do
            record "not run" case=compress publisher=rust subscriber="$runtime" version="$version"
            record "not run" case=compress publisher="$runtime" subscriber=rust version="$version"
        done
        record "not run" case="compressed catalog" publisher=rust subscriber="$runtime"
        record "not run" case="hls grid" publisher="$runtime" subscriber=rust
        for transport in websocket webtransport; do
            record "not run" case="track replacement $transport" publisher="$runtime" subscriber="$runtime" version=moq-lite-07
        done
        if [[ "$COMPAT" -eq 0 ]]; then
            for transport in websocket webtransport; do
                record "not run" case="claims $transport" publisher="$runtime" subscriber="$runtime" version=moq-lite-07
            done
        fi
    done
    needs js-native-node || return 0
    for version in "${DROP_VERSIONS[@]}"; do
        record "not run" case=drop publisher=rust subscriber=js-native-node version="$version"
        record "not run" case=drop publisher=js-native-node subscriber=rust version="$version"
    done
}
plan_cases

TARGET_BASE="" # cargo target dir (resolved in require_tools)
EXAMPLES="$HARNESS_RUN/examples"
PY=""             # python interpreter with the workspace moq build (set in prepare)
C_INTEROP=""      # compiled C client binary (set in prepare)
GO_INTEROP=""     # compiled Go client binary (set in prepare)
CPP_INTEROP=""    # compiled C++ client binary (set in prepare)
GST_PLUGIN_DIR="" # dir holding the built moq-gst plugin (set in prepare)
BROKEN_LANGS=""   # clients whose source build failed

mark_broken() {
    # A client whose own toolchain or build fails fails only its own matrix cells
    # instead of aborting the whole run, so one broken binding still lets the rest
    # report. The Cargo clients build with the relay in build_cargo instead.
    BROKEN_LANGS="$BROKEN_LANGS $1"
    echo "  WARN  $1 client unavailable: $2"
}

is_broken() {
    local lang="$1" x
    for x in $BROKEN_LANGS; do [[ "$x" == "$lang" ]] && return 0; done
    return 1
}

have() { command -v "$1" >/dev/null 2>&1; }

require_tools() {
    # The relay, CLI, ffmpeg, and harness essentials are hard requirements. A
    # missing per-client toolchain (uv / bun / node / cc) just marks that client
    # broken in prepare, so it fails its own cells instead of the whole run.
    # Tail-only runs publish raw tracks, so they never encode with ffmpeg.
    local missing=() t tools=(cargo curl timeout)
    [[ "$TAIL_ONLY" -eq 1 ]] || tools+=(ffmpeg)
    for t in "${tools[@]}"; do
        have "$t" || missing+=("$t")
    done
    if [[ ${#missing[@]} -gt 0 ]]; then
        echo "error: missing required tools: ${missing[*]}" >&2
        exit 1
    fi
    # Resolve the cargo target dir once (honors a custom CARGO_TARGET_DIR, which
    # the self-hosted CI runner sets), so the built binaries and libmoq's header
    # are found wherever cargo actually writes them.
    TARGET_BASE=$(cargo metadata --format-version 1 --manifest-path "$WORKSPACE/Cargo.toml" --no-deps |
        sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
    [[ -n "$TARGET_BASE" ]] || {
        echo "error: could not resolve cargo target directory" >&2
        exit 1
    }
}

# Build every Cargo package the run needs in one call: moq-relay + moq-cli, the Rust
# interop clients, libmoq for the C client, and moq-gst for GStreamer. One call
# unifies their features, so each dependency compiles once instead of once per
# package. A failure here aborts: the relay is the spine of the test, and a Cargo
# client that fails to compile fails with the checkout, not its toolchain.
CARGO_JSON="" # the build's JSON messages, which alone name libmoq's moq.h
build_cargo() {
    local flag=() packages=() clients=() package args=()
    [[ "$PROFILE" == "release" ]] && flag=(--release)
    if [[ -n "$RELAY" && -n "$MOQ" ]]; then
        [[ -x "$RELAY" && -x "$MOQ" ]] || {
            echo "override binaries are not executable" >&2
            exit 1
        }
    else
        packages+=(moq-relay moq-cli)
        if [[ "$MEDIA" -eq 0 ]]; then
            clients=(interop-tail interop-catalog interop-audio interop-hls interop-control interop-goaway interop-goaway-client interop-finish interop-lite07)
        fi
        [[ -n "$RELAY" ]] || RELAY="$TARGET_BASE/$PROFILE/moq-relay"
        # The `moq-cli` crate ships its binary as `moq` (a `[[bin]]` override).
        [[ -n "$MOQ" ]] || MOQ="$TARGET_BASE/$PROFILE/moq"
    fi
    # The media feedback case parses `moq export echo` output into hang's typed snapshot, even
    # against override binaries.
    if [[ "$MEDIA" -eq 1 ]]; then
        clients=(interop-echo)
    fi
    # Compatibility runs observe with the staged JS packages, including released-only controls.
    if [[ -z "${INTEROP_COMPAT_CLIENT:-}" && "$MEDIA" -eq 0 && "$NEGATIVE" -eq 0 && "$TAIL_ONLY" -eq 0 && "$FINISH_ONLY" -eq 0 ]]; then
        clients+=(interop-ready)
    fi
    if [[ ${#clients[@]} -gt 0 ]]; then packages+=(moq-interop); fi
    if needs c && have_c; then packages+=(libmoq); fi
    if needs gst && [[ -z "$(gst_missing)" ]]; then packages+=(moq-gst); fi
    if [[ ${#packages[@]} -gt 0 ]]; then
        echo "building ${packages[*]} ($PROFILE)..."
        for package in "${packages[@]}"; do args+=(-p "$package"); done
        CARGO_JSON="$HARNESS_RUN/cargo-build.json"
        # ${arr[@]+...} guard: bash 3.2 (macOS /bin/bash) errors on "${flag[@]}" for
        # an empty (debug) array under `set -u`.
        (cd "$WORKSPACE" && cargo build --locked ${flag[@]+"${flag[@]}"} "${args[@]}" --message-format=json-render-diagnostics) >"$CARGO_JSON" || {
            echo "error: cargo build failed" >&2
            exit 1
        }
    fi
    harness_stage bin/moq-relay "$RELAY"
    harness_stage bin/moq "$MOQ"
    RELAY="$HARNESS_RUN/bin/moq-relay"
    MOQ="$HARNESS_RUN/bin/moq"
    # A CLI publisher ends on stdin EOF, after its subscribers are done, so it closes at once
    # rather than serving its finished broadcast for the default 30 s linger.
    CLI_LINGER=(--linger 0s)
    # TEMPORARY migration, delete this probe (keeping the flag) once the released CLI takes
    # `import --linger`: before it, an import lingers for its max-age (1-5 s here) and refuses it.
    if [[ "$IN_TREE" -eq 0 && "$("$MOQ" import --help 2>&1 || true)" != *--linger* ]]; then
        CLI_LINGER=()
    fi
    if [[ -n "${INTEROP_SUB_MOQ:-}" ]]; then
        harness_stage bin/moq-sub "$INTEROP_SUB_MOQ"
        INTEROP_SUB_MOQ="$HARNESS_RUN/bin/moq-sub"
    fi
    local client
    for client in ${clients[@]+"${clients[@]}"}; do
        harness_stage "examples/$client" "$TARGET_BASE/$PROFILE/$client"
    done
}

# Build the workspace Python packages as wheels (maturin builds rs/moq-ffi, hatchling
# the moq-rs wrapper) and install them into a venv in the run directory, so `import moq`
# resolves to this checkout rather than a PyPI wheel. The shared .venv is off limits: a
# concurrent run's `just py build` uninstalls the package there while this run's
# clients are importing it.
prepare_python() {
    have uv || {
        mark_broken python "uv not found"
        return
    }
    echo "building python client (workspace moq wheels)..."
    local venv="$HARNESS_RUN/py-venv" wheels="$HARNESS_RUN/py-wheels"
    # Without a named interpreter, uv may pick a user-level one that cannot start here.
    local python=()
    if have python3; then python=(--python "$(command -v python3)"); fi
    # maturin stages the bindings at a fixed path under the cargo target dir, so one
    # build at a time per target. Debug like the other clients; its build backend
    # defaults to release.
    if (cd "$WORKSPACE" &&
        harness_locked "$TARGET_BASE/.moq-test-maturin.lock" \
            env MATURIN_PEP517_ARGS="--profile dev --locked" \
            uv build --wheel --package moq-ffi --out-dir "$wheels" &&
        uv build --wheel --package moq-rs --out-dir "$wheels" &&
        uv venv ${python[@]+"${python[@]}"} "$venv" &&
        uv pip install --python "$venv/bin/python" --no-deps "$wheels"/*.whl) >"$HARNESS_RUN/py-build.log" 2>&1; then
        PY="$venv/bin/python"
    else
        mark_broken python "wheel build failed"
        sed 's/^/        /' "$HARNESS_RUN/py-build.log" >&2 || true
    fi
}

# Link the JS workspace (the interop clients are bun workspace members, so the
# @moq/* packages resolve to this checkout's source) and build the browser page.
prepare_js() {
    have bun || {
        for v in js js-native js-native-node js-native-bun; do needs "$v" && mark_broken "$v" "bun not found"; done
        return
    }
    # A staged released-compat client brings its own packages.
    if [[ -n "${INTEROP_COMPAT_CLIENT:-}" ]]; then
        [[ -f "$INTEROP_COMPAT_CLIENT/client.ts" ]] || {
            echo "missing staged compat client" >&2
            exit 1
        }
        return
    fi
    echo "installing js clients (workspace @moq/* via bun)..."
    if ! uv run --no-project python "$WORKSPACE/sh/js/install.py" frozen >"$HARNESS_RUN/js-install.log" 2>&1; then
        for v in js js-native js-native-node js-native-bun; do needs "$v" && mark_broken "$v" "bun install failed"; done
        sed 's/^/        /' "$HARNESS_RUN/js-install.log" >&2 || true
        return
    fi
    if needs js; then
        if ! (cd "$CLIENTS/js" && bun run check) >"$HARNESS_RUN/js-check.log" 2>&1; then
            mark_broken js "type check failed"
            sed 's/^/        /' "$HARNESS_RUN/js-check.log" >&2 || true
        # Into the run directory, where harness.ts serves it from: vite empties its output
        # first, so a shared dist/ vanishes under a concurrent run's page loads.
        elif ! (cd "$CLIENTS/js" && bunx vite build --outDir "$HARNESS_RUN/js-dist" --emptyOutDir) >"$HARNESS_RUN/js-vite.log" 2>&1; then
            mark_broken js "vite build failed"
            sed 's/^/        /' "$HARNESS_RUN/js-vite.log" >&2 || true
        fi
    fi
    if (needs js-native-node || needs js-native-bun) && ! (cd "$CLIENTS/js-native" && bun run check) >"$HARNESS_RUN/js-native-check.log" 2>&1; then
        for v in js-native-node js-native-bun; do needs "$v" && mark_broken "$v" "type check failed"; done
        sed 's/^/        /' "$HARNESS_RUN/js-native-check.log" >&2 || true
    fi
    if needs js-native-node && ! have node; then
        mark_broken js-native-node "node not found"
    fi
}

# Stage the Go modules from this checkout (sh/go/stage.sh builds moq-ffi for
# the host, regenerates the bindings, and wires the wrapper to them by replace),
# then build the interop client against that exact tree. The client is copied to a
# scratch dir first so the committed go.mod keeps its placeholder require; every
# dependency resolves to a local directory, so nothing hits the module proxy.
prepare_go() {
    have go || {
        mark_broken go "go not found"
        return
    }
    have uniffi-bindgen-go || {
        mark_broken go "uniffi-bindgen-go not found (see go/ffi/README.md)"
        return
    }
    echo "building go client (workspace moq-go via uniffi-bindgen-go)..."
    local staged ffi_pkg wrapper_pkg
    if ! staged=$(bash "$WORKSPACE/sh/go/stage.sh" --output "$HARNESS_RUN/go-stage" 2>"$HARNESS_RUN/go-stage.log"); then
        mark_broken go "sh/go/stage.sh failed"
        sed 's/^/        /' "$HARNESS_RUN/go-stage.log" >&2 || true
        return
    fi
    ffi_pkg=$(printf '%s\n' "$staged" | sed -n 1p)
    wrapper_pkg=$(printf '%s\n' "$staged" | sed -n 2p)
    GO_INTEROP="$HARNESS_RUN/go-interop"
    if ! bash "$CLIENTS/go/build.sh" "$ffi_pkg" "$wrapper_pkg" "$HARNESS_RUN/go-client" "$GO_INTEROP" >"$HARNESS_RUN/go-build.log" 2>&1; then
        mark_broken go "go build failed"
        sed 's/^/        /' "$HARNESS_RUN/go-build.log" >&2 || true
    fi
}

# Stage the Gradle project so binding generation and compilation can't race
# another run or a workspace Kotlin check.
prepare_kt() {
    echo "building Kotlin client (workspace kt/moq)..."
    local src="$HARNESS_RUN/kt-src"
    if ! (cd "$WORKSPACE" &&
        mkdir -p "$src"/{moq,moq-ffi,interop} &&
        cp kt/*.gradle.kts kt/gradle.properties "$src/" &&
        cp -R kt/moq/{build.gradle.kts,src} "$src/moq/" &&
        cp kt/moq-ffi/build.gradle.kts "$src/moq-ffi/" &&
        cp -R "$CLIENTS"/kt/{build.gradle.kts,src} "$src/interop/" &&
        bash sh/kt/generate.sh "$src" &&
        gradle -p "$src" :interop:installDist) >"$HARNESS_RUN/kt-build.log" 2>&1; then
        mark_broken kt "Kotlin build failed"
        sed 's/^/        /' "$HARNESS_RUN/kt-build.log" >&2 || true
    fi
}

prepare_swift() {
    echo "building Swift client (workspace swift/Sources/Moq)..."
    if ! (cd "$WORKSPACE" && bash "$CLIENTS/swift/build.sh" "$HARNESS_RUN/swift" "$TARGET_BASE/debug") >"$HARNESS_RUN/swift-build.log" 2>&1; then
        mark_broken swift "Swift build failed"
        sed 's/^/        /' "$HARNESS_RUN/swift-build.log" >&2 || true
    fi
}

# Build and install cpp/moq (cargo builds moq-ffi, uniffi-bindgen-cpp renders the
# bindings), then build the C++ client against the installed package with
# find_package(moq-cpp), the way an external project consumes it. Debug, like the
# rest of the run.
prepare_cpp() {
    local t
    for t in cmake uniffi-bindgen-cpp; do
        have "$t" || {
            mark_broken cpp "$t not found (see cpp/moq/README.md)"
            return
        }
    done
    echo "building c++ client (workspace cpp/moq via uniffi-bindgen-cpp + cmake)..."
    local build="$HARNESS_RUN/cpp-build" prefix="$HARNESS_RUN/cpp-prefix" config=Debug
    [[ "$PROFILE" == "release" ]] && config=Release
    if ! {
        cmake -S "$WORKSPACE/cpp/moq" -B "$build/package" -DCMAKE_BUILD_TYPE="$config" -DCMAKE_INSTALL_LIBDIR=lib &&
            cmake --build "$build/package" &&
            cmake --install "$build/package" --prefix "$prefix" &&
            cmake -S "$CLIENTS/cpp" -B "$build/client" -DCMAKE_BUILD_TYPE="$config" -DCMAKE_PREFIX_PATH="$prefix" &&
            cmake --build "$build/client"
    } >"$HARNESS_RUN/cpp-build.log" 2>&1; then
        mark_broken cpp "cmake build failed"
        sed 's/^/        /' "$HARNESS_RUN/cpp-build.log" >&2 || true
        return
    fi
    CPP_INTEROP="$build/client/cpp-interop"
}

# Compile the C subscriber against libmoq (the C staticlib + cbindgen header), which
# build_cargo built. cargo writes libmoq.a to the profile dir, and build.rs writes
# moq.h into its OUT_DIR, which only cargo's JSON messages name.
have_c() { have "${CC:-cc}"; }

prepare_c() {
    local cc="${CC:-cc}" out_dir header lib os_libs
    have_c || {
        mark_broken c "no C compiler ($cc) on PATH"
        return
    }
    echo "building c client (libmoq from the cargo build + cc)..."
    out_dir=$(grep '"reason":"build-script-executed"' "$CARGO_JSON" | grep -F '/libmoq#' |
        sed -n 's/.*"out_dir":"\([^"]*\)".*/\1/p' | tail -1) || true
    header="$out_dir/include/moq.h"
    lib="$TARGET_BASE/$PROFILE/libmoq.a"
    [[ -f "$header" && -f "$lib" ]] || {
        mark_broken c "libmoq artifacts missing ($header / $lib)"
        return
    }
    harness_stage c/include/moq.h "$header"
    harness_stage c/libmoq.a "$lib"
    # cargo can't inject libmoq.a's native deps into an external link, so read
    # them from the same list moq.pc and CMake use.
    local native_libs
    case "$(uname -s)" in
        Darwin) native_libs="$WORKSPACE/rs/libmoq/native-libs/apple.txt" ;;
        *) native_libs="$WORKSPACE/rs/libmoq/native-libs/linux.txt" ;;
    esac
    os_libs=()
    while read -r entry; do
        case "$entry" in
            '' | '#'*) continue ;;
            framework:*) os_libs+=(-framework "${entry#framework:}") ;;
            *) os_libs+=("-l$entry") ;;
        esac
    done <"$native_libs"
    C_INTEROP="$HARNESS_RUN/c-interop"
    if ! "$cc" "$CLIENTS/c/subscribe.c" -I"$HARNESS_RUN/c/include" "$HARNESS_RUN/c/libmoq.a" "${os_libs[@]}" -o "$C_INTEROP" >"$HARNESS_RUN/c-compile.log" 2>&1; then
        mark_broken c "cc compile failed"
        sed 's/^/        /' "$HARNESS_RUN/c-compile.log" >&2 || true
    fi
}

# Stage the moq-gst plugin build_cargo built and confirm it loads against the GStreamer in the
# environment. moqsrc links the host's libgstreamer, so this wants a real
# GStreamer with the core plugins (the nix devShell ships gstreamer + base/good;
# a bare shell without it marks gst unavailable). Sets GST_PLUGIN_DIR to the dir
# holding libgstmoq.{so,dylib}. Subscribe only: moqsink publishing needs an
# encoder + request-pad muxing this client doesn't drive.
# Why this host can't build or run the GStreamer client, or nothing when it can.
# moq-gst's sys crates find GStreamer through pkg-config, so a host with only the
# runtime tools is unavailable here rather than aborting the shared cargo build.
gst_missing() {
    if ! have gst-launch-1.0; then
        echo "gst-launch-1.0 not on PATH (needs a system GStreamer)"
    elif ! have gst-inspect-1.0; then
        echo "gst-inspect-1.0 not on PATH"
    elif ! pkg-config --exists 'gstreamer-1.0 >= 1.14' 'gstreamer-audio-1.0 >= 1.14' 2>/dev/null; then
        echo "GStreamer development files (gstreamer-1.0, gstreamer-audio-1.0 >= 1.14) not found by pkg-config"
    fi
}

prepare_gst() {
    local missing
    missing=$(gst_missing)
    [[ -z "$missing" ]] || {
        mark_broken gst "$missing"
        return
    }
    echo "checking gstreamer client (moq-gst plugin from the cargo build)..."
    local extension=so
    [[ "$(uname -s)" != Darwin ]] || extension=dylib
    harness_stage "gst/libgstmoq.$extension" "$TARGET_BASE/$PROFILE/libgstmoq.$extension"
    GST_PLUGIN_DIR="$HARNESS_RUN/gst"
    # Use the packaging smoke check's isolated discovery and factory assertions.
    if ! "$WORKSPACE/rs/moq-gst/smoke.sh" "$GST_PLUGIN_DIR" >"$HARNESS_RUN/gst-inspect.log" 2>&1; then
        mark_broken gst "moqsrc not exposed (plugin failed to load against this GStreamer)"
        sed 's/^/        /' "$HARNESS_RUN/gst-inspect.log" >&2 || true
        return
    fi
    # The audio check decodes through these, from the system's plugins.
    local factory
    for factory in decodebin opusdec audioconvert identity filesink; do
        GST_REGISTRY_1_0="$HARNESS_RUN/gst-run-registry.bin" gst-inspect-1.0 "$factory" >/dev/null 2>&1 || {
            mark_broken gst "GStreamer has no $factory"
            return
        }
    done
    for factory in fdkaacdec avdec_aac faad ""; do
        [[ -n "$factory" ]] || {
            mark_broken gst "GStreamer has no AAC decoder (fdkaacdec, avdec_aac, or faad)"
            return
        }
        GST_REGISTRY_1_0="$HARNESS_RUN/gst-run-registry.bin" gst-inspect-1.0 "$factory" >/dev/null 2>&1 && break
    done
}

# ── setup ───────────────────────────────────────────────────────────────────
prepare_clients() {
    require_tools
    build_cargo

    echo "relay:   $RELAY"
    echo "moq-cli: $MOQ"

    needs python && prepare_python
    needs go && prepare_go
    needs kt && prepare_kt
    needs swift && prepare_swift
    needs cpp && prepare_cpp
    needs_js && prepare_js
    needs c && prepare_c
    needs gst && prepare_gst
    return 0
}

# `moq auth serve` verifies every token this run mints against one fresh key.
# It answers only POST, so readiness is any HTTP reply.
start_auth() {
    harness_port auth
    AUTH_URL="http://127.0.0.1:${HARNESS_PORT}/"
    auth_up() { curl -s -o /dev/null --max-time 1 "$AUTH_URL"; }
    if auth_up; then
        echo "error: something is already listening on $AUTH_URL" >&2
        exit 1
    fi
    KEY="$HARNESS_RUN/key.jwk"
    "$MOQ" auth generate --out "$KEY"
    harness_spawn auth "$HARNESS_RUN/auth.log" "$MOQ" auth serve --listen "127.0.0.1:${HARNESS_PORT}" --key "$KEY"
    AUTH_PID="$HARNESS_PID"
    deadline=$((SECONDS + 30))
    until auth_up; do
        if ((SECONDS >= deadline)) || harness_exited "$AUTH_PID"; then
            echo "auth server never became ready" >&2
            sed 's/^/  auth: /' "$HARNESS_RUN/auth.log" >&2 || true
            exit 1
        fi
        sleep 0.05
    done
}

start_relay() {
    local port="$1"
    URL="http://127.0.0.1:${port}"
    if harness_probe "$URL/certificate.sha256"; then
        echo "error: something is already listening on $URL (stale relay?)" >&2
        exit 1
    fi
    echo "starting relay on 127.0.0.1:${port}..."
    # interop.toml is the source of truth; rewrite its ports into a scratch copy so the
    # committed file never has to be edited for a run.
    if [[ "$COMPAT" -eq 1 ]]; then
        # Anonymous, offering only the pinned version, which comes from the executable's
        # advertised CLI choices. Every supported relay reads the empty prefix as everything.
        sed -e "s|:4443\"|:${port}\"|g" -e '/^version = \[/,/^\]/d' -e 's|^url = "http://127.0.0.1:4440/"|public = ""|' \
            "$INTEROP_DIR/interop.toml" >"$HARNESS_RUN/relay.toml"
        sed -i "/\[listen\]/a version = [\"${INTEROP_VERSION}\"]" "$HARNESS_RUN/relay.toml"
        [[ "$(grep -c '^version = ' "$HARNESS_RUN/relay.toml")" == 1 && "$(grep -c '^public = ' "$HARNESS_RUN/relay.toml")" == 1 ]] || {
            echo "relay.toml needs exactly one pinned [listen] version and anonymous access" >&2
            exit 1
        }
    else
        sed -e "s|:4443\"|:${port}\"|g" -e "s|http://127.0.0.1:4440/|${AUTH_URL}|" \
            "$INTEROP_DIR/interop.toml" >"$HARNESS_RUN/relay.toml"
        # The compressed-catalog lane reads the relay's inflate counter from /metrics, which counts
        # only while stats are enabled.
        harness_port metrics
        METRICS_URL="http://127.0.0.1:${HARNESS_PORT}/metrics"
        printf '\n[internal]\nlisten = "127.0.0.1:%s"\n' "$HARNESS_PORT" >>"$HARNESS_RUN/relay.toml"
    fi
    # info stays the base, ahead of the inherited RUST_LOG so its own level still wins: a filter naming
    # only targets, such as quinn=debug, would otherwise silence every other warning, such as why the
    # relay refused a request. Connection spans and clean closes must survive an
    # inherited warn-only filter. The idle-out check reads its upstream subscribe and fetch starts; the
    # downstream ones record what each reader asked, so a reader starved after its resume shows its request.
    harness_spawn relay "$HARNESS_RUN/relay.log" env \
        "RUST_LOG=info,${RUST_LOG:+$RUST_LOG,}moq_relay::connection=info,moq_relay::relay=info,moq_net::lite::subscriber=debug,moq_net::lite::publisher=debug" \
        "$RELAY" "$HARNESS_RUN/relay.toml"
    if ! harness_ready "$URL/certificate.sha256" 30 "$HARNESS_PID"; then
        echo "relay never became ready" >&2
        sed 's/^/  relay: /' "$HARNESS_RUN/relay.log" >&2 || true
        exit 1
    fi
    harness_endpoint relay "$URL"
}

start_servers() {
    # Reserve the primary relay first so auth can't claim its requested port.
    harness_port relay "$PORT"
    PORT="$HARNESS_PORT"
    [[ "$COMPAT" -eq 1 ]] || start_auth
    start_relay "$PORT"
}

TIMINGS='wall=%3Rs user=%3Us sys=%3Ss'
TIMEFORMAT="interop builds: $TIMINGS"
time prepare_clients
TIMEFORMAT="interop startup: $TIMINGS"
time start_servers

# shellcheck source-path=SCRIPTDIR source=relay-log.sh
source "$INTEROP_DIR/relay-log.sh"

# ── tokens ──────────────────────────────────────────────────────────────────
# Print the relay URL carrying a fresh token; the arguments are `moq auth sign`'s
# (`--publish P`, `--subscribe S`). Compat runs anonymous, so it prints the bare URL.
token_url() {
    if [[ "$COMPAT" -eq 1 ]]; then
        printf '%s' "$URL"
        return
    fi
    local token
    token=$("$MOQ" auth sign --key "$KEY" "$@")
    printf '%s/?jwt=%s' "$URL" "$token"
}

# Set `connect` to moq-cli's arguments for <url>, moving a `?jwt=` token to
# `--connect-token` so it rides SETUP where the version carries one. The binding clients keep it
# in the URL, which covers the query form.
# shellcheck disable=SC2329  # invoked from the indirectly invoked publisher and subscriber
rust_connect() {
    case "$1" in
        *'?jwt='*) connect=(--connect "${1%%\?jwt=*}" --connect-token "${1#*\?jwt=}") ;;
        *) connect=(--connect "$1") ;;
    esac
}

# moq-cli logs each grant it receives over AUTH at debug, under `moq_net::auth`.
CLI_LOG="info,${RUST_LOG:+$RUST_LOG,}moq_net::auth=debug"

# The lite version with AUTH, which no client offers by default. The clients the
# harness reads a grant or a refusal from dial it. Compat dials its pinned version.
AUTH_VERSION="${INTEROP_VERSION:-moq-lite-07}"

# The `auth granted` line a token minted with at most one publish and one
# subscribe prefix implies. Every client that prints one dials $AUTH_VERSION,
# which carries AUTH, so a client that prints nothing never got its grant.
# Each prefix is a JSON string, so a `\` in one reads `\\`.
grant_line() {
    local publish="${1//\\/\\\\}" subscribe="${2//\\/\\\\}"
    publish="${publish:+\"$publish\"}" subscribe="${subscribe:+\"$subscribe\"}"
    printf 'auth granted publish=[%s] subscribe=[%s]' "$publish" "$subscribe"
}

# The last grant a client printed to <log>, with ANSI colour dropped and list
# separators normalized so the Rust and JS renderings compare equal.
reported_grant() {
    sed 's/\x1b\[[0-9;]*m//g' "$1" 2>/dev/null |
        grep -o 'auth granted publish=\[[^]]*\] subscribe=\[[^]]*\]' |
        tail -n 1 | sed 's/", "/","/g' || true
}

# Check that <lang>'s log reports <expected>; prints why not and fails otherwise.
check_grant() {
    local lang="$1" log="$2" expected="$3" got
    prints_grant "$lang" || return 0
    got=$(reported_grant "$log")
    [[ "$got" == "$expected" ]] && return 0
    echo "grant: got '${got:-nothing}', token implies '$expected'"
    return 1
}

# ── client dispatch ─────────────────────────────────────────────────────────
# Encode an endless H.264 Annex-B stream from a synthetic source to stdout.
# Paced with -re so the broadcast streams in real time until the reader closes.
# Baseline + repeat-headers re-emits SPS/PPS before every keyframe so a late
# subscriber (or the stream importer) can initialize without the first packet.
# shellcheck disable=SC2329  # reached from a function 'harness_spawn' invokes
ffmpeg_h264() {
    ffmpeg -hide_banner -loglevel error -re -f lavfi -i "testsrc=size=${SIZE}:rate=${FPS}" \
        -an -c:v libx264 -profile:v baseline -preset ultrafast -pix_fmt yuv420p \
        -x264-params "keyint=${FPS}:min-keyint=${FPS}:scenecut=0:repeat-headers=1" \
        -f h264 -
}

# An ffmpeg audio source playing <tone>: one 0.5-amplitude sine per channel, at 48 kHz.
# shellcheck disable=SC2329  # reached from a function 'harness_spawn' invokes
tone_source() {
    local hz tones exprs=() layout=mono
    IFS=',' read -r -a tones <<<"$1"
    for hz in "${tones[@]}"; do exprs+=("0.5*sin(2*PI*$hz*t)"); done
    [[ "${#exprs[@]}" -eq 1 ]] || layout=stereo
    local IFS='|'
    printf 'aevalsrc=%s:s=48000:c=%s' "${exprs[*]}" "$layout"
}

# ffmpeg_fmp4 <audio> <codecs> [video] [offset]: the Rust CLI's input, the same picture (or the
# lavfi <video>) plus the lavfi <audio> in each of <codecs> (see publisher_codecs), all in
# fragmented MP4, so its cells also cover moq-mux's fMP4 Opus and AAC import, and every
# subscriber's AAC decode. <offset> delays the audio by that many seconds.
# shellcheck disable=SC2329  # reached from a function 'harness_spawn' invokes
ffmpeg_fmp4() {
    local codec i=0 audio=() video="${3:-testsrc=size=${SIZE}:rate=${FPS}}" delay=()
    [[ -z "${4:-}" ]] || delay=(-itsoffset "$4")
    for codec in ${2//,/ }; do
        case "$codec" in
            opus) audio+=(-map 1:a "-c:a:$i" libopus "-b:a:$i" 128k) ;;
            mp4a) audio+=(-map 1:a "-c:a:$i" aac "-b:a:$i" 128k) ;;
            *)
                echo "error: ffmpeg_fmp4 cannot encode $codec" >&2
                return 1
                ;;
        esac
        i=$((i + 1))
    done
    ffmpeg -hide_banner -loglevel error -re -f lavfi -i "$video" \
        ${delay[@]+"${delay[@]}"} -re -f lavfi -i "$1" -map 0:v "${audio[@]}" \
        -c:v libx264 -profile:v baseline -preset ultrafast -pix_fmt yuv420p \
        -x264-params "keyint=${FPS}:min-keyint=${FPS}:scenecut=0" \
        -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000 -
}

# The browser's input: the picture and <tone> as a file it decodes and loops, H.264 beside 16-bit
# PCM so decoding it loses nothing. Not Chromium's fake devices: their timers skip a late 10 ms
# tick, and Web Audio then splices the tone without a timestamp gap whenever the runner is short
# of CPU. Ten seconds is a whole number of cycles of any whole-Hz tone and of video frames, so the
# loop is seamless.
# shellcheck disable=SC2329  # reached from a function 'harness_spawn' invokes
tone_media() {
    local media
    media="$HARNESS_RUN/tone-${1//,/-}.mov"
    [[ -f "$media" ]] || ffmpeg -hide_banner -loglevel error -f lavfi -i "testsrc=size=${SIZE}:rate=${FPS}:duration=10" \
        -f lavfi -i "$(tone_source "$1"):d=10" -c:v libx264 -profile:v baseline -preset ultrafast -pix_fmt yuv420p \
        -x264-params "keyint=${FPS}:min-keyint=${FPS}:scenecut=0" -c:a pcm_s16le "$media"
    printf '%s' "$media"
}

# The same binding executable handles live and finite media in both roles.
# shellcheck disable=SC2329  # reached from functions invoked by harness_spawn
binding_client() {
    case "$1" in
        python) BINDING=("$PY" "$CLIENTS/python/interop.py") ;;
        go) BINDING=("$GO_INTEROP") ;;
        kt) BINDING=("$HARNESS_RUN/kt-src/interop/build/install/interop/bin/interop") ;;
        swift) BINDING=("$HARNESS_RUN/swift/interop") ;;
        cpp) BINDING=("$CPP_INTEROP") ;;
    esac
}

# The publisher pipeline, run in a process group of its own by `harness_spawn`
# so reaping it takes ffmpeg with it. Every non-browser publisher consumes the
# same ffmpeg Annex-B stream on stdin; the client frames it (moq-cli / the FFI
# importers only frame-and-forward).
# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
run_publisher() {
    local lang="$1" broadcast="$2" url="$3" tone="$4"
    client_flags "$lang"
    case "$lang" in
        rust)
            # The CLI's own exit status, not that of the ffmpeg `stop_publisher` ends.
            # `stop_publisher` allows 10 s to close, so a finished import closes at once
            # (CLI_LINGER). The wire-compat FETCH lanes keep the video-only Annex-B input.
            local connect
            rust_connect "$url"
            if [[ "$AUDIO" -eq 1 ]]; then
                # The max-age caps every reader's max delay, so it covers the gap-checked
                # readers' 5 s. Each 1 s fragment lands as one burst, so with a 1 s
                # max-age the oldest group a joining reader is served goes stale as soon as the
                # next group lands, cutting it mid-read and failing the gap check.
                ffmpeg_fmp4 "$(tone_source "$tone")" "$(publisher_codecs rust)" | RUST_LOG="$CLI_LOG" "$MOQ" "${connect[@]}" --connect-version "$(cell_version rust)" \
                    --broadcast "$broadcast" import --max-age 5s ${CLI_LINGER[@]+"${CLI_LINGER[@]}"} fmp4 || return "${PIPESTATUS[1]}"
            else
                # INTEROP_PUB_ANNEXB names the Annex-B source for a released CLI, which calls it `avc3`.
                ffmpeg_h264 | RUST_LOG="$CLI_LOG" "$MOQ" "${connect[@]}" --connect-version "$(cell_version rust)" \
                    --broadcast "$broadcast" import --max-age 1s ${CLI_LINGER[@]+"${CLI_LINGER[@]}"} "${INTEROP_PUB_ANNEXB:-h264}" || return "${PIPESTATUS[1]}"
            fi
            ;;
        python | go | kt | swift | cpp)
            binding_client "$lang"
            ffmpeg_h264 | "${BINDING[@]}" publish --url "$url" --broadcast "$broadcast" --tone "$tone" ${FLAGS[@]+"${FLAGS[@]}"}
            ;;
        js-native)
            # exec, so the client leads the group and `stop_publisher` waits for its own close.
            exec bun "$INTEROP_COMPAT_CLIENT/client.ts" publish "$url" "$broadcast"
            ;;
        js)
            # Headless Chromium decodes the tone file and encodes its own H.264 and Opus
            # via WebCodecs (lazily, once a subscriber creates demand). exec, so the driver
            # leads the group and `stop_publisher` waits for its own close.
            local media
            media=$(tone_media "$tone")
            cd "$CLIENTS/js" && exec bun driver.ts publish \
                --url "$url" --broadcast "$broadcast" --media "$media" ${FLAGS[@]+"${FLAGS[@]}"}
            ;;
        *)
            echo "unknown publisher: $lang" >&2
            return 1
            ;;
    esac
}

# start_publisher <round> <lang> <broadcast> <url> [tone], logging to pub-<round>.log. The tone
# defaults to the one subscribers expect from <lang>. Sets global PUB_PID to the publisher's
# process group leader.
PUB_PID=""
start_publisher() {
    local round="$1" lang="$2" broadcast="$3" url="$4" tone="${5:-$(publisher_tone "$2")}"
    harness_spawn "pub-$round" "$LOGS/pub-$round.log" run_publisher "$lang" "$broadcast" "$url" "$tone"
    PUB_PID="$HARNESS_PID"
}

# Stop a publisher the way a real one ends, so it closes its session and the idle-out check
# below counts only real stalls. A stdin-fed client finishes once ffmpeg exits and its input
# ends; the browser driver and the native JS client close on SIGTERM. Whatever is still
# running after the wait is killed and fails an in-tree run. Sets global PUB_STATUS to its exit
# status, empty when it was killed.
PUB_STATUS=""
stop_publisher() {
    local pid="$1" lang="$2" deadline=$((SECONDS + 10))
    case "$lang" in
        # The leader alone: a SIGTERM to the group would reach Chromium too, which then exits
        # without closing its sessions.
        js | js-native) kill -TERM "$pid" 2>/dev/null || true ;;
        *) pkill -TERM -g "$pid" -x ffmpeg 2>/dev/null || true ;;
    esac
    while ! harness_exited "$pid" && ((SECONDS < deadline)); do
        sleep 0.1
    done
    if ! harness_exited "$pid"; then
        if [[ "$IN_TREE" -eq 1 ]]; then
            echo "  FAIL  publisher '$lang' was still running 10 s after it was stopped; killing it"
            record fail case="publisher stop" publisher="$lang" detail="still running 10 s after it was stopped"
            overall=1
        else
            # A released publisher may not close cleanly; see IN_TREE.
            echo "  WARN  publisher '$lang' was still running 10 s after it was stopped; killing it"
        fi
        PUB_STATUS=""
        harness_reap "$pid"
        return 0
    fi
    PUB_STATUS=0
    harness_wait "$pid" || PUB_STATUS=$?
}

# The relay log line the next connection starts on.
relay_next_line() {
    echo $(($(wc -l <"$HARNESS_RUN/relay.log") + 1))
}

# Run a native-JS subscriber and judge it by the "received N bytes" marker it
# prints, not its exit code. The @moq/web-transport NAPI addon can segfault
# during the runtime's exit teardown *after* a frame has arrived (an upstream bug
# under bun), which would turn a real success into a signal exit. The data path
# is what we test, so a printed marker is the verdict; the crash is swallowed.
# shellcheck disable=SC2329  # reached from a function 'harness_spawn' invokes
run_native() {
    local out
    out=$( (cd "$NATIVE_DIR" && "$@") 2>&1) || true
    printf '%s\n' "$out" >&2
    grep -q '^received ' <<<"$out"
}

# Write a track name and the group the compat client's live subscription saw on it to
# $HARNESS_RUN/<broadcast>.track. Extra args go to its subscribe (e.g. --track).
# shellcheck disable=SC2329  # reached from run_subscriber, which 'harness_spawn' invokes
observe_group() {
    local broadcast="$1"
    shift
    (cd "$INTEROP_COMPAT_CLIENT" && node client.ts subscribe --url "$URL" --broadcast "$broadcast" \
        --timeout "$TIMEOUT" --track-file "$HARNESS_RUN/$broadcast.track" "$@")
}

# The GStreamer subscriber with audio: moqsrc's video_0 must deliver a byte, and each of the
# <codecs> audio pads, audio_0 on, decodes through decodebin to <out>.<pad>.pcm while the log tracer
# records each pad's caps and each decoded buffer's timestamp and size where an identity passes it
# on. The tracer logs from the streaming thread before the data moves on, so whatever reached a file
# is in the trace; -v's notifications trail the data through the bus, can miss the interrupt, and drop
# and repeat buffers once two pads stream at once. Once enough of all has landed, an interrupt makes
# gst-launch stop the pipeline and close its session. Not with -e: moqsrc does not end its pads on
# an EOS sent into the pipeline. Each pad's log, trimmed to the buffers its file holds, becomes
# <out>.<codec>.txt beside <out>.<codec>.pcm, the layout tone.py reads, the codec named by the
# pad's caps. A 5 s max-delay, as the other gap-checked readers ask for, keeps a starved pipeline
# from skipping a group and failing the gap check.
# shellcheck disable=SC2329  # reached from run_subscriber, which 'harness_spawn' invokes
run_gst_audio() {
    local url="$1" broadcast="$2" out="$3" tone="$4" codecs="$5" tones renditions pid want deadline version i short
    local pads=()
    version=$(cell_version gst)
    IFS=',' read -r -a tones <<<"$tone"
    IFS=',' read -r -a renditions <<<"$codecs"
    # At 48 kHz, f32: a stop condition only. tone.py judges whatever rate and layout decoded.
    want=$((AUDIO_MS * 48 * 4 * ${#tones[@]}))
    # SECONDS counts whole seconds, so a fractional timeout rounds up rather than down to nothing.
    deadline=$((SECONDS + ${TIMEOUT%.*}))
    [[ "$TIMEOUT" != *.* ]] || deadline=$((deadline + 1))
    for i in "${!renditions[@]}"; do
        pads+=("s.audio_$i" ! decodebin "name=decode$i" ! audioconvert ! "audio/x-raw,format=F32LE,layout=interleaved"
            ! identity "name=frames$i" ! filesink "location=$out.$i.pcm" buffer-mode=2)
    done
    # gst-launch unescapes a `\` in a property value, so the name's are doubled to survive it.
    GST_PLUGIN_PATH_1_0="$GST_PLUGIN_DIR" GST_REGISTRY_1_0="$HARNESS_RUN/gst-run-registry.bin" \
        GST_TRACERS=log GST_DEBUG=GST_BUFFER:7,GST_EVENT:7 GST_DEBUG_NO_COLOR=1 GST_DEBUG_FILE="$out.trace" \
        gst-launch-1.0 moqsrc name=s url="$url" broadcast="${broadcast//\\/\\\\}" max-delay=5000 ${version:+connect-version="$version"} \
        s.video_0 ! filesink location="$out.video" buffer-mode=2 "${pads[@]}" >"$out.gst" 2>&1 &
    pid=$!
    while :; do
        short=0
        [[ -s "$out.video" ]] || short=1
        for i in "${!renditions[@]}"; do
            [[ "$(wc -c 2>/dev/null <"$out.$i.pcm" || echo 0)" -ge "$want" ]] || short=1
        done
        [[ "$short" -eq 1 ]] || break
        if ! kill -0 "$pid" 2>/dev/null || ((SECONDS >= deadline)); then
            kill -KILL "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
            echo "gst: no video or not enough audio within ${TIMEOUT}s"
            tail -n 20 "$out.gst"
            return 1
        fi
        sleep 0.1
    done
    kill -INT "$pid"
    # Shutdown shares the cell's budget, with the same 3 s grace `timeout -k 3` gives the others.
    while kill -0 "$pid" 2>/dev/null && ((SECONDS < deadline + 3)); do sleep 0.1; done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" || {
        echo "gst-launch did not stop cleanly on an interrupt"
        tail -n 20 "$out.gst"
        return 1
    }
    python3 - "$out" "${#renditions[@]}" <<'PYCODE'
import os, re, sys
out, pads = sys.argv[1], int(sys.argv[2])
trace = open(f"{out}.trace").read()

def caps(pad):
    found = re.search(rf'do_push_event_pre:<{pad}> .*?caps=\(caps\)"((?:[^"\\]|\\.)*)"', trace)
    assert found, f"no caps event on {pad} in the gst trace"
    return re.sub(r"\\(.)", r"\1", found[1])

for pad in range(pads):
    src = caps(f"s:audio_{pad}")
    if src.startswith("audio/x-opus,"):
        codec = "opus"
    elif src.startswith("audio/mpeg,") and "mpegversion=(int)4" in src:
        codec = "mp4a"
    else:
        raise SystemExit(f"audio_{pad} carries {src}, which this check does not name")
    decoded = caps(f"frames{pad}:src")
    rate = int(re.search(r"rate=\(int\)(\d+)", decoded)[1])
    channels = int(re.search(r"channels=\(int\)(\d+)", decoded)[1])
    # The pipeline stopped mid-stream, so the file may lack the last buffers the tracer logged.
    held, kept, lines = os.path.getsize(f"{out}.{pad}.pcm"), 0, [f"{rate} {channels}"]
    pushes = rf"do_push_buffer_pre:<frames{pad}:src> .*? pts (\d+):(\d+):([\d.]+), dts [^,]*, dur [^,]*, size (\d+)"
    for h, m, s, size in re.findall(pushes, trace):
        if kept + int(size) > held:
            break
        kept += int(size)
        pts = round((int(h) * 3600 + int(m) * 60 + float(s)) * 1_000_000)
        lines.append(f"{pts} {int(size) // (4 * channels)}")
    os.truncate(f"{out}.{pad}.pcm", kept)
    # Exclusive, so two pads of one codec fail rather than overwrite each other.
    with open(f"{out}.{codec}.txt", "x") as log:
        log.write("\n".join(lines) + "\n")
    os.rename(f"{out}.{pad}.pcm", f"{out}.{codec}.pcm")
PYCODE
}

# run_subscriber <lang> <broadcast> <url> [audio prefix] [tone] [codecs]: with $AUDIO, every
# subscriber but the browser also decodes $AUDIO_MS of each audio rendition to
# <audio prefix>.<codec>.{txt,pcm} for tone.py, and the browser checks <tone> itself in each of
# <codecs>.
# shellcheck disable=SC2329  # reached from a function 'harness_spawn' invokes
run_subscriber() {
    local lang="$1" broadcast="$2" url="$3" audio_out="${4:-}" tone="${5:-}" codecs="${6:-}" audio=()
    client_flags "$lang"
    if [[ "$AUDIO" -eq 1 ]]; then audio=(--audio-out "$audio_out" --audio-ms "$AUDIO_MS"); fi
    case "$lang" in
        rust)
            # moq-cli only handles SIGINT, so -k forces SIGKILL if it ignores the
            # SIGTERM that fires when no data arrives within the timeout.
            if [[ "${INTEROP_FETCH_TRACK:-0}" == 1 ]]; then
                # Discover the track from the decoded catalog, never today's naming
                # convention, and a group live demand is filling.
                observe_group "$broadcast" || return
                local track group binary index=0
                { read -r track && read -r group; } <"$HARNESS_RUN/$broadcast.track" || return
                # Both readers FETCH that group by its observed ID, which waits for it to finish.
                for binary in "$MOQ" "${INTEROP_SUB_MOQ:-$MOQ}"; do
                    timeout -k 3 "$TIMEOUT" "$binary" --connect "$URL" ${INTEROP_VERSION:+--connect-version "$INTEROP_VERSION"} \
                        --broadcast "$broadcast" fetch "$track" --group "$group" --json >"$HARNESS_RUN/$broadcast.$index.json" || return
                    index=$((index + 1))
                done
                python3 - "$HARNESS_RUN/$broadcast.0.json" "$HARNESS_RUN/$broadcast.1.json" <<'PYCODE'
import base64, json, sys
outputs=[]
sequence=None
for path in sys.argv[1:]:
    frames=[json.loads(line) for line in open(path)]
    assert frames, "FETCH returned no frames"
    payloads=[]
    for index, frame in enumerate(frames):
        payload=base64.b64decode(frame["payload"], validate=True)
        if sequence is None: sequence=frame["group"]
        assert frame["group"] == sequence and frame["frame"] == index and frame["size"] == len(payload), frame
        payloads.append(payload)
    outputs.append(payloads)
assert outputs[0] == outputs[1], "current/released FETCH changed the immutable group's payloads"
PYCODE
                return
            fi
            if [[ "${INTEROP_FETCH_DATA:-0}" == 1 ]]; then
                # The JS fixture writes one group on `data` once a subscriber wants it. A
                # live subscriber observes it; the reader then FETCHes it by that ID.
                observe_group "$broadcast" --track data || return
                local track group
                { read -r track && read -r group; } <"$HARNESS_RUN/$broadcast.track" || return
                timeout -k 3 "$TIMEOUT" "${INTEROP_SUB_MOQ:-$MOQ}" --connect "$URL" ${INTEROP_VERSION:+--connect-version "$INTEROP_VERSION"} \
                    --broadcast "$broadcast" fetch "$track" --group "$group" >"$HARNESS_RUN/$broadcast.fetch" || return
                [[ "$(cat "$HARNESS_RUN/$broadcast.fetch")" == "compat-fetch" ]]
                return
            fi
            if [[ "${INTEROP_DECODE:-0}" == 1 ]]; then
                # ffmpeg actually decodes the exported media; mux headers alone cannot pass. The
                # first $AUDIO_MS of audio from its first decoded sample (atrim, unlike -t, ignores
                # where video starts) lands in a WAV, and the encoder's input stats log each decoded
                # frame's timestamp and length for tone.py. The outputs are the verdict: a CLI may
                # exit on EPIPE with a plain error once ffmpeg has what it needs. The WAV cannot say
                # which codec it came from, so this takes a publisher of one audio rendition.
                # Keep demuxed PTS: Opus priming can start before zero, and FFmpeg's default
                # start-time shift would move the kept samples after their actual media time.
                if [[ "$codecs" == *,* ]]; then
                    echo "error: the ffmpeg decode reads one audio rendition, not $codecs" >&2
                    return 1
                fi
                (timeout -k 3 "$TIMEOUT" "${INTEROP_SUB_MOQ:-$MOQ}" --connect "$URL" \
                    ${INTEROP_VERSION:+--connect-version "$INTEROP_VERSION"} --broadcast "$broadcast" export fmp4 || [[ "$?" == 141 ]]) |
                    ffmpeg -hide_banner -loglevel error -copyts -i - \
                        -map 0:v:0 -frames:v 1 -f rawvideo -pix_fmt gray "$HARNESS_RUN/${broadcast//[^[:alnum:]._-]/-}.raw" \
                        -map 0:a:0 -af "atrim=duration=${AUDIO_MS}ms" -c:a pcm_f32le \
                        -stats_enc_pre "$audio_out.stats" -stats_enc_pre_fmt '{tb} {pts} {samp}' -f wav "$audio_out.wav"
                [[ -s "$HARNESS_RUN/${broadcast//[^[:alnum:]._-]/-}.raw" ]] || return
                python3 - "$audio_out" "$codecs" <<'PYCODE'
import struct, sys
out, codec = sys.argv[1:]
wav = open(f"{out}.wav", "rb").read()
assert wav[:4] == b"RIFF" and wav[8:12] == b"WAVE", "ffmpeg wrote no WAV"
pos, rate, pcm = 12, None, None
while pos + 8 <= len(wav):
    chunk, size = wav[pos : pos + 4], struct.unpack_from("<I", wav, pos + 4)[0]
    if chunk == b"fmt ":
        tag, channels, rate = struct.unpack_from("<HHI", wav, pos + 8)
        bits = struct.unpack_from("<H", wav, pos + 22)[0]
        assert (tag, bits) == (3, 32), f"WAV is not f32 (format {tag}, {bits} bits)"
    elif chunk == b"data":
        pcm = wav[pos + 8 : pos + 8 + size]
    pos += 8 + size + (size & 1)
assert rate and pcm is not None, "WAV has no fmt or data chunk"
lines = [f"{rate} {channels}"]
for line in open(f"{out}.stats"):
    tb, pts, samples = line.split()
    num, den = (int(v) for v in tb.split("/"))
    lines.append(f"{round(int(pts) * num * 1_000_000 / den)} {samples}")
open(f"{out}.{codec}.pcm", "xb").write(pcm)
open(f"{out}.{codec}.txt", "x").write("\n".join(lines) + "\n")
PYCODE
                return
            fi
            # The CLI has no PCM output, so moq-audio decodes the audio in a client of its own,
            # alongside the CLI so the cell stays within one timeout.
            local n connect audio_pid="" audio_status=0
            rust_connect "$url"
            if [[ "$AUDIO" -eq 1 ]]; then
                timeout -k 3 "$TIMEOUT" "$EXAMPLES/interop-audio" \
                    "$url" "$broadcast" "$audio_out" "$AUDIO_MS" "$(cell_version rust)" &
                audio_pid=$!
            fi
            n=$(RUST_LOG="$CLI_LOG" timeout -k 3 "$TIMEOUT" "${INTEROP_SUB_MOQ:-$MOQ}" "${connect[@]}" \
                --connect-version "$(cell_version rust)" --broadcast "$broadcast" export fmp4 | head -c 1 | wc -c | tr -d ' ' || true)
            [[ -z "$audio_pid" ]] || wait "$audio_pid" || audio_status=$?
            [[ "${n:-0}" -ge 1 && "$audio_status" -eq 0 ]]
            ;;
        python | go | kt | swift | cpp)
            binding_client "$lang"
            "${BINDING[@]}" subscribe --url "$url" --broadcast "$broadcast" --timeout "$TIMEOUT" ${FLAGS[@]+"${FLAGS[@]}"} ${audio[@]+"${audio[@]}"}
            ;;
        c)
            "$C_INTEROP" subscribe --url "$url" --broadcast "$broadcast" --timeout "$TIMEOUT" ${FLAGS[@]+"${FLAGS[@]}"} ${audio[@]+"${audio[@]}"}
            ;;
        gst)
            # moqsrc exposes each rendition as a Sometimes pad (video_%u / audio_%u),
            # named so the first of each kind is always video_0 / audio_0. Link
            # video_0 by name: a bare `moqsrc ! filesink` would take whichever pad
            # appears first, so a publisher with audio (every one but the Rust CLI)
            # could pass this cell on audio bytes without video ever flowing. We grab one byte, the
            # same "bytes moved" bar as the rust subscriber (no decode). SIGPIPE is ignored, so
            # head closing the pipe fails filesink's next write and gst-launch stops the pipeline,
            # closing its session, rather than dying with it open; no data just runs out the
            # timeout. Our plugin dir rides on top of the system path
            # (which provides filesink); a private registry keeps the scan off the
            # user's cache. buffer-mode=2 makes filesink unbuffered so the first frame
            # reaches head immediately.
            if [[ "$AUDIO" -eq 1 ]]; then
                run_gst_audio "$url" "$broadcast" "$audio_out" "$tone" "$codecs"
                return
            fi
            local n version
            version=$(cell_version gst)
            n=$(
                trap '' PIPE
                GST_PLUGIN_PATH_1_0="$GST_PLUGIN_DIR" GST_REGISTRY_1_0="$HARNESS_RUN/gst-run-registry.bin" \
                    timeout -k 3 "$TIMEOUT" gst-launch-1.0 -q \
                    moqsrc name=s url="$url" broadcast="${broadcast//\\/\\\\}" ${version:+connect-version="$version"} \
                    s.video_0 ! filesink location=/dev/stdout buffer-mode=2 \
                    2>/dev/null | head -c 1 | wc -c | tr -d ' ' || true
            )
            [[ "${n:-0}" -ge 1 ]]
            ;;
        js)
            # Headless Chromium decodes and renders via WebCodecs, checks the tone on each
            # channel the player outputs, then drives the real player's pause/resume controls,
            # once per audio rendition with the player pinned to it.
            (cd "$CLIENTS/js" && bun driver.ts subscribe \
                --url "$url" --broadcast "$broadcast" --timeout "$TIMEOUT" --tone "$tone" --codecs "$codecs" ${FLAGS[@]+"${FLAGS[@]}"})
            ;;
        js-native-bun)
            # Native @moq/net via moq's WebTransport polyfill, under bun.
            run_native bun "$NATIVE_SCRIPT" subscribe \
                --url "$url" --broadcast "$broadcast" --timeout "$TIMEOUT" ${FLAGS[@]+"${FLAGS[@]}"} ${audio[@]+"${audio[@]}"}
            ;;
        js-native-node)
            # Same, under node (which strips the types itself).
            run_native node "$NATIVE_SCRIPT" subscribe \
                --url "$url" --broadcast "$broadcast" --timeout "$TIMEOUT" ${FLAGS[@]+"${FLAGS[@]}"} ${audio[@]+"${audio[@]}"}
            ;;
        *)
            echo "unknown subscriber: $lang" >&2
            return 1
            ;;
    esac
}

# ── matrix ──────────────────────────────────────────────────────────────────
overall=0

# One matrix cell, run in its own process group so cancelling the round reaps
# whatever the subscriber spawned (a browser, a gst pipeline) along with it.
#
# Records how long the cell took. Every subscriber shares one budget, so the
# spread is the diagnostic: a cell that burns the whole timeout while its
# siblings finish in a couple of seconds is stalled, not merely slow, and one
# creeping up on $TIMEOUT is a near-miss worth seeing before it fails.
# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
run_cell() {
    local pub="$1" sub="$2" broadcast="$3" url="$4" tone="$5" codecs="$6" started=$SECONDS status=0
    local decoded="$LOGS/$pub-$sub-audio" codec
    # `|| status=$?` rather than a bare call: under `set -e` a failing subscriber
    # would exit before it recorded anything, and a failure is exactly when the
    # duration is worth reading.
    run_subscriber "$sub" "$broadcast" "$url" "$decoded" "$tone" "$codecs" || status=$?
    # The browser judges the tone in its page; every other subscriber leaves a decode per
    # rendition here, and a missing one fails like a garbled one. Each is judged, so the
    # wrong-tone control can require every rendition to fail.
    if [[ "$status" -eq 0 && "$AUDIO" -eq 1 && "$sub" != js ]]; then
        for codec in ${codecs//,/ }; do
            local phase=()
            if phase_checked "$pub" "$sub" "$codec"; then phase=(--phase); fi
            echo "the $codec rendition:"
            python3 "$INTEROP_DIR/tone.py" --tone "$tone" ${phase[@]+"${phase[@]}"} "$decoded.$codec" || status=$?
        done
    fi
    echo "$((SECONDS - started))" >"$LOGS/$pub-$sub.secs"
    return "$status"
}

publisher_ready() {
    if [[ -n "${INTEROP_COMPAT_CLIENT:-}" ]]; then
        (cd "$INTEROP_COMPAT_CLIENT" && timeout -k 3 "$TIMEOUT" node client.ts ready "$1" "$2")
    else
        timeout -k 3 "$TIMEOUT" "$EXAMPLES/interop-ready" "$1" "$2" "$(cell_version rust)"
    fi
}

# run_round <round> <broadcast> <pub_pid> <expect> <from>: every subscriber dials with a
# token for <broadcast>'s prefix, and must see media with the tone its
# publisher sends (expect=media), time out (nothing), or fail its audio check (wrong-tone).
# <round> names the publisher in the output and the logs, and <from> is the relay log
# line the round's connections start on.
run_round() {
    local pub="$1" broadcast="$2" pub_pid="$3" expect="$4" from="$5"
    local pids=() names=() i sub sub_url sub_grant why tone codecs renditions
    # A round is named after its publisher's language, plus `-denied` or `-swapped` for a control.
    local publisher="${pub%-denied}"
    publisher="${publisher%-swapped}"
    # The report's case: media must flow, the token or the missing publisher must keep it from
    # flowing, or every subscriber must refuse the swapped tone as the wrong tone.
    local case=media
    if [[ "$expect" == nothing ]]; then
        case=unauthorized
        [[ "$pub" != none ]] || case="no publisher"
    elif [[ "$expect" == wrong-tone ]]; then
        case="wrong tone"
    fi
    tone=$(publisher_tone "$publisher")
    codecs=$(publisher_codecs "$publisher")
    IFS=',' read -r -a renditions <<<"$codecs"
    sub_url=$(token_url --subscribe "$broadcast")
    sub_grant=$(grant_line "" "$broadcast")
    # Observe the exact announcement through the same relay and version as the readers.
    # Missing and withheld publishers must still exercise each subscriber's own failure.
    if [[ "$expect" != nothing ]] && ! publisher_ready "$sub_url" "$broadcast"; then
        echo "  FAIL  $pub did not announce $broadcast"
        sed 's/^/        /' "$LOGS/pub-$pub.log" >&2
        for sub in "${SUB_LIST[@]}"; do
            record fail case="$case" publisher="$publisher" subscriber="$sub" detail="publisher announcement failed"
        done
        overall=1
        stop_publisher "$pub_pid" "$publisher"
        return
    fi
    for sub in "${SUB_LIST[@]}"; do
        if is_broken "$sub"; then
            echo "  FAIL  $pub -> $sub (subscriber client unavailable)"
            record fail case="$case" publisher="$publisher" subscriber="$sub" detail="subscriber client unavailable"
            overall=1
            continue
        fi
        harness_spawn "$pub-$sub" "$LOGS/$pub-$sub.log" run_cell "$pub" "$sub" "$broadcast" "$sub_url" "$tone" "$codecs"
        pids+=("$HARNESS_PID")
        names+=("$sub")
    done
    # A publisher that streams forever should still be alive; if it died, the
    # subscriber failures below are a publisher bug, so surface its log.
    if [[ "$expect" != nothing && -n "$pub_pid" ]] && ! kill -0 "$pub_pid" 2>/dev/null; then
        echo "  WARN  publisher '$pub' exited early:"
        sed 's/^/        /' "$LOGS/pub-$pub.log" 2>/dev/null || true
    fi
    local got round_pass=0 elapsed
    # ${arr[@]+...} guard: a round may have no live subscribers (all broken),
    # and bash 3.2 (macOS) errors on "${!pids[@]}" for an empty array under `set -u`.
    for i in ${pids[@]+"${!pids[@]}"}; do
        why=""
        local log="$LOGS/$pub-${names[$i]}.log" outcome=nothing
        if harness_wait "${pids[$i]}"; then
            outcome=media
        elif [[ "$(grep -c '^audio check failed: wrong tone' "$log" || true)" -eq "${#renditions[@]}" ]]; then
            # Media flowed and every rendition decoded, but none into the publisher's tone.
            outcome=wrong-tone
        fi
        elapsed=$(cat "$LOGS/$pub-${names[$i]}.secs" 2>/dev/null || echo "?")
        local cell=(case="$case" publisher="$publisher" subscriber="${names[$i]}" log="$log")
        [[ "$elapsed" == "?" ]] || cell+=(seconds="$elapsed")
        if [[ "$outcome" == "$expect" ]] && why=$(check_grant "${names[$i]}" "$log" "$sub_grant"); then
            echo "  PASS  $pub -> ${names[$i]} (${elapsed}s)"
            record pass "${cell[@]}"
            round_pass=1
        else
            echo "  FAIL  $pub -> ${names[$i]} (${elapsed}s of ${TIMEOUT}s)${why:+ $why}"
            sed 's/^/        /' "$log" 2>/dev/null || true
            if [[ -n "$why" ]]; then
                :
            elif [[ "$expect" == media ]] && grep -q '^audio check failed' "$log"; then
                why=$(grep -m 1 '^audio check failed' "$log")
            elif [[ "$expect" == media ]]; then
                why="no data within ${TIMEOUT}s"
            elif [[ "$expect" == wrong-tone ]]; then
                why="did not fail its audio check (outcome: $outcome)"
            else
                why="saw data it should not have"
            fi
            record fail "${cell[@]}" detail="$why"
            overall=1
        fi
    done
    # Every leg failing points at the publisher; surface its log even when the
    # process is still alive (e.g. connected and announcing but producing nothing).
    if [[ "$expect" != nothing && "$round_pass" -eq 0 && ${#pids[@]} -gt 0 && -n "$pub_pid" ]]; then
        echo "  INFO  publisher '$pub' log:"
        sed 's/^/        /' "$LOGS/pub-$pub.log" 2>/dev/null || true
    fi
    # `stop_publisher` reaps it, retiring the entry, so teardown never signals this
    # now-reaped (possibly recycled) PID again.
    if [[ -n "$pub_pid" ]]; then
        stop_publisher "$pub_pid" "$publisher"
    fi
    # A round that expects no data ends its subscribers by timing out, which is its point.
    [[ "$expect" == media && "$IN_TREE" -eq 1 ]] || return 0
    if check_idle_outs "$pub" "$from"; then
        record pass case="relay close" publisher="$publisher" log="$HARNESS_RUN/relay.log"
    else
        record fail case="relay close" publisher="$publisher" log="$HARNESS_RUN/relay.log" detail="relay connections did not all close cleanly"
    fi
    # The relay logs which version each connection negotiated, but not which client dialed it, so a
    # client that ignored its pin fails the round rather than its own cell.
    [[ "$VERSION" != auto ]] || return 0
    if why=$(check_versions "$pub" "$from" "$VERSION"); then
        record pass case="negotiated version" publisher="$publisher" log="$HARNESS_RUN/relay.log"
    else
        echo "$why"
        overall=1
        record fail case="negotiated version" publisher="$publisher" log="$HARNESS_RUN/relay.log" detail="a relay connection negotiated another version"
    fi
}

# Finish readers connect before publication, but make no media request until finish is fixed.
# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_finish_client() {
    local lang="$1" role="$2" broadcast="$3" url="$4" ack="${5:-}" version limit read_limit
    version=$(cell_version "$lang")
    # Late readers take the finished tail from the relay's history, which their own copy refuses
    # over moq-lite-05/06, so readers pin lite-07 like the publisher.
    [[ -n "$version" ]] || version=$(history_version)
    # Setup and the read phase each have a deadline. The latter includes the real media linger.
    read_limit=$(awk -v t="$TIMEOUT" 'BEGIN { print t * 2 }')
    limit=$(awk -v t="$TIMEOUT" 'BEGIN { print t * 4 }')
    local args=("$role" --url "$url" --broadcast "$broadcast" --timeout "$read_limit")
    [[ -z "$version" ]] || args+=(--version "$version")
    if [[ "$role" == publish ]]; then args+=(--finish-ack "$ack"); else args+=(--finish --frames 10); fi
    case "$lang" in
        rust) timeout -k 3 "$limit" "$EXAMPLES/interop-finish" "${args[@]}" ;;
        python | go | kt | swift | cpp)
            binding_client "$lang"
            if [[ "$role" == publish ]]; then args+=(--tone "$(publisher_tone "$lang")"); fi
            timeout -k 3 "$limit" "${BINDING[@]}" "${args[@]}"
            ;;
        c) timeout -k 3 "$limit" "$C_INTEROP" "${args[@]}" ;;
        js) (cd "$CLIENTS/js" && timeout -k 3 "$limit" bun driver.ts "${args[@]}") ;;
        js-native-node) (cd "$CLIENTS/js-native" && timeout -k 3 "$limit" node subscribe.ts "${args[@]}") ;;
        js-native-bun) (cd "$CLIENTS/js-native" && timeout -k 3 "$limit" bun subscribe.ts "${args[@]}") ;;
        *)
            echo "finish assertions unavailable for $lang" >&2
            return 1
            ;;
    esac
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_finish_publisher() {
    local lang="$1" broadcast="$2" url="$3" ack="$4"
    if [[ "$lang" == js ]]; then
        run_finish_client "$lang" publish "$broadcast" "$url" "$ack"
    else
        ffmpeg -hide_banner -loglevel error -f lavfi -i "testsrc2=size=$SIZE:rate=$FPS" \
            -frames:v 10 -c:v libx264 -preset ultrafast -tune zerolatency -pix_fmt yuv420p \
            -g 10 -keyint_min 10 -sc_threshold 0 -f h264 - | run_finish_client "$lang" publish "$broadcast" "$url" "$ack"
    fi
}

# moqsrc's watch is persistent: a finished broadcast keeps its pads, since an announcement means
# online/offline, so GStreamer has no end, withdrawal, or session to report. It joins once the
# broadcast has finished and checks the late tail alone: ten nonempty video buffers, and no more
# by the time an interrupt stops the pipeline. Like every finish client it stays on QUIC, since
# leaving a WebSocket fallback that won a slow race would move it to a second session mid-read.
# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_finish_gst() {
    local broadcast="$1" url="$2" out="$3" version pid window deadline count
    version=$(cell_version gst)
    # The read phase, as the other readers get; SECONDS counts whole seconds, so a fractional
    # timeout rounds up.
    window=$((${TIMEOUT%.*} * 2))
    [[ "$TIMEOUT" != *.* ]] || window=$((window + 2))
    deadline=$((SECONDS + window))
    # The newest group never ages, so the tail survives however late gst-launch starts. It still
    # grants the whole read phase as its max delay, so the cell tests delivery rather than its
    # budget.
    # moqsrc reports a rendition it could not subscribe or read only to its GStreamer debug
    # category, and its subscriptions only at debug, so both go to the log a failure prints.
    GST_PLUGIN_PATH_1_0="$GST_PLUGIN_DIR" GST_REGISTRY_1_0="$HARNESS_RUN/gst-run-registry.bin" \
        GST_DEBUG="moq-src:6" GST_DEBUG_NO_COLOR=1 RUST_LOG="info,${RUST_LOG:+$RUST_LOG,}gstmoq=debug,moq_net::lite=debug" \
        gst-launch-1.0 -v moqsrc name=s url="$url" broadcast="$broadcast" max-delay="$((window * 1000))" ${version:+connect-version="$version"} connect-websocket-enabled=false \
        s.video_0 ! identity name=frames silent=false ! fakesink >"$out" 2>&1 &
    pid=$!
    count=0
    until ((count >= 10)); do
        if ! kill -0 "$pid" 2>/dev/null || ((SECONDS >= deadline)); then
            if kill -0 "$pid" 2>/dev/null; then
                echo "gst: $count of 10 finished frames before the deadline"
            else
                echo "gst: $count of 10 finished frames before gst-launch exited"
            fi
            kill -KILL "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
            cat "$out"
            return 1
        fi
        sleep 0.1
        count=$(grep -cE 'GstIdentity:frames: last-message = chain.*\([1-9][0-9]* bytes' "$out" || true)
    done
    kill -INT "$pid"
    while kill -0 "$pid" 2>/dev/null && ((SECONDS < deadline + 3)); do sleep 0.1; done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" || {
        echo "gst-launch did not stop cleanly on an interrupt"
        tail -n 20 "$out"
        return 1
    }
    count=$(grep -c 'GstIdentity:frames: last-message = chain' "$out" || true)
    [[ "$count" -eq 10 ]] || {
        echo "gst: $count buffers, want exactly 10"
        return 1
    }
    echo "finish tail frames=10 end=n/a"
}

# Route each client's explicit readiness marker to its own barrier as it arrives.
# Preserve the complete output for the final assertions, and wake the runner on early EOF.
# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
finish_barrier() {
    local fd="$1" marker="$2" line
    shift 2
    "$@" 2>&1 | {
        while IFS= read -r line; do
            printf '%s\n' "$line"
            if [[ "$line" =~ $marker ]]; then
                printf 'ready\n' >&"$fd"
                cat
                return
            fi
        done
        printf 'ended\n' >&"$fd"
    }
}

finish_ready() {
    local status
    read -r -t "$TIMEOUT" status <&"$1" && [[ "$status" == ready ]]
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_finish_reader() {
    local fifo="$1"
    shift
    run_finish_client "$@" <"$fifo"
}

# The line a finish reader prints once every check it can make has passed.
finish_marker() {
    if [[ "$1" == gst ]]; then
        echo 'finish tail frames=10 end=n/a'
    else
        echo 'finish clean frames=10 catalog=eof announce=end health=ok'
    fi
}

run_finishes() {
    local pub sub name broadcast grant pid ack ack_fd reader_fd i started late
    # moq-transport does not deliver a finished broadcast's late tail, withdrawal, and
    # same-session health across clients, and a relay's moq-lite-05/06 copy holds no late tail, so
    # those pinned passes record the case as skipped rather than red.
    local unsupported=""
    case "$VERSION" in
        moq-transport-*) unsupported="moq-transport finish: not supported" ;;
        moq-lite-05 | moq-lite-06) unsupported="a moq-lite-05/06 copy serves live media alone" ;;
    esac
    if [[ -n "$unsupported" ]]; then
        for pub in "${PUB_LIST[@]}"; do
            for sub in "${SUB_LIST[@]}"; do
                record skip case=finish publisher="$pub" subscriber="$sub" detail="$unsupported"
            done
        done
        return
    fi
    for pub in "${PUB_LIST[@]}"; do
        name="finish-$pub"
        # The fixture and its .health sibling share a parent, so one prefix grant covers both:
        # moq-transport requests name prefixes alone.
        broadcast="$name-$$-$RANDOM/fixture.hang"
        grant="${broadcast%/*}"
        ack="$LOGS/$name-ack"
        # causes[i] is reader i's own failure; row is what failed the whole row, which every
        # cell without a failure of its own reports, so a withheld acknowledgement names its cause.
        local pids=() fds=() barriers=() barrier names=() causes=() failed=() row="" status
        late=0
        started=$SECONDS
        echo "=== finished media: $pub ==="
        if is_broken "$pub"; then
            for sub in "${SUB_LIST[@]}"; do record fail case=finish publisher="$pub" subscriber="$sub" detail="publisher unavailable"; done
            overall=1
            continue
        fi
        mkfifo "$ack"
        exec {ack_fd}<>"$ack"
        for sub in "${SUB_LIST[@]}"; do
            if is_broken "$sub"; then
                record fail case=finish publisher="$pub" subscriber="$sub" detail="finish assertions unavailable for $sub"
                echo "  FAIL  finish $pub -> $sub (finish assertions unavailable)"
                overall=1
                continue
            fi
            # GStreamer has no stdin barrier; it joins after the finish instead.
            if [[ "$sub" == gst ]]; then
                late=1
                continue
            fi
            local fifo="$LOGS/$name-$sub-read"
            mkfifo "$fifo"
            exec {reader_fd}<>"$fifo"
            mkfifo "$fifo-ready"
            exec {barrier}<>"$fifo-ready"
            rm "$fifo-ready"
            barriers+=("$barrier")
            harness_spawn "$name-$sub" "$LOGS/$name-$sub.log" finish_barrier "$barrier" '^finish reader ready$' run_finish_reader "$fifo" "$sub" subscribe "$broadcast" "$(token_url --subscribe "$grant")"
            pids+=("$HARNESS_PID")
            fds+=("$reader_fd")
            names+=("$sub")
        done
        for i in "${!pids[@]}"; do
            barrier="${barriers[$i]}"
            finish_ready "$barrier" || causes[i]="never ready"
            exec {barrier}>&-
        done
        pid=""
        if [[ ${#causes[@]} -eq 0 ]]; then
            mkfifo "$ack-ready"
            exec {barrier}<>"$ack-ready"
            rm "$ack-ready"
            harness_spawn "$name-pub" "$LOGS/$name-pub.log" finish_barrier "$barrier" '^finish ready linger_us=' run_finish_publisher "$pub" "$broadcast" "$(token_url --publish "$grant")" "$ack"
            pid="$HARNESS_PID"
            finish_ready "$barrier" || row="publisher never ready"
            exec {barrier}>&-
        fi
        if [[ -z "$row" && ${#causes[@]} -eq 0 ]]; then
            for reader_fd in "${fds[@]}"; do printf 'read\n' >&"$reader_fd"; done
            if [[ "$late" -eq 1 ]]; then
                harness_spawn "$name-gst" "$LOGS/$name-gst.log" run_finish_gst "$broadcast" "$(token_url --subscribe "$grant")" "$LOGS/$name-gst.out"
                pids+=("$HARNESS_PID")
                fds+=("")
                names+=(gst)
            fi
            for i in "${!pids[@]}"; do
                status=0
                harness_wait "${pids[$i]}" || status=$?
                # A reader that printed its marker can still fail on the way out, such as a
                # session drain that times out, and that withholds the acknowledgement too.
                if [[ "$status" -ne 0 ]]; then
                    causes[i]="exited $status"
                elif ! grep -qx "$(finish_marker "${names[$i]}")" "$LOGS/$name-${names[$i]}.log"; then
                    causes[i]="no finish marker"
                fi
            done
        elif [[ "$late" -eq 1 ]]; then
            # gst never started, but its cell still fails with the row's cause.
            pids+=("")
            fds+=("")
            names+=(gst)
        fi
        for i in "${!causes[@]}"; do failed+=("${names[$i]}"); done
        [[ ${#failed[@]} -eq 0 ]] || row="reader failed: ${failed[*]}"
        if [[ -z "$row" ]]; then
            printf 'complete\n' >&"$ack_fd"
            exec {ack_fd}>&-
            status=0
            harness_wait "$pid" || status=$?
            if [[ "$status" -ne 0 ]]; then
                row="publisher exited $status after the acknowledgement"
            elif ! grep -qx 'finish acknowledged' "$LOGS/$name-pub.log"; then
                row="publisher did not print finish acknowledged"
            fi
        else
            [[ -z "$pid" ]] || harness_reap "$pid"
            exec {ack_fd}>&-
        fi
        for i in "${!pids[@]}"; do
            sub="${names[$i]}"
            local cell=(case=finish publisher="$pub" subscriber="$sub" seconds=$((SECONDS - started)) log="$LOGS/$name-$sub.log")
            if [[ -z "$row" ]]; then
                if [[ "$sub" == gst ]]; then
                    echo "  PASS  finish $pub -> $sub (late tail; end N/A, moqsrc keeps watching)"
                    record pass "${cell[@]}" detail="late tail only; end N/A: moqsrc keeps watching a finished broadcast"
                else
                    echo "  PASS  finish $pub -> $sub (late tail, EOF, END, live session)"
                    record pass "${cell[@]}"
                fi
            else
                record fail "${cell[@]}" detail="${causes[$i]:-$row}"
                echo "  FAIL  finish $pub -> $sub (${causes[$i]:-$row})"
                overall=1
                cat "$LOGS/$name-$sub.log" "$LOGS/$name-pub.log" 2>/dev/null || true
                harness_reap "${pids[$i]}"
            fi
            [[ "$sub" != gst ]] || continue
            reader_fd="${fds[$i]}"
            exec {reader_fd}>&-
            rm "$LOGS/$name-$sub-read"
        done
        rm "$ack"
    done
}

# Raw-track clients have no codecs: every byte, group, and the declared end is checked.
# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_tail_client() {
    local lang="$1" role="$2" broadcast="$3" url="$4" version="${5:-}" mode="${6:-}" limit="$TIMEOUT"
    # The publisher outlives the subscriber's whole deadline, waiting for its acknowledgement.
    [[ "$role" == publish ]] && limit=$(awk -v t="$TIMEOUT" 'BEGIN { print t * 2 }')
    # A mode follows the version, which is empty for the defaults.
    local extra=()
    if [[ -n "$mode" ]]; then
        extra=("$version" "$mode")
    elif [[ -n "$version" ]]; then
        extra=("$version")
    fi
    case "$lang" in
        rust) timeout -k 3 "$limit" "$EXAMPLES/interop-tail" "$role" "$url" "$broadcast" ${extra[@]+"${extra[@]}"} ;;
        js-native-node) (cd "$CLIENTS/js-native" && timeout -k 3 "$limit" node tail.ts "$role" "$url" "$broadcast" ${extra[@]+"${extra[@]}"}) ;;
        js-native-bun) (cd "$CLIENTS/js-native" && timeout -k 3 "$limit" bun tail.ts "$role" "$url" "$broadcast" ${extra[@]+"${extra[@]}"}) ;;
        *)
            echo "unknown tail client: $lang" >&2
            return 1
            ;;
    esac
}

run_drop_pair() {
    local pub="$1" sub="$2" version="$3" pid subscriber_pid started=$SECONDS
    local name="drop-${version}-${pub}-${sub}"
    local fifo="$LOGS/tail-ack" broadcast="$name-$$-$RANDOM"
    local cell=(case=drop publisher="$pub" subscriber="$sub" version="$version" log="$LOGS/$name-sub.log")
    if is_broken "$pub" || is_broken "$sub"; then
        echo "  FAIL  drop $version $pub -> $sub (client unavailable)"
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    mkfifo "$fifo"
    exec 9<>"$fifo"
    harness_spawn "$name-pub" "$LOGS/$name-pub.log" run_tail_publisher "$fifo" "$pub" publish "$broadcast" "$(token_url --publish "$broadcast")" "$version" drop
    pid="$HARNESS_PID"
    harness_spawn "$name-sub" "$LOGS/$name-sub.log" run_tail_client "$sub" subscribe "$broadcast" "$(token_url --subscribe "$broadcast")" "$version" drop
    subscriber_pid="$HARNESS_PID"
    harness_wait "$subscriber_pid" || true
    if grep -qx 'tail drop clean end=4 groups=0,2,3 bytes=786432' "$LOGS/$name-sub.log"; then
        printf 'clean end\n' >&9
        harness_wait "$pid" || true
        if grep -qx 'tail acknowledged' "$LOGS/$name-pub.log"; then
            echo "  PASS  drop $version $pub -> $sub (group 1 cut; clean end 4)"
            record pass "${cell[@]}" seconds=$((SECONDS - started))
        else
            echo "  FAIL  drop $version $pub -> $sub (publisher did not acknowledge)"
            record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="publisher did not acknowledge"
            overall=1
        fi
    else
        echo "  FAIL  drop $version $pub -> $sub (drop did not settle before timeout)"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="drop did not settle before timeout"
        overall=1
        cat "$LOGS/$name-pub.log" "$LOGS/$name-sub.log"
        harness_reap "$pid"
    fi
    exec 9>&-
    rm "$fifo"
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_tail_publisher() {
    local fifo="$1"
    shift
    run_tail_client "$@" <"$fifo" 9>&-
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_tail_subscriber() {
    local fifo="$1"
    shift
    run_tail_client "$@" >"$fifo" 8>&-
}

run_tail_pair() {
    local pub="$1" sub="$2" kind="${3:-tail}" version="${4:-}" pub_version="${5:-}" pid subscriber_pid started=$SECONDS from read
    local name="${kind// /-}-$1-$2${4:+-$4}${5:+-$5}" label="$kind${5:+ $5 ->}${4:+ $4}"
    local fifo="$LOGS/tail-ack" broadcast="$name-$$-$RANDOM" mode="" want='tail clean end=4 groups=0,1,2,3 bytes=1048576'
    local cell=(case="$kind${5:+ from $5}" publisher="$pub" subscriber="$sub" log="$LOGS/$name-sub.log")
    # A tail reads from group 0, the relay's history.
    if [[ -z "$version" && "$kind" == tail ]]; then
        version=$(history_version)
        if [[ -z "$version" ]]; then
            echo "  SKIP  $label $pub -> $sub (a moq-lite-05/06 copy serves live media alone)"
            record skip "${cell[@]}" detail="a moq-lite-05/06 copy serves live media alone"
            return
        fi
    fi
    [[ -n "$version" ]] || version=$(pinned_version)
    # moq-net subscribes over moq-transport from the largest group, which can be past group 0 by
    # the time the relay answers, so the reader takes any contiguous run through the last group.
    if [[ "$version" == moq-transport-* ]]; then
        mode="join"
        want='tail join clean end=4 groups=[0-3](,[0-3])*'
    fi
    if [[ "$kind" == datagram ]]; then
        mode=datagram
        want='datagram clean groups=0,1,2,3 bytes=3600'
    elif [[ "$kind" == "track status" ]]; then
        mode=status
        want="track status answered"
    elif [[ "$kind" == compress ]]; then
        mode="compress"
    elif [[ "$kind" == meta ]]; then
        mode="meta"
        want='tail meta clean end=4 groups=0,1,2,3 frames=4'
    fi
    [[ -z "${4:-}" ]] || cell+=(version="$version")
    # A mixed-hop cell publishes on its own version, which the relay translates.
    [[ -n "$pub_version" ]] || pub_version="$version"
    if is_broken "$pub" || is_broken "$sub"; then
        echo "  FAIL  $label $pub -> $sub (client unavailable)"
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    mkfifo "$fifo"
    # Open both ends so neither child startup nor a failed publisher can block the harness.
    exec 9<>"$fifo"
    from=$(relay_next_line)
    # Each side's token grants this broadcast alone, like a media round's.
    harness_spawn "$name-pub" "$LOGS/$name-pub.log" run_tail_publisher "$fifo" "$pub" publish "$broadcast" "$(token_url --publish "$broadcast")" "$pub_version" "$mode"
    pid="$HARNESS_PID"
    if [[ "$mode" == datagram ]]; then
        # Subscription metadata confirms the alias is bound. An acknowledgement per datagram
        # avoids testing a best-effort receive buffer's burst capacity.
        mkfifo "$LOGS/datagram-ack"
        exec 8<>"$LOGS/datagram-ack"
        harness_spawn "$name-sub" "$LOGS/$name-sub.log" run_tail_subscriber "$LOGS/datagram-ack" "$sub" subscribe "$broadcast" "$(token_url --subscribe "$broadcast")" "$version" "$mode"
        subscriber_pid="$HARNESS_PID"
        local ack sequence
        if read -r -t "$TIMEOUT" ack <&8 && [[ "$ack" == "datagram ready" ]]; then
            for sequence in 0 1 2 3; do
                printf 'datagram %s\n' "$sequence" >&9
                read -r -t "$TIMEOUT" ack <&8 && [[ "$ack" == "datagram $sequence" ]] || break
            done
        fi
        exec 8>&-
        rm "$LOGS/datagram-ack"
    else
        harness_spawn "$name-sub" "$LOGS/$name-sub.log" run_tail_client "$sub" subscribe "$broadcast" "$(token_url --subscribe "$broadcast")" "$version" "$mode"
        subscriber_pid="$HARNESS_PID"
    fi
    harness_wait "$subscriber_pid" || true
    # Like run_native, a verified data result survives the NAPI addon's exit crash.
    if read=$(grep -xE "$want" "$LOGS/$name-sub.log") && { [[ "$mode" != status ]] || grep -qx "track status answered" "$LOGS/$name-sub.log"; }; then
        printf 'clean end\n' >&9
        harness_wait "$pid" || true
        if [[ -n "$version" && "$pub_version" == "$version" ]] && ! check_versions "$label $pub -> $sub" "$from" "$version"; then
            record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="a relay connection negotiated another version"
            overall=1
        elif grep -qx 'tail acknowledged' "$LOGS/$name-pub.log"; then
            echo "  PASS  $kind $pub -> $sub (${read#tail })"
            record pass "${cell[@]}" seconds=$((SECONDS - started))
        else
            echo "  FAIL  $label $pub -> $sub (publisher did not acknowledge)"
            record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="publisher did not acknowledge"
            overall=1
            cat "$LOGS/$name-pub.log"
        fi
    else
        echo "  FAIL  $label $pub -> $sub (missing groups or clean end)"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="missing groups or clean end"
        overall=1
        cat "$LOGS/$name-pub.log" "$LOGS/$name-sub.log"
        harness_reap "$pid"
    fi
    exec 9>&-
    rm "$fifo"
}

# A late joiner. The publisher writes group 0's head before any subscriber exists and the rest only
# once the subscriber reports reading that head, so only a join from object 0 passes (a joining
# FETCH, a draft-22 fill, or a moq-lite group), never one that merely outran the publisher.
run_late_pair() {
    local pub="$1" sub="$2" pid subscriber_pid started=$SECONDS from version head=""
    local name="late-$1-$2" fifo="$LOGS/late-ack" heads="$LOGS/late-head" broadcast="late-$1-$2-$$-$RANDOM"
    local cell=(case="late join" publisher="$pub" subscriber="$sub" log="$LOGS/$name-sub.log")
    version=$(pinned_version)
    if is_broken "$pub" || is_broken "$sub"; then
        echo "  FAIL  late join $pub -> $sub (client unavailable)"
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    mkfifo "$fifo" "$heads"
    exec 9<>"$fifo"
    from=$(relay_next_line)
    harness_spawn "$name-pub" "$LOGS/$name-pub.log" run_tail_publisher "$fifo" "$pub" publish "$broadcast" "$(token_url --publish "$broadcast")" "$version" late
    pid="$HARNESS_PID"
    exec 8<>"$heads"
    harness_spawn "$name-sub" "$LOGS/$name-sub.log" run_tail_subscriber "$heads" "$sub" subscribe "$broadcast" "$(token_url --subscribe "$broadcast")" "$version" late
    subscriber_pid="$HARNESS_PID"
    if read -r -t "$TIMEOUT" head <&8 && [[ "$head" == "late head" ]]; then
        printf 'late tail\n' >&9
    fi
    harness_wait "$subscriber_pid" || true
    if [[ "$head" == "late head" ]] && grep -qx 'late join clean groups=0,1 frames=6' "$LOGS/$name-sub.log"; then
        printf 'clean end\n' >&9
        harness_wait "$pid" || true
        if [[ -n "$version" ]] && ! check_versions "late join $pub -> $sub" "$from" "$version"; then
            record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="a relay connection negotiated another version"
            overall=1
        elif grep -qx 'tail acknowledged' "$LOGS/$name-pub.log"; then
            echo "  PASS  late join $pub -> $sub (group 0 from its head; clean end 2)"
            record pass "${cell[@]}" seconds=$((SECONDS - started))
        else
            echo "  FAIL  late join $pub -> $sub (publisher did not acknowledge)"
            record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="publisher did not acknowledge"
            overall=1
            cat "$LOGS/$name-pub.log"
        fi
    else
        local why="missing group 0's head"
        [[ "$head" != "late head" ]] || why="missing objects or clean end"
        echo "  FAIL  late join $pub -> $sub ($why)"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="$why"
        overall=1
        cat "$LOGS/$name-pub.log" "$LOGS/$name-sub.log"
        harness_reap "$pid"
        harness_reap "$subscriber_pid"
    fi
    exec 8>&- 9>&-
    rm "$fifo" "$heads"
}

# Rust and native JS FETCH a past group of a finished track, under the same relay close check as
# live readers. Every object has its own bytes, so a FETCH that drops, repeats, or reorders one fails.
# The `history` mode (native JS only) serves the group from the publisher's request handler: it
# was never in its cache.
run_fetch_round() {
    local pub="$1" sub="$2" mode="${3:-cached}" pid from version
    local name="fetch-$1-$2${3:+-$3}" fifo="$LOGS/fetch-ack" broadcast="fetch-$1-$$-$RANDOM"
    local label="CLI FETCH${3:+ $3}"
    local started=$SECONDS why="" fetch_failed=0
    local cell=(case="$label" publisher="$pub" subscriber="$sub" log="$LOGS/$name-sub.log")
    # The group comes from the relay's history.
    version=$(history_version)
    if [[ -z "$version" ]]; then
        echo "  SKIP  $label $pub -> $sub (a moq-lite-05/06 copy serves live media alone)"
        record skip "${cell[@]}" detail="a moq-lite-05/06 copy serves live media alone"
        return
    fi
    if is_broken "$pub" || is_broken "$sub"; then
        echo "  FAIL  $label $pub -> $sub (client unavailable)"
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    from=$(relay_next_line)
    mkfifo "$fifo"
    exec 9<>"$fifo"
    harness_spawn "$name-pub" "$LOGS/$name-pub.log" run_tail_publisher "$fifo" "$pub" publish "$broadcast" "$(token_url --publish "$broadcast")" "$version" "$mode"
    pid="$HARNESS_PID"
    if run_fetch_subscriber "$sub" "$broadcast" "$version" "$name"; then
        printf 'clean end\n' >&9
        harness_wait "$pid" || true
        if grep -qx 'tail acknowledged' "$LOGS/$name-pub.log"; then
            echo "  PASS  $label $pub -> $sub (group 1; 3 objects)"
        else
            echo "  FAIL  $label $pub -> $sub (publisher did not acknowledge)"
            why="publisher did not acknowledge"
            overall=1
            cat "$LOGS/$name-pub.log"
        fi
    else
        echo "  FAIL  $label $pub -> $sub"
        why="incorrect or missing FETCH payload"
        overall=1
        cat "$LOGS/$name-pub.log" "$LOGS/$name-sub.log"
        fetch_failed=1
        harness_reap "$pid"
    fi
    exec 9>&-
    rm "$fifo"
    check_idle_outs "$name" "$from" || why="${why:-relay connections did not all close cleanly}"
    if [[ -n "$version" ]] && ! check_versions "$name" "$from" "$version"; then
        why="${why:-a relay connection negotiated another version}"
        overall=1
    fi
    # The run's last lines may be a later round's, so print the relay's side of this one. Printed
    # after check_idle_outs waited for the round's connections, so it includes how each closed.
    if ((fetch_failed)); then
        relay_log_since "$from" | sed 's/^/  relay: /'
    fi
    cell+=(seconds=$((SECONDS - started)))
    if [[ -z "$why" ]]; then record pass "${cell[@]}"; else record fail "${cell[@]}" detail="$why"; fi
}

run_fetch_subscriber() {
    local sub="$1" broadcast="$2" version="$3" name="$4"
    if [[ "$sub" != rust ]]; then
        run_tail_client "$sub" subscribe "$broadcast" "$(token_url --subscribe "$broadcast")" "$version" fetch >"$LOGS/$name-sub.log" 2>&1 &&
            grep -qx 'fetch clean group=1 frames=3 bytes=196608' "$LOGS/$name-sub.log"
        return
    fi
    # At debug, a failed fetch says whether it went on the wire and how the relay answered it.
    RUST_LOG="info,${RUST_LOG:+$RUST_LOG,}moq_net=debug" timeout -k 3 "$TIMEOUT" "$MOQ" --connect "$(token_url --subscribe "$broadcast")" ${version:+--connect-version "$version"} \
        --broadcast "$broadcast" fetch tail --group 1 --json >"$LOGS/$name.json" 2>"$LOGS/$name-sub.log" &&
        python3 - "$LOGS/$name.json" <<'PYCODE'
import base64, json, sys
frames = [json.loads(line) for line in open(sys.argv[1])]
assert [(frame["group"], frame["frame"], frame["size"]) for frame in frames] == [(1, index, 64 * 1024) for index in range(3)], frames
assert [base64.b64decode(frame["payload"], validate=True) for frame in frames] == [bytes([16 + index]) * (64 * 1024) for index in range(3)], "incorrect FETCH payload"
PYCODE
}

# One media.ts invocation. It reports its own verdict (a negative control passes by failing on the
# assertion it names), so the exit code is the whole answer.
MEDIA_RUNS=0
# shellcheck disable=SC2329  # invoked indirectly via media_runs
run_media() {
    local name="$1" log started status=0 sink=() codecs="" offset="" broadcast pub=""
    shift
    log="$HARNESS_RUN/media-${name//[^[:alnum:]._-]/-}.log"
    started=$SECONDS
    MEDIA_RUNS=$((MEDIA_RUNS + 1))
    # A native run starts its publisher here and hands media.ts the broadcast to watch.
    while [[ "${1:-}" == --native* ]]; do
        case "$1" in
            --native) codecs="$2" ;;
            --native-offset) offset="$2" ;;
        esac
        shift 2
    done
    if [[ -n "$codecs" ]]; then
        broadcast="media-native-$$-$MEDIA_RUNS.hang"
        harness_spawn "native-$MEDIA_RUNS" "$HARNESS_RUN/native-$MEDIA_RUNS.log" run_native_media "$codecs" "$offset" "$broadcast"
        pub="$HARNESS_PID"
        set -- --publisher native --broadcast "$broadcast" "$@"
    else
        # The fixture's feedback case reads the player's feedback back through the Rust CLI.
        set -- --moq "$MOQ" --echo-check "$EXAMPLES/interop-echo" "$@"
    fi
    # Firefox only resumes an AudioContext on an output device, and a Linux CI runner has none. A
    # private null sink gives it one, and keeps a local run off the desktop's speakers. macOS always
    # has CoreAudio's output, and the dev shell has no PulseAudio there.
    [[ "$(uname -s)" != Linux ]] ||
        sink=(python3 "$WORKSPACE/test/lib/pulse.py" --dir "$HARNESS_RUN/pulse-$MEDIA_RUNS" --)
    (cd "$CLIENTS/js" && "${sink[@]}" bun media.ts --url "$MEDIA_URL" --timeout "$TIMEOUT" "$@") >"$log" 2>&1 ||
        status=$?
    [[ -z "$pub" ]] || stop_publisher "$pub" rust
    local cell=(case="$name" publisher="$(media_publisher "$@")" subscriber=js seconds=$((SECONDS - started)) log="$log")
    if [[ "$status" -eq 77 ]]; then
        # media.ts names what this host lacks; the case is not a pass.
        echo "  SKIP  $name: $(grep -m1 '^SKIP ' "$log" | cut -c6-)"
        record skip "${cell[@]}" detail="$(grep -m1 '^SKIP ' "$log" | cut -c6-)"
    elif [[ "$status" -eq 0 ]]; then
        echo "  PASS  $name ($((SECONDS - started))s)"
        record pass "${cell[@]}"
        # The measurements are the point even when nothing fails: a skew or frame rate creeping
        # toward its bound is worth seeing before it crosses.
        grep -E '^(  |=== )' "$log" || true
    else
        echo "  FAIL  $name ($((SECONDS - started))s)"
        record fail "${cell[@]}" detail="media.ts exited $status"
        sed 's/^/        /' "$log" >&2 || true
        overall=1
    fi
}

# shellcheck disable=SC2329  # invoked indirectly via media_runs
fail_media() {
    record fail case="$1" publisher="$(media_publisher "${@:2}")" subscriber=js detail="browser client unavailable"
}

# Check that <pub>, which exited with <status>, withheld <broadcast> without losing its session and
# named the path. The Rust CLI also has to fail with an error naming it.
check_denied() {
    local pub="$1" log="$2" broadcast="$3" status="$4" plain
    plain=$(sed 's/\x1b\[[0-9;]*m//g' "$log" 2>/dev/null || true)
    if ! grep -q "outside our grant.*$broadcast" <<<"$plain"; then
        echo "did not log that it withheld the broadcast"
        return 1
    fi
    if grep -qi 'unauthorized' <<<"$plain"; then
        echo "lost its session over the withheld broadcast"
        return 1
    fi
    [[ "$pub" == rust ]] || return 0
    if [[ -z "$status" || "$status" -eq 0 ]] || ! grep -q "^Error: publishing outside our grant.*$broadcast" <<<"$plain"; then
        echo "did not exit non-zero naming the broadcast (exit status: ${status:-killed})"
        return 1
    fi
}

# Every publisher's media round in this pass, then the refused publishers and the browser close code.
run_matrix() {
    local pub sub broadcast from why allowed log started
    for pub in "${PUB_LIST[@]}"; do
        # An escaped `/` in the name, one segment holding a slash (one moq-transport namespace
        # field), so every client, grant, and relay carries it whole. Compat may run released
        # binaries that split it, and names scratch files after the broadcast, so it keeps a plain one.
        broadcast="interop-${pub}\\/$$-${RANDOM}.hang"
        [[ "$COMPAT" -eq 0 ]] || broadcast="interop-${pub}-$$-${RANDOM}.hang"
        echo "=== publisher: $pub  broadcast: $broadcast ==="
        if is_broken "$pub"; then
            for sub in "${SUB_LIST[@]}"; do
                echo "  FAIL  $pub -> $sub (publisher client unavailable)"
                record fail case=media publisher="$pub" subscriber="$sub" detail="publisher client unavailable"
            done
            overall=1
            continue
        fi
        # The broadcast's prefix, which AUTH_OK must deliver as minted.
        from=$(relay_next_line)
        start_publisher "$pub" "$pub" "$broadcast" "$(token_url --publish "$broadcast")"
        run_round "$pub" "$broadcast" "$PUB_PID" media "$from"
        if why=$(check_grant "$pub" "$LOGS/pub-$pub.log" "$(grant_line "$broadcast" "")"); then
            if prints_grant "$pub"; then
                echo "  PASS  $pub grant"
                record pass case=grant publisher="$pub" log="$LOGS/pub-$pub.log"
            fi
        else
            echo "  FAIL  $pub $why"
            record fail case=grant publisher="$pub" log="$LOGS/pub-$pub.log" detail="$why"
            overall=1
        fi
    done

    # Negative control for the tone checks: the Rust CLI swaps its channels' tones, which every
    # subscriber decodes fine but must refuse as the wrong tone, proving each one's check can fail.
    # The checks are the same in every pass, so the auto pass covers them.
    if [[ "$AUDIO" -eq 1 && "$VERSION" == auto ]]; then
        broadcast="interop-swapped-$$-${RANDOM}.hang"
        echo "=== publisher: rust  broadcast: $broadcast (tone $SWAPPED_TONE, subscribers expect $STEREO_TONE) ==="
        from=$(relay_next_line)
        start_publisher rust-swapped rust "$broadcast" "$(token_url --publish "$broadcast")" "$SWAPPED_TONE"
        run_round rust-swapped "$broadcast" "$PUB_PID" wrong-tone "$from"
    fi

    # A publisher whose token excludes its broadcast must withhold only that path,
    # keep its session up, and log the path; the Rust CLI then exits non-zero. No subscriber
    # may see the broadcast.
    for pub in "${PUB_LIST[@]}"; do
        if ! enforces_grant "$pub" || is_broken "$pub"; then continue; fi
        broadcast="interop-denied-${pub}-$$-${RANDOM}.hang"
        allowed="interop-allowed"
        echo "=== publisher: $pub  broadcast: $broadcast (token grants only $allowed) ==="
        from=$(relay_next_line)
        start_publisher "$pub-denied" "$pub" "$broadcast" "$(token_url --publish "$allowed")"
        run_round "$pub-denied" "$broadcast" "$PUB_PID" nothing "$from"
        log="$LOGS/pub-$pub-denied.log"
        if ! why=$(check_denied "$pub" "$log" "$broadcast" "$PUB_STATUS"); then
            echo "  FAIL  $pub publisher of $broadcast $why:"
            sed 's/^/        /' "$log" 2>/dev/null || true
            record fail case="withheld publisher" publisher="$pub" log="$log" detail="$why"
            overall=1
        elif ! why=$(check_grant "$pub" "$log" "$(grant_line "$allowed" "")"); then
            echo "  FAIL  $pub $why"
            record fail case="withheld publisher" publisher="$pub" log="$log" detail="$why"
            overall=1
        else
            echo "  PASS  $pub publisher withheld $broadcast"
            record pass case="withheld publisher" publisher="$pub" log="$log"
        fi
    done

    # The relay refuses a token that is not a JWT, and Chromium has to read the close code and
    # reason it sends. WebSocket must stop at the refused session without redialing, and surface
    # MalformedAuthToken.
    # Chromium is the strict peer here, so no Rust client stands in for it. The relay refuses
    # before any version is negotiated, so one pass covers it.
    if [[ "$VERSION" == auto ]] && needs js; then
        echo "=== browser close code ==="
        if is_broken js; then
            echo "  FAIL  refused session (browser client unavailable)"
            record fail case="refused session" subscriber=js detail="browser client unavailable"
            overall=1
        else
            started=$SECONDS
            if (cd "$CLIENTS/js" && bun close.ts --url "$URL" --timeout "$TIMEOUT") >"$HARNESS_RUN/close.log" 2>&1; then
                echo "  PASS  refused session ($((SECONDS - started))s)"
                record pass case="refused session" subscriber=js seconds=$((SECONDS - started)) log="$HARNESS_RUN/close.log"
            else
                echo "  FAIL  refused session ($((SECONDS - started))s)"
                record fail case="refused session" subscriber=js seconds=$((SECONDS - started)) log="$HARNESS_RUN/close.log" detail="close.ts failed"
                sed 's/^/        /' "$HARNESS_RUN/close.log" >&2 || true
                overall=1
            fi
        fi
    fi

}

# A publisher and fresh readers exercise on-demand claims through this run's relay.
run_claims_case() {
    local runtime="$1" transport="$2" name="claims-$1-$2" started=$SECONDS
    local prefix="claims-$1-$2-$$-$RANDOM" command=(bun)
    local cell=(case="claims $transport" publisher="$runtime" subscriber="$runtime" version=moq-lite-07 log="$LOGS/$name.log")
    [[ "$runtime" != js-native-node ]] || command=(node)
    if is_broken "$runtime"; then
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    harness_spawn "$name" "$LOGS/$name.log" timeout -k 3 "$TIMEOUT" "${command[@]}" "$CLIENTS/js-native/claims.ts" \
        "$(token_url --publish "$prefix")" "$(token_url --subscribe "$prefix")" "$prefix" "$transport"
    # Judged by its printed marker, as run_native is: the addon can crash during Bun's exit
    # teardown after every assertion has passed.
    harness_wait "$HARNESS_PID" || true
    if grep -qx 'claims resolved own-path=2 child-path=2 late-follow=1 absent=Unroutable' "$LOGS/$name.log"; then
        echo "  PASS  claims $runtime $transport"
        record pass "${cell[@]}" seconds=$((SECONDS - started))
    else
        echo "  FAIL  claims $runtime $transport"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="claim resolution failed"
        cat "$LOGS/$name.log"
        overall=1
    fi
}

# Standalone control peers use the same pinned draft, with OS-assigned endpoint ports.
run_control_case() {
    local runtime="$1" kind="$2" version name="$2-$1" started=$SECONDS
    local cell=(case="$kind" publisher=rust subscriber="$runtime" log="$LOGS/$name.log")
    version=$(pinned_version)
    local command=("$EXAMPLES/interop-control" "$kind" "$version" "${runtime##*-}")
    case "$kind" in
        status) cell=(case="wire track status" publisher=rust subscriber="$runtime" log="$LOGS/$name.log") ;;
        goaway) command=("$EXAMPLES/interop-goaway" "$version" "${runtime##*-}") ;;
        reverse-goaway)
            command=("$EXAMPLES/interop-goaway-client" "$version")
            cell=(case=goaway publisher="$runtime" subscriber=rust log="$LOGS/$name.log")
            ;;
    esac
    if is_broken "$runtime"; then
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    # Own the Rust launcher and its JS child together, including on a deadline or failure.
    harness_spawn "$name" "$LOGS/$name.log" timeout -k 3 "$TIMEOUT" "${command[@]}"
    if harness_wait "$HARNESS_PID"; then
        echo "  PASS  $kind rust <-> $runtime"
        record pass "${cell[@]}" seconds=$((SECONDS - started))
    else
        echo "  FAIL  $kind rust <-> $runtime"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="control peer failed"
        cat "$LOGS/$name.log"
        overall=1
    fi
}

run_replacement_case() {
    local runtime="$1" transport="$2" name="replace-$1-$2" started=$SECONDS
    local prefix="replace-$1-$2-$$-$RANDOM"
    local cell=(case="track replacement $transport" publisher="$runtime" subscriber="$runtime" version=moq-lite-07 log="$LOGS/$name.log")
    if is_broken "$runtime"; then
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    local command=(bun)
    [[ "$runtime" != js-native-node ]] || command=(node)
    harness_spawn "$name" "$LOGS/$name.log" timeout -k 3 "$TIMEOUT" \
        "${command[@]}" "$CLIENTS/js-native/replace.ts" \
        "$(token_url --publish "$prefix")" "$(token_url --subscribe "$prefix")" "$prefix" "$transport"
    # Judged by its printed marker, as run_native is: the addon can crash during Bun's exit
    # teardown after every assertion has passed.
    harness_wait "$HARNESS_PID" || true
    if grep -qx 'replacement automatic=64 immediate=2 resumed=2 past-edge-fetch=2' "$LOGS/$name.log"; then
        echo "  PASS  track replacement $runtime ($transport)"
        record pass "${cell[@]}" seconds=$((SECONDS - started))
    else
        echo "  FAIL  track replacement $runtime ($transport)"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="replacement did not reach the new track"
        cat "$LOGS/$name.log"
        overall=1
    fi
}

# The bytes the relay has inflated for plain readers, summed over every tier and role.
relay_inflated() {
    curl -sf --max-time 5 "$METRICS_URL" | awk '/^moq_relay_inflated_bytes_total\{/ { sum += $2 } END { print sum + 0 }'
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_catalog_publisher() {
    local fifo="$1"
    shift
    timeout -k 3 $((TIMEOUT * 2)) "$EXAMPLES/interop-catalog" "$@" <"$fifo" 9>&-
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_catalog_reader() {
    local runtime="$1"
    shift
    case "$runtime" in
        js-native-node) (cd "$CLIENTS/js-native" && timeout -k 3 "$TIMEOUT" node catalog.ts "$@") ;;
        js-native-bun) (cd "$CLIENTS/js-native" && timeout -k 3 "$TIMEOUT" bun catalog.ts "$@") ;;
    esac
}

# A Rust publisher's compressed catalog reaches a native JS reader on each of CATALOG_VERSIONS at
# once through the relay, which must inflate the stored DEFLATE group exactly once for the plain
# readers: its inflate counter grows by the catalog's inflated size, not a multiple of it.
run_catalog_fanout() {
    local runtime="$1" started=$SECONDS pid reader version before after bytes from got want readers=() why=""
    local name="catalog-$1" fifo="$LOGS/catalog-ack" broadcast="catalog-$1-$$-$RANDOM"
    local cell=(case="compressed catalog" publisher=rust subscriber="$runtime" log="$LOGS/$name-pub.log")
    if is_broken "$runtime"; then
        echo "  FAIL  compressed catalog rust -> $runtime (client unavailable)"
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    mkfifo "$fifo"
    exec 9<>"$fifo"
    from=$(relay_next_line)
    before=$(relay_inflated) || why="relay metrics unavailable"
    # Subtree grants, which a moq-transport request can name too.
    harness_spawn "$name-pub" "$LOGS/$name-pub.log" run_catalog_publisher "$fifo" "$(token_url --publish "$broadcast")" "$broadcast"
    pid="$HARNESS_PID"
    for version in "${CATALOG_VERSIONS[@]}"; do
        harness_spawn "$name-$version" "$LOGS/$name-$version.log" run_catalog_reader "$runtime" "$(token_url --subscribe "$broadcast")" "$broadcast" "$version"
        readers+=("$HARNESS_PID")
    done
    for reader in "${readers[@]}"; do harness_wait "$reader" || true; done
    for version in "${CATALOG_VERSIONS[@]}"; do
        want="catalog compression=none video=hd,sd audio=en,fr"
        [[ "$version" != moq-lite-07 ]] || want="catalog compression=deflate video=hd,sd audio=en,fr"
        # Like run_native, a verified result survives the NAPI addon's exit crash.
        grep -qx "$want" "$LOGS/$name-$version.log" || why="${why:-$version reader did not report: $want}"
    done
    printf 'clean end\n' >&9
    harness_wait "$pid" || true
    after=$(relay_inflated) || why="${why:-relay metrics unavailable}"
    bytes=$(sed -n 's/^catalog bytes=\([0-9]*\)$/\1/p' "$LOGS/$name-pub.log")
    got=$(relay_log_since "$from" | sed -n 's/.*conn{id=[0-9]* .*negotiated version=\([^ ]*\).*/\1/p' | sort | tr '\n' ' ')
    if [[ -z "$why" ]] && ! grep -qx 'catalog acknowledged' "$LOGS/$name-pub.log"; then
        why="publisher did not acknowledge"
    elif [[ -z "$why" && "$got" != "moq-lite-06 moq-lite-07 moq-lite-07 moq-transport-22 " ]]; then
        why="relay connections negotiated ${got:-nothing}"
    elif [[ -z "$why" && "$((after - before))" != "$bytes" ]]; then
        why="relay inflated $((after - before)) bytes, not the catalog's ${bytes:-?} once"
    fi
    if [[ -z "$why" ]]; then
        echo "  PASS  compressed catalog rust -> $runtime (${CATALOG_VERSIONS[*]}; one ${bytes}-byte inflate)"
        record pass "${cell[@]}" seconds=$((SECONDS - started))
    else
        echo "  FAIL  compressed catalog rust -> $runtime ($why)"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="$why"
        overall=1
        for version in "${CATALOG_VERSIONS[@]}"; do cat "$LOGS/$name-$version.log"; done
        cat "$LOGS/$name-pub.log"
        harness_reap "$pid"
    fi
    exec 9>&-
    rm "$fifo"
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_hls_publisher() {
    local fifo="$1" runtime="$2"
    shift 2
    case "$runtime" in
        rust) timeout -k 3 $((TIMEOUT * 2)) "$EXAMPLES/interop-hls" publish "$@" <"$fifo" 9>&- ;;
        js-native-node) (cd "$CLIENTS/js-native" && timeout -k 3 $((TIMEOUT * 2)) node hls.ts "$@" <"$fifo" 9>&-) ;;
        js-native-bun) (cd "$CLIENTS/js-native" && timeout -k 3 $((TIMEOUT * 2)) bun hls.ts "$@" <"$fifo" 9>&-) ;;
    esac
}

# A native JS publisher's declared join interval and groups match Rust's for the same frames, so
# an HLS edge numbers its segments alike: moq-mux and @moq/hang each publish one schedule through
# the relay, and the Rust reader's readout of the two broadcasts must be identical.
run_hls_grid() {
    local runtime="$1" started=$SECONDS publisher pid why="" want got
    local name="hls-$1" fifo="$LOGS/hls-ack" broadcast="hls-$1-$$-$RANDOM"
    local cell=(case="hls grid" publisher="$runtime" subscriber=rust log="$LOGS/$name-$runtime-read.log")
    if is_broken "$runtime"; then
        echo "  FAIL  hls grid $runtime -> rust (client unavailable)"
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    mkfifo "$fifo"
    exec 9<>"$fifo"
    for publisher in rust "$runtime"; do
        # Pin the native JS publisher to the pass's history version: moq-lite-06's relay copy serves live media alone.
        local version=()
        [[ "$publisher" == rust ]] || version=("$(history_version)")
        harness_spawn "$name-$publisher-pub" "$LOGS/$name-$publisher-pub.log" run_hls_publisher "$fifo" "$publisher" "$(token_url --publish "$broadcast-$publisher")" "$broadcast-$publisher" ${version[@]+"${version[@]}"}
        pid="$HARNESS_PID"
        harness_spawn "$name-$publisher-read" "$LOGS/$name-$publisher-read.log" timeout -k 3 "$TIMEOUT" "$EXAMPLES/interop-hls" read "$(token_url --subscribe "$broadcast-$publisher")" "$broadcast-$publisher"
        harness_wait "$HARNESS_PID" || why="${why:-$publisher groups unreadable}"
        printf 'clean end\n' >&9
        harness_wait "$pid" || true
        grep -qx 'hls acknowledged' "$LOGS/$name-$publisher-pub.log" || why="${why:-$publisher publisher did not acknowledge}"
    done
    want=$(grep '^hls ' "$LOGS/$name-rust-read.log" || true)
    got=$(grep '^hls ' "$LOGS/$name-$runtime-read.log" || true)
    if [[ -z "$why" && -z "$want" ]]; then
        why="rust published no groups"
    elif [[ -z "$why" && "$want" != "$got" ]]; then
        why="groups differ from rust"
    fi
    if [[ -z "$why" ]]; then
        echo "  PASS  hls grid $runtime -> rust (match moq-mux)"
        record pass "${cell[@]}" seconds=$((SECONDS - started))
    else
        echo "  FAIL  hls grid $runtime -> rust ($why)"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="$why"
        overall=1
        diff <(echo "$want") <(echo "$got") || true
        for publisher in rust "$runtime"; do cat "$LOGS/$name-$publisher-pub.log" "$LOGS/$name-$publisher-read.log"; done
    fi
    exec 9>&-
    rm "$fifo"
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_lite07_client() {
    local lang="$1"
    shift
    case "$lang" in
        rust) timeout -k 3 $((TIMEOUT * 2)) "$EXAMPLES/interop-lite07" "$@" ;;
        js-native-node) (cd "$CLIENTS/js-native" && timeout -k 3 $((TIMEOUT * 2)) node lite07.ts "$@") ;;
        js-native-bun) (cd "$CLIENTS/js-native" && timeout -k 3 $((TIMEOUT * 2)) bun lite07.ts "$@") ;;
        *)
            echo "unknown lite07 client: $lang" >&2
            return 1
            ;;
    esac
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_lite07_publisher() {
    local fifo="$1"
    shift
    run_lite07_client "$@" <"$fifo" 9>&- 8>&-
}

# shellcheck disable=SC2329  # invoked indirectly via harness_spawn
run_lite07_subscriber() {
    local fifo="$1"
    shift
    run_lite07_client "$@" >"$fifo" 8>&- 9>&-
}

# moq-lite-07's delivery features through the relay on one subscriber session: the TRACKS listing,
# time and multi-range anchors, a group fetch, a retracted group's skip, latest and lagged live
# joins, a SUBSCRIBE_UPDATE, a refresh, and the declared end, every frame checked by its timestamp.
# The subscriber's `live`, `tracks`, and `end` lines step the publisher, so nothing races a timer.
# See clients/rust/lite07.rs.
run_lite07_pair() {
    local pub="$1" sub="$2" pid subscriber_pid started=$SECONDS from line step why=""
    local name="lite07-$1-$2" broadcast="lite07-$1-$2-$$-$RANDOM"
    local commands="$LOGS/lite07-commands" steps="$LOGS/lite07-steps"
    local wire=moq-lite-07 want='lite07 clean tracks,time,ranges,fetch,skip,latest,age,live,update,refresh,listing,end,unlisted'
    local cell=(case=lite07 publisher="$pub" subscriber="$sub" version="$wire" log="$LOGS/$name-sub.log")
    if is_broken "$pub" || is_broken "$sub"; then
        echo "  FAIL  lite07 $pub -> $sub (client unavailable)"
        record fail "${cell[@]}" detail="client unavailable"
        overall=1
        return
    fi
    mkfifo "$commands" "$steps"
    # Open both ends so neither child startup nor a failed client can block the harness.
    exec 9<>"$commands" 8<>"$steps"
    from=$(relay_next_line)
    harness_spawn "$name-pub" "$LOGS/$name-pub.log" run_lite07_publisher "$commands" "$pub" publish "$(token_url --publish "$broadcast")" "$broadcast"
    pid="$HARNESS_PID"
    harness_spawn "$name-sub" "$LOGS/$name-sub.log" run_lite07_subscriber "$steps" "$sub" subscribe "$(token_url --subscribe "$broadcast")" "$broadcast"
    subscriber_pid="$HARNESS_PID"
    for step in live tracks end; do
        if ! read -r -t "$TIMEOUT" line <&8 || [[ "$line" != "$step" ]]; then
            why="subscriber did not reach $step"
            break
        fi
        printf '%s\n' "$line" >&9
    done
    local status=0
    harness_wait "$subscriber_pid" || status=$?
    if [[ -z "$why" ]] && ! grep -qx "$want" "$LOGS/$name-sub.log"; then
        why="subscriber did not finish cleanly"
    elif [[ -z "$why" && "$sub" == rust && "$status" -ne 0 ]]; then
        # Like run_native, a native JS verdict survives the NAPI addon's exit crash; Rust has none.
        why="subscriber exited $status after its clean read"
    fi
    if [[ -z "$why" ]]; then
        printf 'clean end\n' >&9
        harness_wait "$pid" || true
        if ! check_versions "lite07 $pub -> $sub" "$from" "$wire"; then
            why="a relay connection negotiated another version"
        elif ! grep -qx 'lite07 acknowledged' "$LOGS/$name-pub.log"; then
            why="publisher did not acknowledge"
        fi
    else
        harness_reap "$pid"
    fi
    if [[ -z "$why" ]]; then
        echo "  PASS  lite07 $pub -> $sub (${want#lite07 clean })"
        record pass "${cell[@]}" seconds=$((SECONDS - started))
    else
        # The last step the subscriber passed names where it stopped.
        step=$(grep -o 'lite07 step=[a-z]* ok' "$LOGS/$name-sub.log" | tail -n 1 || true)
        echo "  FAIL  lite07 $pub -> $sub ($why${step:+; last passed: ${step#lite07 }})"
        record fail "${cell[@]}" seconds=$((SECONDS - started)) detail="$why"
        overall=1
        cat "$LOGS/$name-pub.log" "$LOGS/$name-sub.log"
    fi
    exec 9>&- 8>&-
    rm "$commands" "$steps"
}

# This checkout's CLI FETCH and finite track tails in this pass, then the lite drop lanes.
run_tails() {
    local runtime version transport
    echo "=== CLI FETCH close ==="
    local pub sub
    for pub in rust js-native-node js-native-bun; do
        [[ "$pub" == rust ]] || needs "$pub" || continue
        for sub in rust js-native-node js-native-bun; do
            [[ "$sub" == rust ]] || needs "$sub" || continue
            run_fetch_round "$pub" "$sub"
        done
    done
    for runtime in js-native-node js-native-bun; do
        needs "$runtime" || continue
        for sub in rust js-native-node js-native-bun; do
            [[ "$sub" == rust ]] || needs "$sub" || continue
            run_fetch_round "$runtime" "$sub" history
        done
    done
    echo "=== late join ==="
    run_late_pair rust rust
    for runtime in js-native-node js-native-bun; do
        if needs "$runtime"; then
            run_late_pair rust "$runtime"
            run_late_pair "$runtime" rust
        fi
    done
    echo "=== finite track tails ==="
    run_tail_pair rust rust
    for runtime in js-native-node js-native-bun; do
        if needs "$runtime"; then
            run_tail_pair rust "$runtime"
            run_tail_pair "$runtime" rust
            if [[ "$VERSION" == moq-transport-* ]]; then
                run_tail_pair rust "$runtime" datagram
                run_tail_pair "$runtime" rust datagram
                run_control_case "$runtime" status
                run_control_case "$runtime" goaway
                [[ "$runtime" != js-native-bun ]] || run_control_case "$runtime" reverse-goaway
                run_tail_pair "$runtime" rust "track status"
            fi
        fi
    done
    # The compress, metadata, compressed catalog, and drop lanes pin their own versions.
    [[ "$VERSION" == auto ]] || return 0
    echo "=== moq-lite-07 delivery ==="
    run_lite07_pair rust rust
    for runtime in js-native-node js-native-bun; do
        needs "$runtime" || continue
        run_lite07_pair rust "$runtime"
        run_lite07_pair "$runtime" rust
    done
    run_tail_pair rust rust meta moq-lite-07
    # A lite-07 datagram-only track reaches a moq-transport subscriber through the relay.
    run_tail_pair rust rust datagram moq-transport-22 moq-lite-07
    for runtime in js-native-node js-native-bun; do
        needs "$runtime" || continue
        run_tail_pair rust "$runtime" datagram moq-transport-22 moq-lite-07
        run_replacement_case "$runtime" websocket
        run_replacement_case "$runtime" webtransport
        for version in "${COMPRESS_VERSIONS[@]}"; do
            run_tail_pair rust "$runtime" compress "$version"
            run_tail_pair "$runtime" rust compress "$version"
        done
        run_tail_pair rust "$runtime" meta moq-lite-07
        run_tail_pair "$runtime" rust meta moq-lite-07
        run_catalog_fanout "$runtime"
        run_hls_grid "$runtime"
        if [[ "$COMPAT" -eq 0 ]]; then
            for transport in websocket webtransport; do
                run_claims_case "$runtime" "$transport"
            done
        fi
    done
    if needs js-native-node; then
        for version in "${DROP_VERSIONS[@]}"; do
            run_drop_pair rust js-native-node "$version"
            run_drop_pair js-native-node rust "$version"
        done
    fi
}

run_passes() {
    local shard="$1" TIMEFORMAT
    for VERSION in "${VERSION_LIST[@]}"; do
        LOGS="$HARNESS_RUN"
        if [[ "$VERSION" != auto ]]; then
            echo "##### version: $VERSION ($shard) #####"
            LOGS="$HARNESS_RUN/$VERSION"
            mkdir -p "$LOGS"
        fi
        if [[ "$shard" != tails ]]; then
            TIMEFORMAT="interop matrix ($VERSION): $TIMINGS"
            [[ "$TAIL_ONLY" -eq 1 || "$FINISH_ONLY" -eq 1 ]] || { time run_matrix; }
            TIMEFORMAT="interop finish ($VERSION): $TIMINGS"
            [[ "$IN_TREE" -eq 0 || "$TAIL_ONLY" -eq 1 ]] || { time run_finishes; }
        fi
        if [[ "$shard" != matrix && "$IN_TREE" -eq 1 && "$FINISH_ONLY" -eq 0 ]]; then
            TIMEFORMAT="interop tails ($VERSION): $TIMINGS"
            time run_tails
        fi
    done
}

# Report dropped producers even when the case that lost the end passed.
check_unfinished() {
    local unfinished log warning='track::Producer dropped without finish()'
    unfinished=$(grep -rlF --include='*.log' "$warning" "$HARNESS_RUN" || true)
    if [[ -n "$unfinished" ]]; then
        while IFS= read -r log; do
            echo "  FAIL  $warning in $log"
            record fail case="unfinished producer" version=all log="$log" detail="$warning"
        done <<<"$unfinished"
        overall=1
    fi
}

# The tail lanes use only the staged Rust and native JS clients. Share those
# artifacts and the auth server, and give the tails a private relay and run
# directory so their log slices and inflate counter contain only tail traffic.
tail_shard() {
    HARNESS_RUNS=$(dirname "$HARNESS_RUN")
    HARNESS_PIDS=() HARNESS_LABELS=() HARNESS_STATES=() HARNESS_PORTS=()
    harness_begin interop-tails "$RERUN"
    harness_port relay
    TIMEFORMAT="interop tail relay startup: $TIMINGS"
    time start_relay "$HARNESS_PORT"
    run_passes tails
    check_unfinished
    if [[ "$overall" -ne 0 ]]; then
        echo "interop: tail failures detected, see $HARNESS_RUN/relay.log" >&2
    fi
    exit "$overall"
}

tail_pid=
# shellcheck disable=SC2329 # invoked from traps
finish_with_tail() {
    local status="$1"
    if [[ -n "$tail_pid" ]]; then
        # Allow the shard's trap to reap its fixture groups and release ports.
        kill -TERM %tail_shard 2>/dev/null || true
        wait "$tail_pid" || true
    fi
    harness_finish "$status"
}

if [[ "$MEDIA" -eq 1 ]]; then
    # One token for the whole run: every media case publishes and watches its own broadcast.
    MEDIA_URL=$(token_url --publish '' --subscribe '')
    # Media output and lifecycle, browser to browser, against the deterministic fixture. The
    # negative controls below inject a defect and name the assertion that has to catch it; each
    # passes only by failing there, which is what keeps the positive run from being vacuous.
    if is_broken js; then
        echo "  FAIL  media checks (browser client unavailable)"
        for engine in "${MEDIA_ENGINE_LIST[@]}"; do media_runs fail_media "$engine"; done
        overall=1
    else
        echo "=== media output and lifecycle ==="
        for engine in "${MEDIA_ENGINE_LIST[@]}"; do media_runs run_media "$engine"; done
    fi
elif [[ "$NEGATIVE" -eq 1 ]]; then
    # Negative control: no publisher. Every subscriber must FAIL (time out with
    # no data), proving the harness can actually report failure.
    echo "=== negative control: subscribers expect NO data ==="
    run_round "none" "interop-missing-$$-$RANDOM.hang" "" nothing "$(relay_next_line)"
elif [[ "$SHARDING" == parallel ]]; then
    trap 'finish_with_tail "$?"' EXIT
    trap 'finish_with_tail 130; exit 130' INT
    trap 'finish_with_tail 143; exit 143' TERM
    tail_shard &
    tail_pid=$!
    run_passes matrix
    wait "$tail_pid" || overall=1
    tail_pid=
else
    run_passes all
fi

[[ "$IN_TREE" -eq 0 ]] || check_unfinished

if [[ "$overall" -eq 0 ]]; then
    echo "interop: all checks passed"
else
    # The relay's view is often the only place that says WHY a session died
    # (auth rejection, protocol error, close codes), so surface it on failure.
    echo "interop: FAILURES detected" >&2
    echo "--- relay log (last 150 lines) ---" >&2
    tail -n 150 "$HARNESS_RUN/relay.log" 2>/dev/null | sed 's/^/  relay: /' >&2 || true
fi
exit "$overall"
