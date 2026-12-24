#!/usr/bin/env bash
# Plays a tone in headless Chromium and in the native `moq play` over a seeded, impaired UDP path,
# and grades what each heard.
#
# One row is one player playing one codec through one shaper profile, for --duration seconds of
# audio. The `native` runtime plays on a private null sink; `chromium` is the browser's. See
# README.md for the profiles, the metric contract, and the void rules.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi

AQ_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$AQ_DIR/../.." && pwd)
CLIENT="$AQ_DIR/clients/js"
# The rates and sizes the A/V rows encode, which their analysis grades against.
LADDER="$AQ_DIR/ladder.json"

# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$AQ_DIR/../lib/harness.sh"

# Captured before the parse consumes it, so the rerun command carries every flag.
RERUN="$(harness_env AQ_PROFILE RELAY_BIN)just test audio-quality$(harness_argv "$@")"

# The flags that pick rows, which matrix.ts checks and expands.
SELECT=()
PROFILES=()
CODECS=()
SEED=7
OUT=""
LIST=0
ENFORCE=0
CAPTURE=0
TRACE=0
LISTEN=0
PROFILE="${AQ_PROFILE:-debug}"

need() {
    if [[ $2 -lt 2 || -z "${3:-}" || "${3:-}" == -* ]]; then
        echo "error: $1 requires a value" >&2
        exit 2
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --profiles)
            need "$1" $# "${2:-}"
            PROFILES=("$1" "$2")
            shift 2
            ;;
        --replays)
            # Only the recorded traces: seconds, and no browser, relay, or shaper.
            PROFILES=("$1")
            shift
            ;;
        --av)
            PROFILES=("$1")
            shift
            ;;
        --runtimes | --clips | --duration)
            need "$1" $# "${2:-}"
            SELECT+=("$1" "$2")
            shift 2
            ;;
        --codecs)
            need "$1" $# "${2:-}"
            CODECS=("$1" "$2")
            shift 2
            ;;
        --seed)
            need "$1" $# "${2:-}"
            SEED="$2"
            shift 2
            ;;
        --out)
            need "$1" $# "${2:-}"
            OUT="$2"
            shift 2
            ;;
        --list)
            LIST=1
            shift
            ;;
        --capture)
            CAPTURE=1
            shift
            ;;
        --trace)
            TRACE=1
            CAPTURE=1
            shift
            ;;
        --enforce)
            ENFORCE=1
            shift
            ;;
        --listen)
            # Real speech and music instead of the tone, recorded rather than graded. --profiles picks
            # among the listening profiles.
            LISTEN=1
            SELECT+=("$1")
            shift
            ;;
        *)
            echo "unknown arg: $1" >&2
            exit 2
            ;;
    esac
done

if [[ ! "$SEED" =~ ^[0-9]+$ ]]; then
    echo "error: --seed must be a non-negative integer (got '$SEED')" >&2
    exit 2
fi

need_tools() {
    local tool
    for tool in "$@"; do
        command -v "$tool" >/dev/null 2>&1 || {
            echo "error: $tool not found; run inside 'nix develop'" >&2
            exit 1
        }
    done
}
need_tools bun

DURATION=""
ROWS=()
TRACES=()
selected=$(bun "$CLIENT/matrix.ts" ${PROFILES[@]+"${PROFILES[@]}"} ${CODECS[@]+"${CODECS[@]}"} ${SELECT[@]+"${SELECT[@]}"})
while read -r kind value; do
    case "$kind" in
        duration) DURATION="$value" ;;
        row) ROWS+=("$value") ;;
        trace) TRACES+=("$value") ;;
    esac
done <<<"$selected"

is_av() { [[ "$1" == av-* ]]; }

if [[ $LIST -eq 0 && -n "$OUT" && -d "$OUT" ]] && [[ -n "$(ls -A "$OUT" 2>/dev/null)" ]]; then
    echo "error: --out $OUT is not empty; remove it or name a new directory" >&2
    exit 2
fi

# Every profile but the control adapts. The element and the player require a unit on a fixed delay.
delay_of() {
    case "$1" in
        fixed-250) echo "250ms" ;;
        *) echo "auto" ;;
    esac
}

# The path treatment, as moq-shaper flags. Loss, reorder, and rate limits stay off but for
# `congestion`: the buffer's job is absorbing arrival spread, and congestion response would make a
# failure hard to attribute, so one profile holds the stall a congested queue causes on its own.
shaper_of() {
    case "$1" in
        near-zero | fixed-250) ;;
        mild) echo "--delay 5ms --jitter 5ms --jitter-model gaussian --shared" ;;
        wide) echo "--delay 40ms --jitter 40ms --jitter-model gaussian --shared" ;;
        bursty | step | congestion) echo "--profile $1" ;;
        # Listening: the relay evicts groups past a short max age while the same queue backs up.
        evict) echo "--profile congestion" ;;
        drift-slow | drift-fast | bluetooth) ;;
        av-*) echo "--profile $AQ_DIR/profiles/$1.toml" ;;
    esac
}

# What a row plays: the tone alone, or the media QA pattern's tone beside its picture as a ladder.
broadcast_of() {
    if [[ $LISTEN -eq 1 ]]; then
        echo "clip-$1$(clip_variant "$2").hang"
    elif is_av "$2"; then
        echo "av-$1.hang"
    else
        echo "tone-$1.hang"
    fi
}

# The publisher a listening profile needs: a short max age, or a fast or slow media clock.
clip_variant() {
    case "$1" in
        evict) echo "-evict" ;;
        drift-slow) echo "-slow" ;;
        drift-fast) echo "-fast" ;;
    esac
}

# Which rows need which player: the page and Playwright, or the native build and a null sink.
BROWSER=0
NATIVE=0
for tag in "${ROWS[@]}"; do
    case "$tag" in
        chromium-*) BROWSER=1 ;;
        native-*) NATIVE=1 ;;
    esac
done

# A trace's codec and rate are its recording's, so replay.ts names those rows.
joined() {
    local IFS=,
    echo "$*"
}
replay=(bun "$CLIENT/replay.ts" --traces "$AQ_DIR/traces" --profiles "$(joined "${TRACES[@]}")")
replay+=(${CODECS[@]+"${CODECS[@]}"})
REPLAYS=()
if [[ ${#TRACES[@]} -gt 0 ]]; then
    listed=$("${replay[@]}" --list)
    mapfile -t REPLAYS <<<"$listed"
    [[ -n "$listed" ]] || REPLAYS=()
fi

if [[ $LIST -eq 1 ]]; then
    printf '%s\n' "${ROWS[@]}" "${REPLAYS[@]}"
    echo "${#ROWS[@]} rows at ${DURATION}s each, seed $SEED; ${#REPLAYS[@]} replays of their recorded trace" >&2
    exit 0
fi

[[ ${#ROWS[@]} -eq 0 ]] || need_tools cargo ffmpeg jq
[[ $NATIVE -eq 0 ]] || need_tools python3 pulseaudio

harness_begin audio-quality "$RERUN"

echo "installing the workspace..."
(cd "$CLIENT" && uv run --no-project python "$WORKSPACE/sh/js/install.py" frozen)

failed=0
# The listening rows that played and were impaired as their profile says: what listen.ts exports.
LISTENED=()
# A listening run is evidence for ears, so keep it even when it passes.
[[ $LISTEN -eq 0 ]] || export HARNESS_KEEP="${HARNESS_KEEP:-1}"

# The live rows need the relay, the publishers, the shaper, and a player; replays need none of it.
if [[ ${#ROWS[@]} -gt 0 ]]; then
    # ── build ───────────────────────────────────────────────────────────────
    flag=()
    [[ "$PROFILE" == "debug" ]] || flag=(--profile "$PROFILE")
    # The native rows play through the same binary that publishes, built with its speaker.
    [[ $NATIVE -eq 0 ]] || flag+=(--features moq-cli/play)
    echo "building moq-relay, moq, moq-shaper ($PROFILE)..."
    (cd "$WORKSPACE" && cargo build --locked ${flag[@]+"${flag[@]}"} -p moq-relay -p moq-cli -p moq-shaper)
    TARGET_BASE="${CARGO_TARGET_DIR:-$WORKSPACE/target}"
    RELAY="${RELAY_BIN:-$TARGET_BASE/$PROFILE/moq-relay}"
    MOQ="$TARGET_BASE/$PROFILE/moq"
    SHAPER="$TARGET_BASE/$PROFILE/moq-shaper"

    # Into the run directory: vite empties its output first, so a shared dist/ would vanish under a
    # concurrent run's page loads.
    if [[ $BROWSER -eq 1 ]]; then
        echo "building the page..."
        (
            cd "$CLIENT"
            bunx vite build --outDir "$HARNESS_RUN/page" --emptyOutDir
        )
    fi

    # A cold build leaves hundreds of MB dirty, and on the nightly runner each periodic writeback
    # burst stalls the page's main thread for ~300 ms, so the first row would grade the build's
    # flush instead of the player. Flush it before any row plays.
    echo "flushing the build to disk..."
    sync

    # ── relay ───────────────────────────────────────────────────────────────
    harness_port relay
    RELAY_PORT="$HARNESS_PORT"
    RELAY_URL="http://127.0.0.1:$RELAY_PORT"
    sed "s/4443/$RELAY_PORT/g" "$AQ_DIR/relay.toml" >"$HARNESS_RUN/relay.toml"
    harness_spawn relay "$HARNESS_RUN/relay.log" "$RELAY" "$HARNESS_RUN/relay.toml"
    if ! harness_ready "$RELAY_URL/certificate.sha256" 30 "$HARNESS_PID"; then
        echo "relay never became ready" >&2
        sed 's/^/  relay: /' "$HARNESS_RUN/relay.log" >&2 || true
        exit 1
    fi
    harness_endpoint relay "$RELAY_URL"

    # ── publishers ──────────────────────────────────────────────────────────
    # A sine tone, never silent, so any quiet quantum at the player's output is a gap or a stall.
    # The publishers talk to the relay directly: impairing the ingest would grade the receiver on a
    # stream already damaged before it was published. The AAC arm keeps ffmpeg's default PES
    # packing, whose multi-frame bursts are the flush-span shape the reporter measured on the public
    # relay (#3477).
    # shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
    publish_opus() {
        ffmpeg -hide_banner -v error -re -f lavfi -i "sine=frequency=440:sample_rate=48000" \
            -ac 2 -c:a libopus -b:a 128k \
            -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000 - |
            "$MOQ" --connect "$RELAY_URL" --broadcast "tone-opus.hang" import fmp4
    }

    # shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
    publish_aac() {
        ffmpeg -hide_banner -v error -re -f lavfi -i "sine=frequency=440:sample_rate=44100" \
            -ac 2 -c:a aac -b:a 128k -f mpegts - |
            "$MOQ" --connect "$RELAY_URL" --broadcast "tone-aac.hang" import ts
    }

    # The media QA pattern, as the native media QA publisher sends it (test/interop's
    # `run_native_media`): a frame counter over a sweeping bar, and a tone stepping through its table,
    # both off ffmpeg's timestamps. The picture goes out as ladder.json's constant-rate rungs, so each
    # rung's bitrate there is what it costs on the wire, and the player has a ladder to adapt along.
    # The analysis reads the same file, since the catalog need not declare a bitrate.
    # shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
    publish_av() {
        local codec="$1" rate="$2" picture tone encoder audio graph rungs
        picture=$(cd "$WORKSPACE/test/interop/clients/js" && bun src/native.ts video)
        tone=$(cd "$WORKSPACE/test/interop/clients/js" && bun src/native.ts audio "$rate")
        case "$codec" in
            opus) encoder=(-c:a libopus) ;;
            aac) encoder=(-c:a aac) ;;
        esac
        audio=$(jq -er .audio "$LADDER")
        graph=$(jq -er '.video | "[0:v]split=\(length)\([keys[] | "[s\(.)]"] | add);" +
            (to_entries | map("[s\(.key)]scale=\(.value.width):\(.value.height)[v\(.key)]") | join(";"))' "$LADDER")
        # Half a second of VBV buffer holds each rung to its rate.
        rungs=$(jq -er '.video | to_entries | map(.key as $i | .value.bitrate as $b |
            "-map [v\($i)] -c:v:\($i) libx264 -b:v:\($i) \($b) -minrate:v:\($i) \($b) -maxrate:v:\($i) \($b) -bufsize:v:\($i) \($b / 2)") |
            join(" ")' "$LADDER")
        read -ra rungs <<<"$rungs"
        ffmpeg -hide_banner -v error -re -f lavfi -i "$picture" -re -f lavfi -i "$tone" \
            -filter_complex "$graph" "${rungs[@]}" -map 1:a \
            -profile:v baseline -preset ultrafast -pix_fmt yuv420p \
            -x264-params "keyint=30:min-keyint=30:scenecut=0:nal-hrd=cbr" "${encoder[@]}" -b:a "$audio" \
            -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000 - |
            "$MOQ" --connect "$RELAY_URL" --broadcast "av-$codec.hang" import fmp4
    }

    # A clip looped, as Opus over fMP4 like the tone. `-evict` declares a 500 ms max age, so the
    # relay drops what a congested queue holds longer; `-slow` and `-fast` run the media clock 0.1%
    # off the wall clock, as a publisher's capture device drifts.
    # shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
    publish_clip() {
        local clip="$1" variant="$2" pace=(-re) age=()
        case "$variant" in
            -slow) pace=(-readrate 0.999) ;;
            -fast) pace=(-readrate 1.001) ;;
            -evict) age=(--max-age 500ms) ;;
        esac
        ffmpeg -hide_banner -v error "${pace[@]}" -stream_loop -1 -i "$AQ_DIR/clips/$clip.opus" \
            -ac 2 -c:a libopus -b:a 128k \
            -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000 - |
            "$MOQ" --connect "$RELAY_URL" --broadcast "clip-$clip$variant.hang" import ${age[@]+"${age[@]}"} fmp4
    }

    if [[ $LISTEN -eq 1 ]]; then
        declare -A started=()
        for tag in "${ROWS[@]}"; do
            IFS=- read -r _ clip _ profile <<<"$tag"
            # Push-to-talk publishes from the page's microphone, not a file.
            [[ "$profile" != ptt ]] || continue
            variant=$(clip_variant "$profile")
            [[ -z "${started[$clip$variant]:-}" ]] || continue
            started[$clip$variant]=1
            harness_spawn "pub-$clip$variant" "$HARNESS_RUN/pub-$clip$variant.log" publish_clip "$clip" "$variant"
        done
    fi

    # Only the publishers some row plays.
    for codec in opus aac; do
        [[ $LISTEN -eq 0 ]] || break
        tone=0
        av=0
        for tag in "${ROWS[@]}"; do
            IFS=- read -r _ row_codec row_rate profile <<<"$tag"
            [[ "$row_codec" == "$codec" ]] || continue
            rate="$row_rate"
            if is_av "$profile"; then av=1; else tone=1; fi
        done
        [[ $tone -eq 0 ]] || harness_spawn "pub-$codec" "$HARNESS_RUN/pub-$codec.log" "publish_$codec"
        [[ $av -eq 0 ]] || harness_spawn "pub-av-$codec" "$HARNESS_RUN/pub-av-$codec.log" publish_av "$codec" "$rate"
    done

    # ── rows ────────────────────────────────────────────────────────────────
    # One shaper port for the run: rows play one at a time.
    harness_port shaper
    SHAPER_PORT="$HARNESS_PORT"

    echo ""
    echo "running ${#ROWS[@]} rows at ${DURATION}s each (seed $SEED)"
    row=0
    for tag in "${ROWS[@]}"; do
        row=$((row + 1))
        IFS=- read -r _ codec _ profile <<<"$tag"
        # Push-to-talk plays both players in one run, below.
        [[ "$profile" != ptt ]] || continue
        echo ""
        echo "── $tag ──"

        # shellcheck disable=SC2046  # the profile's flags are meant to split
        harness_spawn "shaper-$tag" "$HARNESS_RUN/shaper-$tag.log" "$SHAPER" \
            --listen "127.0.0.1:$SHAPER_PORT" --target "127.0.0.1:$RELAY_PORT" --seed "$SEED" $(shaper_of "$profile")
        shaper_pid="$HARNESS_PID"
        # It prints its seed and profile once bound; a page dialing before that would lose its handshake.
        until grep -q '^shaper:' "$HARNESS_RUN/shaper-$tag.log" 2>/dev/null; do
            if harness_exited "$shaper_pid"; then
                echo "shaper exited before binding for $tag" >&2
                sed 's/^/  shaper: /' "$HARNESS_RUN/shaper-$tag.log" >&2 || true
                exit 1
            fi
            sleep 0.05
        done
        # A profile's steps are timed from here, which the analysis places on the page's clock.
        date +%s%3N >"$HARNESS_RUN/shaper-$tag.start"

        # A listening row records what the player rendered; the Bluetooth row mutes for 2 s in 6,
        # waking a simulated Bluetooth sink on each unmute.
        listen=()
        if [[ $LISTEN -eq 1 ]]; then
            listen=(--record)
            [[ "$profile" != bluetooth ]] || listen+=(--mute "6000,2000" --bluetooth 250)
        fi
        status=0
        if [[ "$tag" == native-* ]]; then
            # A null sink per row, so no row inherits another's device state.
            harness_spawn "driver-$tag" "$HARNESS_RUN/driver-$tag.log" \
                python3 "$AQ_DIR/../lib/pulse.py" --dir "$HARNESS_RUN/pulse-$tag" -- \
                bun "$CLIENT/native.ts" \
                --moq "$MOQ" \
                --url "https://127.0.0.1:$SHAPER_PORT" \
                --fingerprint "$RELAY_URL/certificate.sha256" \
                --broadcast "$(broadcast_of "$codec" "$profile")" \
                --delay "$(delay_of "$profile")" \
                --duration "$DURATION" \
                --tag "$tag" \
                --out "$HARNESS_RUN" ${listen[@]+"${listen[@]}"}
        else
            capture_args=(${listen[@]+"${listen[@]}"})
            [[ $CAPTURE -eq 0 ]] || capture_args+=(--capture)
            [[ $TRACE -eq 0 ]] || capture_args+=(--trace)
            harness_spawn "driver-$tag" "$HARNESS_RUN/driver-$tag.log" bun "$CLIENT/driver.ts" \
                --url "http://127.0.0.1:$SHAPER_PORT" \
                --fingerprint "$RELAY_URL/certificate.sha256" \
                --broadcast "$(broadcast_of "$codec" "$profile")" \
                --page "$HARNESS_RUN/page" \
                --delay "$(delay_of "$profile")" \
                --duration "$DURATION" \
                --tag "$tag" \
                --out "$HARNESS_RUN" "${capture_args[@]}"
        fi
        harness_wait "$HARNESS_PID" || status=$?
        if [[ $status -ne 0 ]]; then
            failed=1
            sed 's/^/  driver: /' "$HARNESS_RUN/driver-$tag.log" >&2 || true
        fi

        # SIGTERM, not the harness's SIGKILL: the shaper prints its counters and checks the profile
        # acted on the way out, and exits nonzero if it did not.
        kill -TERM -- -"$shaper_pid" 2>/dev/null || true
        shaper_status=0
        harness_wait "$shaper_pid" || shaper_status=$?
        echo "$shaper_status" >"$HARNESS_RUN/shaper-$tag.status"

        # A listening row is heard and scored from its recording, below, not graded, and only if its
        # player played and its impairment acted.
        if [[ $LISTEN -eq 1 ]]; then
            if [[ $shaper_status -ne 0 ]]; then
                echo "$tag: the shaper's profile never acted (status $shaper_status); not a $profile recording" >&2
                failed=1
            elif [[ $status -eq 0 ]]; then
                LISTENED+=("$tag")
            fi
            continue
        fi
        analyze=(bun "$CLIENT/analyze.ts" --run "$HARNESS_RUN" --row "$tag")
        ! is_av "$profile" || analyze+=(--shaper-profile "$AQ_DIR/profiles/$profile.toml" --ladder "$LADDER")
        "${analyze[@]}" >"$HARNESS_RUN/$tag.summary.md" || {
            echo "analyze failed for $tag" >&2
            failed=1
        }
    done

    # ── push-to-talk ────────────────────────────────────────────────────────
    # One run plays both players at once, straight off the relay: the page publishes the speech clip
    # from its microphone, presses and releases it, and records what each player rendered.
    if [[ " ${ROWS[*]} " == *"-ptt "* ]]; then
        echo ""
        echo "── push-to-talk ──"
        ptt=(bun "$CLIENT/ptt.ts" --relay "$RELAY_URL" --clip "$AQ_DIR/clips/speech.opus" --duration "$DURATION" --out "$HARNESS_RUN")
        [[ " ${ROWS[*]} " != *" native-speech-48000-ptt "* ]] || ptt+=(--moq "$MOQ")
        harness_spawn ptt "$HARNESS_RUN/ptt.log" "${ptt[@]}"
        status=0
        harness_wait "$HARNESS_PID" || status=$?
        if [[ $status -ne 0 ]]; then
            failed=1
            sed 's/^/  ptt: /' "$HARNESS_RUN/ptt.log" >&2 || true
        else
            for tag in "${ROWS[@]}"; do [[ "$tag" != *-ptt ]] || LISTENED+=("$tag"); done
        fi
    fi
fi

# ── replays ─────────────────────────────────────────────────────────────────
# Simulated time, so the whole set takes seconds, and deterministic, so the budgets are exact.
if [[ ${#REPLAYS[@]} -gt 0 ]]; then
    echo ""
    echo "replaying ${#REPLAYS[@]} rows"
    "${replay[@]}" --out "$HARNESS_RUN" || failed=1
    for tag in "${REPLAYS[@]}"; do
        bun "$CLIENT/analyze.ts" --run "$HARNESS_RUN" --row "$tag" >"$HARNESS_RUN/$tag.summary.md" || {
            echo "analyze failed for $tag" >&2
            failed=1
        }
    done
fi

# ── listen ──────────────────────────────────────────────────────────────────
# Aligned, loudness-matched WAVs of every recording beside its clip, a blinded A/B page, and the
# click detector's counts, under listen/.
if [[ $LISTEN -eq 1 ]]; then
    echo ""
    bun "$CLIENT/listen.ts" --run "$HARNESS_RUN" --clips "$AQ_DIR/clips" --out "$HARNESS_RUN/listen" \
        --rows "$(joined ${LISTENED[@]+"${LISTENED[@]}"})" || failed=1
fi

# ── grade ───────────────────────────────────────────────────────────────────
# A listening run has nothing to grade: its rows are for ears.
if [[ $LISTEN -eq 0 ]]; then
    echo ""
    grade=(bun "$CLIENT/grade.ts" --run "$HARNESS_RUN" --budgets "$AQ_DIR/budgets.json")
    [[ $ENFORCE -eq 0 ]] || grade+=(--enforce)
    "${grade[@]}" || failed=1
fi

if [[ -n "$OUT" ]]; then
    mkdir -p "$OUT"
    cp -R "$HARNESS_RUN/." "$OUT/"
    echo "saved: $OUT"
fi
[[ $LISTEN -eq 0 ]] || echo "listen: open ${OUT:-$HARNESS_RUN}/listen/index.html"

exit "$failed"
