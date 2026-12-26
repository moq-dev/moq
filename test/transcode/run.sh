#!/usr/bin/env bash
# Move live media through a real ingest, `moq transcode` and a real gateway, then grade
# the capture with FFmpeg. See README.md.
set -euo pipefail

ROWS=("$@")
((${#ROWS[@]})) || ROWS=(rtmp-whep whip-hls ts-ac3)
for row in "${ROWS[@]}"; do
    case "$row" in
        rtmp-whep | whip-hls | ts-ac3 | hevc | interlaced) ;;
        *)
            echo "unknown row '$row': rtmp-whep, whip-hls, ts-ac3, hevc, interlaced" >&2
            exit 2
            ;;
    esac
done

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source test/lib/harness.sh
harness_begin transcode "just test transcode ${ROWS[*]}"
# Chromium times sound against picture live, so that row runs last and alone: a busy host makes it late.
alone=()
others=()
for row in "${ROWS[@]}"; do
    if [[ "$row" == rtmp-whep ]]; then alone=("$row"); else others+=("$row"); fi
done
ROWS=("${others[@]}" "${alone[@]}")
for row in "${ROWS[@]}"; do harness_result "not run" suite=transcode case="$row"; done

uv run --no-project python sh/js/install.py frozen
cargo build --locked -p moq-relay -p moq-cli --features moq-cli/transcode,moq-cli/openh264
for bin in moq moq-relay; do
    harness_stage "$bin" "${CARGO_TARGET_DIR:-target}/debug/$bin"
done
MOQ="$HARNESS_RUN/moq"

harness_port relay
ADDR="127.0.0.1:$HARNESS_PORT"
RELAY="http://$ADDR"
harness_spawn relay "$HARNESS_RUN/relay.log" "$HARNESS_RUN/moq-relay" test/stream-credit/relay.toml \
    --listen "$ADDR" --web-http-listen "$ADDR"
harness_ready "$RELAY/certificate.sha256" 30 "$HARNESS_PID"

# Generate `clip NAME SIZE FPS FILTER CODEC...`: 28 s that flash and beep each second.
# shellcheck disable=SC2329 # invoked by harness_spawn
clip() {
    local name="$1" size="$2" fps="$3" filter="$4"
    shift 4
    ffmpeg -v error -f lavfi -i "testsrc2=size=$size:rate=$fps" \
        -f lavfi -i "aevalsrc='0.5*sin(2*PI*1000*t)*lt(mod(t,1),0.1)':s=48000:c=mono" -t 28 \
        -vf "drawbox=color=white:t=fill:enable='lt(mod(t,1),0.1)',$filter" "$@" "$HARNESS_RUN/$name"
}

# Play a clip in real time: `play NAME OUTPUT...`.
# shellcheck disable=SC2329 # invoked by harness_spawn
play() {
    ffmpeg -v error -re -i "$HARNESS_RUN/$1" -c copy "${@:2}"
}

# shellcheck disable=SC2329 # invoked by harness_spawn
play_ts() {
    play "$1.ts" -f mpegts - | "$MOQ" --connect "$RELAY" --broadcast "$1.hang" import ts
}

# shellcheck disable=SC2329 # invoked by harness_spawn
capture_ts() {
    play_ts "$1" &
    # Exits 0 about 5 s after the transcode ends: the source's lingering route still covers its path,
    # and the export gives it that long to serve a catalog there.
    timeout --signal INT 40 "$MOQ" --connect "$RELAY" --broadcast "$1.hang/transcode.hang" export ts >"$HARNESS_RUN/$1-capture.ts"
}

# shellcheck disable=SC2329 # invoked by harness_spawn
capture_hls() {
    curl -fsS --retry 15 --retry-all-errors --retry-delay 1 -o /dev/null "$2"
    ffmpeg -v error -i "$2" -map 0 -c copy -t 10 "$HARNESS_RUN/$1-capture.mkv"
}

# shellcheck disable=SC2329 # invoked by harness_spawn
capture_whep() {
    # Answers once the transcoder announces the broadcast the viewer asks for.
    "$MOQ" --connect "$RELAY" --broadcast "$1.hang/transcode.hang" fetch catalog.json >"$HARNESS_RUN/$1-catalog.json"
    bun test/interop/clients/js/whep-sync.ts "$RELAY" "$2" 640x360 30
}

# Fail a row that stalls, rather than wait on it: every clip is over in 28 s.
# shellcheck disable=SC2329 # invoked by harness_spawn
capture() {
    "$@" &
    local worker=$! waited=0
    while kill -0 "$worker" 2>/dev/null; do
        if ((waited++ >= 40)); then
            echo "the capture stalled" >&2
            return 1
        fi
        sleep 1
    done
    wait "$worker"
}

# Run one of a row's gateway or transcoder commands: `serve ROW NAME BROADCAST ARGS...`.
serve() {
    harness_spawn "$1-$2" "$HARNESS_RUN/$1-$2.log" "$MOQ" --connect "$RELAY" --broadcast "$3" "${@:4}"
}

transcode() {
    serve "$1" transcode "$1.hang" transcode --no-thumbnail "${@:2}"
}

# Reserve a loopback port for a listener: `listener LABEL`, into LISTEN.
listener() {
    harness_port "$1"
    LISTEN="127.0.0.1:$HARNESS_PORT"
}

# Wait for a gateway to bind its TCP port.
bound() {
    timeout 10 bash -c "until (: </dev/tcp/${1/://}) 2>/dev/null; do sleep 0.1; done"
}

# Each row's clip encodes beside the others' before any of them plays live.
H264=(-c:v libx264 -preset ultrafast -profile:v baseline -pix_fmt yuv420p -g 30)
makers=()
for row in "${ROWS[@]}"; do
    case "$row" in
        rtmp-whep) harness_spawn clip - clip "$row.flv" 640x360 30 null "${H264[@]}" -c:a aac -ac 2 ;;
        whip-hls) harness_spawn clip - clip "$row.mkv" 640x360 30 null "${H264[@]}" -c:a libopus -ac 2 ;;
        ts-ac3) harness_spawn clip - clip "$row.ts" 640x360 30 null "${H264[@]}" -c:a ac3 -ac 6 ;;
        # HRD declares the frame rate fixed, as broadcast encoders do. Without it no fps
        # rung is offered (https://github.com/moq-dev/moq/issues/13138).
        hevc) harness_spawn clip - clip "$row.ts" 1920x1080 60 null -c:v libx265 -preset ultrafast -pix_fmt yuv420p -c:a aac \
            -x265-params log-level=error:keyint=60:bframes=0:open-gop=0:bitrate=6000:vbv-maxrate=6000:vbv-bufsize=6000:hrd=1 ;;
        # Vertical bars scrolling sideways, two 60 Hz fields a frame: neighbouring rows differ only where
        # the fields weave.
        interlaced) harness_spawn clip - clip "$row.ts" 1920x1080 60 \
            "crop=iw:2:0:540,scale=1920:1080,scroll=h=0.005,interlace=scan=tff:lowpass=off" \
            -c:v libx264 -preset ultrafast -flags +ildct+ilme -x264-params tff=1:keyint=30:bframes=0 -pix_fmt yuv420p -b:v 12M -c:a ac3 ;;
    esac
    makers+=("$HARNESS_PID")
done
for pid in "${makers[@]}"; do harness_wait "$pid"; done

PIDS=()
STATUSES=()
# Wait for every capture started so far, keeping its status to grade.
finish() {
    local i
    for ((i = ${#STATUSES[@]}; i < ${#PIDS[@]}; i++)); do
        STATUSES[i]=0
        harness_wait "${PIDS[$i]}" || STATUSES[i]=$?
    done
}
for row in "${ROWS[@]}"; do
    output="$row.hang/transcode.hang"
    case "$row" in
        rtmp-whep)
            finish
            transcode "$row" --no-video-rungs --audio-rung codec=opus
            listener rtmp
            rtmp="$LISTEN"
            serve "$row" import "$row.hang" import rtmp --listen "$rtmp"
            listener whep
            # Serve the transcode output. Its catalog can still reference the source through the
            # gateway's wider reference origin, while the HTTP endpoint stays exact-path scoped.
            serve "$row" export "$output" export webrtc --listen "$LISTEN" --udp-bind 127.0.0.1:0 --cors-origin "$RELAY"
            bound "$rtmp"
            bound "$LISTEN"
            harness_spawn "$row-play" "$HARNESS_RUN/$row-play.log" play "$row.flv" -f flv "rtmp://$rtmp/live/clip"
            capture=(capture_whep "$row" "http://$LISTEN/$output")
            ;;
        whip-hls)
            transcode "$row" --no-video-rungs --audio-rung codec=aac
            listener whip
            whip="$LISTEN"
            serve "$row" import "$row.hang" import webrtc --listen "$whip" --udp-bind 127.0.0.1:0
            listener hls
            serve "$row" export "$output" export hls --hls-listen "$LISTEN"
            bound "$whip"
            harness_spawn "$row-play" "$HARNESS_RUN/$row-play.log" play "$row.mkv" -f whip "http://$whip/$row.hang"
            capture=(capture_hls "$row" "http://$LISTEN/$output/master.m3u8")
            ;;
        ts-ac3)
            transcode "$row" --no-video-rungs --audio-rung codec=opus --audio-rung codec=aac
            capture=(capture_ts "$row")
            ;;
        hevc)
            transcode "$row" --codec-fallback --rung size=1080,bitrate=8000000,codec=h264 \
                --rung size=720,bitrate=2500000,codec=h264,fps=30
            capture=(capture_ts "$row")
            ;;
        interlaced)
            transcode "$row" --rung 720:2500000 --audio-rung codec=aac
            capture=(capture_ts "$row")
            ;;
    esac
    harness_spawn "$row" "$HARNESS_RUN/$row-capture.log" capture "${capture[@]}"
    PIDS+=("$HARNESS_PID")
done

finish

# What each capture must hold. The source renditions ride along where the gateway takes them.
status=0
for i in "${!ROWS[@]}"; do
    row="${ROWS[$i]}"
    case "$row" in
        # Chromium graded it live, since a recording would re-encode what the gateway sent.
        rtmp-whep) want=() ;;
        whip-hls) want=(mkv --video "codec=h264,size=640x360,fps=30" --audio codec=aac) ;;
        ts-ac3) want=(ts --video "codec=h264,size=640x360,fps=30" --audio codec=ac3 --audio codec=opus --audio codec=aac) ;;
        hevc) want=(ts --video "codec=hevc,size=1920x1080,fps=60" --video "codec=h264,size=1920x1080,fps=60"
            --video "codec=h264,size=1280x720,fps=30" --audio codec=aac) ;;
        interlaced) want=(ts --video "codec=h264,size=1280x720,fps=30,rows=alike" --audio codec=ac3 --audio codec=aac) ;;
    esac
    echo "== $row"
    if ((STATUSES[i] == 0)) && { [[ -z "${want[*]}" ]] ||
        python3 test/transcode/check.py "$HARNESS_RUN/$row-capture.${want[0]}" "${want[@]:1}"; }; then
        [[ -n "${want[*]}" ]] || grep -E "frames in|concealed|against" "$HARNESS_RUN/$row-capture.log"
        echo "PASS $row"
        harness_result pass suite=transcode case="$row"
    else
        tail -n 5 "$HARNESS_RUN/$row"-*.log
        echo "FAIL $row"
        harness_result fail suite=transcode case="$row" log="$HARNESS_RUN/$row-capture.log"
        status=1
    fi
done
exit "$status"
