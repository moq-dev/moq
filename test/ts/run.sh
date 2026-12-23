#!/usr/bin/env bash
# MPEG-TS / IRD compliance harness for the moq subscriber's `export ts` output.
#
# It stands up a moq-relay built from this checkout, publishes a PCR-paced
# transport stream (`tsp -P regulate | moq ... import ts`), captures the
# round-tripped stream from a second client (`moq ... export ts`), and runs the
# TSDuck + custom analyzer in compliance.py against the capture. The point is to
# tell whether what the subscriber emits is something an Integrated
# Receiver/Decoder would accept, and to quantify where it diverges (the exporter
# pads to the recorded multiplex rate but never delays media to fit it, and puts a
# PCR every 25 ms of media time).
#
# Modes:
#   ./run.sh                       # generate a clip, round-trip it, analyze
#   ./run.sh --source cap.ts       # round-trip a real capture instead
#   ./run.sh --analyze-only cap.ts # skip the round-trip, just analyze a file
#   ./run.sh --strict              # fail on broadcast-shape warnings too
#   ./run.sh --with-eit            # add a synthetic EPG first, report which SI survived
#   ./run.sh --live                # grade PCR release timing off the live pipe
#   ./run.sh --pair                # two exporters of one broadcast, grade table anchoring
#   ./run.sh --open-gop            # open-GOP clip; orphan leading pictures are trimmed
#   ./run.sh --hrd                 # 1080p video filling a broadcast-sized 9 Mbit CPB
#   ./run.sh --headroom            # the same with four audio PIDs, muxed above the video's Rx
#   ./run.sh --leak                # 1080p video with no HRD, filling its level's 24 Mb/s leak
#   ./run.sh --full                # the same with two audio PIDs, filling its multiplex with no nulls
#   ./run.sh --fragment-pes        # split generated clear PES headers across packets
#   ./run.sh --clockless sections # sections, pes, or audio-scte35 without video
#   ./run.sh --klv                 # add KLV, carried as whole PES, beside DVB AC-3, and grade them
#   ./run.sh --mpeg2               # MPEG-2 video, carried as whole PES, graded by decoding it
#   ./run.sh --revision            # revise the PMT mid-stream, adding then dropping a KLV stream
#   ./run.sh --video hevc          # H.265 video in place of H.264
#   ./run.sh --audio opus          # Opus (or eac3: E-AC-3) audio in place of AAC
#   ./run.sh --wrap                # the 33-bit PCR, PTS and DTS wrap halfway through the clip
#   ./run.sh --srt                 # in and out over real libsrt (FFmpeg), the ingest through moq-shaper
#   ./run.sh --srt --squeeze       # the same, the ingest narrowed until SRT loses media, then restored
#   ./run.sh --delay 2s            # pass the exporter's --delay
#   ./run.sh --rate 7000000        # bufferbloat: 7 Mb/s to the subscriber behind a deep queue (moq-shaper)
#   ./run.sh --passthrough         # carry the multiplex whole (`import/export ts --passthrough`)
#   ./run.sh --rtt 100ms           # total userspace shaper RTT (default 50ms)
#   ./run.sh --outage 9s           # cut the shaped path for 9s at the run midpoint
#   ./run.sh --passthrough --mpts  # the same with two programs whose recovery points rarely line up
#   ./run.sh --mpts --program 2 --join 5 # import each program as its own broadcast, export one 5 s in
#   ./run.sh --passthrough --splice [forward] # an unflagged encoder switch, its clock 16,844.5 s back (or on)
#   ./run.sh --passthrough --restart 10 # SIGKILL the import 10 s in, restart it 0.5 s later

# `--live` swaps the analyzer, not the rig. compliance.py grades a captured file
# on the stream's own PCR clock, which is the right basis for the IRD model it
# builds and is why it needs no wall-clock capture -- and also why nothing it
# checks can see *when* the exporter handed the bytes over. pcr-timing.py reads
# the subscriber's stdout a packet at a time and stamps each read, so it grades
# release timing and byte position alongside the values. Nightly runs this arm
# (.github/workflows/ts.yml); it is not a per-PR gate, because it needs a
# real-time window to measure at all.
#
# `--pair` changes the rig rather than the analyzer: it subscribes twice to one
# broadcast, the second joining late, and grades the two captures against each
# other with table-anchor.py. One exporter cannot show whether a table's emission
# points belong to the broadcast or to the process that happened to be running,
# because there is nothing to disagree with -- so this is the only arm that can
# see a cadence regression at all.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi

DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../.." && pwd)

# Run directory, reserved ports, and process-group ownership. See test/README.md.
# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$DIR/../lib/harness.sh"
# shellcheck source-path=SCRIPTDIR source=process.sh
source "$DIR/process.sh"

# Captured before the parse below consumes it, so the rerun command carries the
# source capture, mux rate, EIT fixture, and analyzer thresholds this run used,
# whether they arrived as flags or as environment overrides.
RERUN="$(harness_env TSC_DURATION TSC_BITRATE TSC_PORT TSC_PROFILE TSC_SEED TSC_RTT TSC_OUTAGE MOQ_QUIC_CONGESTION_CONTROL)just test ts$(harness_argv "$@")"

# Seamless session replacement needs the publisher's identity on the wire. Keep this
# opt-in local to the validation rig; replacement without one is tested as refusal.
VERSION=moq-lite-07

SOURCE=""       # real capture to publish instead of a generated clip
ANALYZE_ONLY="" # existing TS to analyze without a round-trip
CAPTURE_OUT=""  # keep the subscriber capture here (for callers asserting on it)
DURATION="${TSC_DURATION:-20}"
BITRATE="${TSC_BITRATE:-10000000}"
# Empty means "any reserved port"; TSC_PORT or --port pins one instead.
PORT="${TSC_PORT:-}"
PROFILE="${TSC_PROFILE:-debug}"
STRICT=""
WITH_EIT=""              # add a synthetic EPG to the source and report which SI survived
LIVE=""                  # grade the exporter's stdout as it arrives, rather than a capture
PAIR=""                  # subscribe twice and grade the two captures against each other
OPEN_GOP=""              # publish open GOP with leading pictures, and grade them through the round-trip
HRD=""                   # publish video that fills a broadcast-sized CPB, as a contribution encoder does
HEADROOM=""              # the same plus four audio PIDs, in a multiplex faster than the video's Rx
LEAK=""                  # publish video with no HRD at its level's leak, as a full-rate feed does
FULL=""                  # the same with audio, in a multiplex the source fills with no nulls
FRAGMENT_PES=""          # use following null slots for fragmented PES headers
CLOCKLESS=""             # generated programs clocked by audio or a dedicated PCR-only PID
KLV=""                   # inject asynchronous and synchronous KLV beside DVB AC-3, and grade every KLV PES
MPEG2=""                 # publish MPEG-2 video, which the importer carries whole, and decode the capture
REVISION=""              # revise the PMT twice mid-stream, and grade the export's revisions
VIDEO_CODEC=h264         # the generated clip's video: h264 or hevc
AUDIO_CODEC=aac          # the generated clip's audio: aac, opus, or eac3
WRAP=""                  # move the clip's clock so it wraps halfway through
SRT=""                   # publish and capture over libsrt (FFmpeg's srt://) through moq-cli's SRT listeners
SQUEEZE=""               # with --srt: narrow the ingest until SRT gives up on media, then grade the recovery
RATE=""                  # bits/s moq-shaper carries from the relay to the subscriber, behind QUEUE
QUEUE=""                 # how long a datagram may wait for RATE before the path tail-drops it
RTT="${TSC_RTT:-50ms}"   # total userspace shaper RTT
OUTAGE="${TSC_OUTAGE:-}" # shaped-path outage duration, starting at the run midpoint
PASSTHROUGH=""           # carry the multiplex whole and grade the capture packet by packet against the source
MPTS=""                  # publish two programs, which only --passthrough carries whole
PROGRAM=""               # with --mpts: import each program as its own broadcast, and export this one late
SPLICE=""                # back or forward: splice two encodes on unrelated clocks, as an encoder switch does
RESTART=""               # seconds into the source to SIGKILL the import, restarted 0.5 s after it exits
EXPORT=()                # extra `export ts` flags (--delay)
EXPORT_RATE_FLAG=""      # pad a --source's export to this rate from its first byte, not once the import measures one
# How far into the run that export starts (5 s under --program): it joins mid-broadcast, on its
# program's own groups.
PROGRAM_JOIN=""
# How soon the late export must write its first byte, in seconds: connecting, its catalog, and
# the group it joins on.
FIRST_BYTE_MAX=3
# How far into the run the second subscriber joins. A late join is the point: two
# exporters started together can share a cadence by starting together, which is
# exactly the thing under test.
PAIR_JOIN="${TSC_PAIR_JOIN:-5}"
# Shortest overlap worth a verdict, in seconds. Below this the slower tables fall under
# the analyzer's emission floor and go report-only, which reads as a pass.
PAIR_MIN_OVERLAP="${TSC_PAIR_MIN_OVERLAP:-25}"
DURATION_SET="" # so pair and leak modes can raise the default without overriding an explicit --duration
BITRATE_SET=""  # so headroom and leak modes can raise the default without overriding an explicit --bitrate
PASSTHRU=()     # forwarded to compliance.py (thresholds, --report-json, ...)

while [[ $# -gt 0 ]]; do
    case "$1" in
        --source)
            SOURCE="$2"
            shift 2
            ;;
        --analyze-only)
            ANALYZE_ONLY="$2"
            shift 2
            ;;
        --duration)
            DURATION="$2"
            DURATION_SET=1
            shift 2
            ;;
        --bitrate)
            BITRATE="$2"
            BITRATE_SET=1
            shift 2
            ;;
        --port)
            PORT="$2"
            shift 2
            ;;
        --strict)
            STRICT="--strict"
            shift
            ;;
        --capture-out)
            CAPTURE_OUT="$2"
            shift 2
            ;;
        --with-eit)
            WITH_EIT=1
            shift
            ;;
        --live)
            LIVE=1
            shift
            ;;
        --pair)
            PAIR=1
            shift
            ;;
        --pair-join)
            PAIR_JOIN="$2"
            shift 2
            ;;
        --open-gop)
            OPEN_GOP=1
            shift
            ;;
        --hrd)
            HRD=1
            shift
            ;;
        --headroom)
            HEADROOM=1
            shift
            ;;
        --leak)
            LEAK=1
            shift
            ;;
        --full)
            FULL=1
            shift
            ;;
        --fragment-pes)
            FRAGMENT_PES=1
            shift
            ;;
        --clockless)
            CLOCKLESS="${2:?--clockless needs audio-scte35, sections, or pes}"
            shift 2
            ;;
        --klv)
            KLV=1
            shift
            ;;
        --mpeg2)
            MPEG2=1
            shift
            ;;
        --revision)
            REVISION=1
            shift
            ;;
        --video)
            VIDEO_CODEC="${2:?--video needs h264 or hevc}"
            shift 2
            ;;
        --audio)
            AUDIO_CODEC="${2:?--audio needs aac, opus, or eac3}"
            shift 2
            ;;
        --wrap)
            WRAP=1
            shift
            ;;
        --srt)
            SRT=1
            shift
            ;;
        --squeeze)
            SQUEEZE=1
            shift
            ;;
        --delay)
            EXPORT=(--delay "$2")
            shift 2
            ;;
        --rate)
            RATE="$2"
            shift 2
            ;;
        --queue)
            QUEUE="$2"
            shift 2
            ;;
        --export-rate)
            EXPORT_RATE_FLAG="$2"
            shift 2
            ;;
        --rtt)
            RTT="$2"
            shift 2
            ;;
        --outage)
            OUTAGE="$2"
            shift 2
            ;;
        --passthrough)
            PASSTHROUGH=1
            shift
            ;;
        --mpts)
            MPTS=1
            shift
            ;;
        --program)
            PROGRAM="$2"
            shift 2
            ;;
        --join)
            PROGRAM_JOIN="$2"
            shift 2
            ;;
        --splice)
            SPLICE=back
            if [[ "${2:-}" == back || "${2:-}" == forward ]]; then
                SPLICE="$2"
                shift
            fi
            shift
            ;;
        --restart)
            RESTART="$2"
            shift 2
            ;;
        *)
            PASSTHRU+=("$1")
            shift
            ;;
    esac
done

if [[ -n "$OUTAGE" ]] && ! [[ "$OUTAGE" =~ ^[0-9]+(\.[0-9]+)?s$ ]]; then
    echo "error: --outage takes seconds (got '$OUTAGE')" >&2
    exit 1
fi
if ! [[ "$RTT" =~ ^[1-9][0-9]*ms$ ]]; then
    echo "error: --rtt takes whole milliseconds (got '$RTT')" >&2
    exit 1
fi
RTT_MS=${RTT%ms}
((RTT_MS >= 2)) || {
    echo "error: --rtt must be at least 2ms" >&2
    exit 1
}
IMPAIRED="$RATE$OUTAGE"
UP_DELAY=$((RTT_MS / 2))ms
DOWN_DELAY=$(((RTT_MS + 1) / 2))ms

if [[ -n "$PAIR" ]]; then
    if [[ -n "$LIVE" ]]; then
        echo "error: --live and --pair grade different things and cannot be combined" >&2
        echo "  --live grades one exporter's release timing; --pair grades two exporters against each other" >&2
        exit 1
    fi
    # The overlap, not the run, is what gets graded, and the default run is too short to
    # produce one worth grading: at 20s with a 5s join the legs share 15s, which is about
    # seven SDT emissions against a floor of eight, so the table this mode exists to check
    # would quietly drop to report-only. Give pair mode its own default and check the
    # arithmetic rather than letting a short window pass as a clean one.
    [[ -n "$DURATION_SET" ]] || DURATION=45
    if ((DURATION - PAIR_JOIN < PAIR_MIN_OVERLAP)); then
        echo "error: --pair needs at least ${PAIR_MIN_OVERLAP}s of overlap; this run has $((DURATION - PAIR_JOIN))s" >&2
        echo "  raise --duration above $((PAIR_JOIN + PAIR_MIN_OVERLAP)), or lower --pair-join" >&2
        exit 1
    fi
fi

# open-gop.py grades a capture against its source, which only the plain round-trip keeps.
if [[ -n "$EXPORT_RATE_FLAG" && (-z "$SOURCE" || -n "$SRT$PASSTHROUGH") ]]; then
    echo "error: --export-rate pads the demultiplexed export of a --source" >&2
    exit 1
fi

if [[ -n "$HRD" && -n "$OPEN_GOP$SOURCE$ANALYZE_ONLY" ]]; then
    echo "error: --hrd generates its own clip and cannot be combined with --open-gop, --source, or --analyze-only" >&2
    exit 1
fi
if [[ -n "$HEADROOM" && -n "$HRD$OPEN_GOP$SOURCE$ANALYZE_ONLY" ]]; then
    echo "error: --headroom generates its own clip and cannot be combined with --hrd, --open-gop, --source, or --analyze-only" >&2
    exit 1
fi
# Room for the audio, with the video still taking up to 86 % of the multiplex.
[[ -n "$HEADROOM" && -z "$BITRATE_SET" && -z "${TSC_BITRATE:-}" ]] && BITRATE=12500000
if [[ -n "$LEAK" && -n "$HRD$HEADROOM$OPEN_GOP$SOURCE$ANALYZE_ONLY" ]]; then
    echo "error: --leak generates its own clip and cannot be combined with --hrd, --headroom, --open-gop, --source, or --analyze-only" >&2
    exit 1
fi
# Room for the video's packet headers, and long enough that an export admitting video a
# few percent below the leak exhausts the delay's lead and misses a deadline.
[[ -n "$LEAK" && -z "$BITRATE_SET" && -z "${TSC_BITRATE:-}" ]] && BITRATE=26000000
[[ -n "$LEAK" && -z "$DURATION_SET" && -z "${TSC_DURATION:-}" ]] && DURATION=30
if [[ -n "$FULL" && -n "$LEAK$HRD$HEADROOM$OPEN_GOP$SOURCE$ANALYZE_ONLY" ]]; then
    echo "error: --full generates its own clip and cannot be combined with --leak, --hrd, --headroom, --open-gop, --source, or --analyze-only" >&2
    exit 1
fi
# The clip's rate is whatever its packets fill, measured once it is generated.
if [[ -n "$FULL" && -n "$BITRATE_SET${TSC_BITRATE:-}" ]]; then
    echo "error: --full runs at the rate its clip fills and takes no --bitrate" >&2
    exit 1
fi
[[ -n "$FULL" && -z "$DURATION_SET" && -z "${TSC_DURATION:-}" ]] && DURATION=30
if [[ -n "$OPEN_GOP" && -n "$ANALYZE_ONLY$LIVE$PAIR" ]]; then
    echo "error: --open-gop cannot be combined with --analyze-only, --live, or --pair" >&2
    exit 1
fi
# open-gop.py owes every leading picture, which a path that sheds groups cannot deliver.
if [[ -n "$OPEN_GOP" && -n "$IMPAIRED" ]]; then
    echo "error: --open-gop grades every leading picture and cannot be combined with --rate or --outage, which sheds groups" >&2
    exit 1
fi

if [[ -n "$FRAGMENT_PES" && -n "$SOURCE$ANALYZE_ONLY$HRD$HEADROOM$LEAK$FULL$OPEN_GOP$PAIR$LIVE" ]]; then
    echo "error: --fragment-pes requires the generated closed-GOP H.264/AAC profile" >&2
    exit 1
fi

if [[ -n "$KLV" && -n "$SOURCE$ANALYZE_ONLY$HRD$HEADROOM$LEAK$FULL$OPEN_GOP$FRAGMENT_PES$PAIR$LIVE$PASSTHROUGH$MPTS" ]]; then
    echo "error: --klv generates its own clip and grades the demultiplexed export's PES" >&2
    exit 1
fi
if [[ -n "$REVISION" && -n "$PORT" && -z "$IMPAIRED" ]]; then
    echo "error: --revision uses a paused clock without a relay; --port and TSC_PORT require a live path" >&2
    exit 1
fi
if [[ -n "$REVISION" && -n "$SOURCE$ANALYZE_ONLY$HRD$HEADROOM$LEAK$FULL$OPEN_GOP$FRAGMENT_PES$PAIR$LIVE$PASSTHROUGH$MPTS$KLV$CLOCKLESS$MPEG2" ]]; then
    echo "error: --revision revises the generated closed-GOP clip and grades the demultiplexed export's PMT" >&2
    exit 1
fi

if [[ -n "$MPEG2" && -n "$SOURCE$ANALYZE_ONLY$HRD$HEADROOM$LEAK$FULL$OPEN_GOP$FRAGMENT_PES$PAIR$LIVE$PASSTHROUGH$MPTS$KLV" ]]; then
    echo "error: --mpeg2 generates its own clip and decodes the demultiplexed export" >&2
    exit 1
fi

case "$VIDEO_CODEC:$AUDIO_CODEC" in h264:aac | hevc:aac | h264:opus | h264:eac3) ;; *)
    echo "error: --video takes h264 or hevc and --audio aac, opus, or eac3, one of them changed at a time" >&2
    exit 1
    ;;
esac
# Each changes only the default generated clip, which the plain round-trip grades whole.
if [[ "$VIDEO_CODEC:$AUDIO_CODEC" != h264:aac || -n "$WRAP" ]] &&
    [[ -n "$SOURCE$ANALYZE_ONLY$HRD$HEADROOM$LEAK$FULL$OPEN_GOP$FRAGMENT_PES$PAIR$LIVE$MPTS$KLV$MPEG2$CLOCKLESS$REVISION$SPLICE$RESTART" ]]; then
    echo "error: --video, --audio and --wrap change the default generated clip and grade its round-trip" >&2
    exit 1
fi

# The SRT legs replace the import's stdin and the export's stdout. Rate/outage
# measurements use the QUIC subscriber shaper below, while SRT keeps its separate
# ingress shaper so its latency and recovery remain independently measurable.
if [[ -n "$SQUEEZE" && -z "$SRT" ]]; then
    echo "error: --squeeze narrows the SRT ingest and needs --srt" >&2
    exit 1
fi
# --squeeze halves the ingest for 1.5 s from the midpoint, and the capture must carry the source
# intact from this many seconds of its clock on. Restored, the path has only 10 % headroom over the
# media, so the sender drains its backlog for seconds, dropping what is already too late: losses ran
# to 2.5 s past the restore locally, so the margin is 4.5 s. A generated clip keys every second
# through DURATION - 1, so it must run past the cut.
SQUEEZE_INTACT=$((DURATION / 2 + 6))
if [[ -n "$SQUEEZE" && -z "$SOURCE" ]] && ((SQUEEZE_INTACT >= DURATION)); then
    echo "error: --squeeze grades the capture from ${SQUEEZE_INTACT} s on, past a ${DURATION} s clip's last keyframe; use --duration 13 or more" >&2
    exit 1
fi
if [[ -n "$SQUEEZE" && -n "$IMPAIRED" ]]; then
    echo "error: --squeeze grades ingest recovery and needs an unimpaired subscriber" >&2
    exit 1
fi
if [[ -n "$SRT" && ${#EXPORT[@]} -gt 0 ]]; then
    echo "error: --srt uses its negotiated latency and cannot take --delay" >&2
    exit 1
fi
if [[ -n "$SRT" && -n "$ANALYZE_ONLY$PAIR$LIVE$PROGRAM$RESTART$REVISION$SPLICE" ]]; then
    echo "error: --srt carries the plain or passthrough round-trip over SRT, without --analyze-only, --pair, --live, --program, --restart, --revision or --splice" >&2
    # The clean SRT capture's arrival timing holds the stream to one clock and unbroken continuity,
    # which an encoder switch breaks by design.
    exit 1
fi

if [[ -n "$CLOCKLESS" ]]; then
    case "$CLOCKLESS" in audio-scte35 | sections | pes) ;; *)
        echo "error: unsupported --clockless profile: $CLOCKLESS" >&2
        exit 1
        ;;
    esac
    if [[ -n "$SOURCE$ANALYZE_ONLY$HRD$HEADROOM$LEAK$FULL$OPEN_GOP$FRAGMENT_PES$PAIR$LIVE$PASSTHROUGH$MPTS$KLV$MPEG2$IMPAIRED" ]]; then
        echo "error: --clockless generates and grades an unimpaired program without video" >&2
        exit 1
    fi
fi

# `--rate` or `--outage` shapes the subscriber's path through moq-shaper, so it needs no
# privileges and leaves the host's network alone.
if [[ -n "$IMPAIRED" && -n "$ANALYZE_ONLY$PAIR" ]]; then
    echo "error: --rate or --outage impairs the round-trip's one subscriber and cannot be combined with --analyze-only or --pair" >&2
    exit 1
fi
if [[ -n "$RATE" ]] && ! [[ "$RATE" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: --rate takes bits per second (got '$RATE')" >&2
    exit 1
fi
if [[ -n "$QUEUE" && -z "$RATE" ]]; then
    echo "error: --queue is the depth behind --rate and needs it" >&2
    exit 1
fi
# A bloated buffer, not the shaper's 100 ms default: twice the export's 1 s delay, so a
# sender that kept it full would make every unit late and lose the tail holes.py requires,
# while it still tail-drops what overflows it. Measured on --hrd at 7 Mb/s, BBRv3 never
# filled one deeper than about a round trip: 50 ms overflowed hundreds of datagrams, 100 ms
# a few or none, 150 ms and deeper none.
[[ -n "$RATE" && -z "$QUEUE" ]] && QUEUE=2s

# The capture is the source's own packets, graded against it by passthrough.py; the arms that
# grade a second capture or the live pipe grade the demultiplexed export's choices.
if [[ -n "$PASSTHROUGH" && -n "$ANALYZE_ONLY$PAIR$LIVE" ]]; then
    echo "error: --passthrough cannot be combined with --analyze-only, --pair, or --live" >&2
    exit 1
fi
# Unrecognized flags go to compliance.py, which a passthrough run never calls.
if [[ -n "$PASSTHROUGH" && ${#PASSTHRU[@]} -gt 0 ]]; then
    echo "error: --passthrough does not take: ${PASSTHRU[*]}" >&2
    exit 1
fi
if [[ -n "$MPTS" && (-z "$PASSTHROUGH$PROGRAM" || -n "$SOURCE$HRD$HEADROOM$LEAK$FULL$OPEN_GOP$FRAGMENT_PES") ]]; then
    echo "error: --mpts generates its own clip and needs --passthrough, which carries the multiplex whole, or --program" >&2
    exit 1
fi
# Its grader allows no loss from the join on, so nothing may shed: an unimpaired path only.
if [[ -n "$PROGRAM" && (-z "$MPTS" || -n "$PASSTHROUGH$ANALYZE_ONLY$PAIR$LIVE$IMPAIRED") ]]; then
    echo "error: --program exports one program of --mpts, and cannot be combined with --passthrough, --analyze-only, --pair, --live, --outage, or --rate" >&2
    exit 1
fi
if [[ -n "$PROGRAM_JOIN" && -z "$PROGRAM" ]]; then
    echo "error: --join sets when the --program export starts, and needs --program" >&2
    exit 1
fi
[[ -n "$PROGRAM" ]] && PROGRAM_JOIN="${PROGRAM_JOIN:-5}"
if [[ -n "$PROGRAM" && ! ("$PROGRAM" =~ ^[12]$ && "$PROGRAM_JOIN" =~ ^[0-9]+$ && PROGRAM_JOIN -lt DURATION) ]]; then
    echo "error: --program is 1 or 2, and --join whole seconds within the ${DURATION}s run" >&2
    exit 1
fi
if [[ -n "$SPLICE" && (-z "$PASSTHROUGH" || -n "$SOURCE$HRD$HEADROOM$LEAK$FULL$OPEN_GOP$FRAGMENT_PES$MPTS$WITH_EIT$RESTART") ]]; then
    echo "error: --splice generates its own clip and needs --passthrough, the mode that carries a clock step" >&2
    exit 1
fi
# The killed import's gap is the measurement, so nothing else may cost packets: one program,
# whose groups passthrough.py can place, on an unimpaired path.
if [[ -n "$RESTART" ]]; then
    if [[ -z "$PASSTHROUGH" || -n "$MPTS$IMPAIRED" ]]; then
        echo "error: --restart grades one program's passthrough gap and needs --passthrough, without --mpts, --outage or --rate" >&2
        exit 1
    fi
    # The restarted import needs two groups of the source left to set its bound.
    if ! [[ "$RESTART" =~ ^[0-9]+(\.[0-9]+)?$ ]] || ! awk -v r="$RESTART" -v d="$DURATION" 'BEGIN { exit !(r > 0 && r + 5 <= d) }'; then
        echo "error: --restart takes seconds above 0 and at least 5 s before the end of the ${DURATION}s clip (got '$RESTART')" >&2
        exit 1
    fi
fi
# Default-delay congestion tests require shedding. A delay sweep can buffer
# the whole deficit, and an outage can recover before the playback deadline.
EXPECT_SHED=""
if [[ -n "$RATE" && -z "$OUTAGE$SRT" && ${#EXPORT[@]} -eq 0 ]]; then
    EXPECT_SHED=1
fi
# Its video arrives up to about 0.65 s ahead of decoding with no room to catch up, so the
# export needs a longer lead than the default delay gives, yet one a unit's window and
# slot keep under the T-STD's 1 s.
[[ -n "$FULL" && -z "$SRT" && ${#EXPORT[@]} -eq 0 ]] && EXPORT=(--delay 900ms)
if [[ -n "$OUTAGE" ]]; then
    OUTAGE_AT=$((DURATION * 1000 / 2))
    OUTAGE_MS=$(awk -v value="${OUTAGE%s}" 'BEGIN { printf "%.0f", value * 1000 }')
    RESTORE_AT=$((OUTAGE_AT + OUTAGE_MS))
    if ((OUTAGE_MS <= 0 || RESTORE_AT >= DURATION * 1000)); then
        echo "error: --outage must last at least 1 ms and restore before the end of the clip" >&2
        exit 1
    fi
fi
IMPORT=(import ts)
[[ -n "$PROGRAM" ]] && IMPORT+=(--program all)
if [[ -n "$PASSTHROUGH" ]]; then
    IMPORT+=(--passthrough)
    EXPORT+=(--passthrough)
fi
# Each run of `moq import` is a new publisher identity, so the export follows the restart as
# a replacement. A UDP input ends only on a receive timeout, which TSDuck counts in whole
# seconds, and the importer holds its last object until its input ends: a 2 s delay keeps
# that object on time. The delay is buffer, not loss, so the bound does not move with it.
# Should the old route go before the replacement is announced, the follow window, not the
# delay's buffer, keeps the export waiting for it.
if [[ -n "$RESTART" ]]; then
    [[ " ${EXPORT[*]} " == *" --delay "* ]] || EXPORT+=(--delay 2s)
    [[ " ${EXPORT[*]} " == *" --follow "* ]] || EXPORT+=(--follow 10s)
    EXPORT+=(--stitch)
fi

URL="" # set once a port is reserved, below

have() { command -v "$1" >/dev/null 2>&1; }

require_tools() {
    local missing=() t
    for t in tsp tsanalyze tstables python3; do
        have "$t" || missing+=("$t")
    done
    # ffmpeg, cargo and GStreamer (gst.py) are only needed for the round-trip, not for --analyze-only.
    if [[ -z "$ANALYZE_ONLY" ]]; then
        for t in cargo ffmpeg ffprobe curl timeout gst-launch-1.0; do have "$t" || missing+=("$t"); done
    fi
    # The EIT fixture reads the service triplet out of the stream and may need to pad a
    # stuffing-free clip to make room for the table.
    if [[ -n "$WITH_EIT" ]]; then
        for t in tstables tsstuff; do have "$t" || missing+=("$t"); done
    fi
    if [[ ${#missing[@]} -gt 0 ]]; then
        echo "error: missing required tools: ${missing[*]}" >&2
        echo "  TSDuck (tsp, tsanalyze, tstables) is required; install from https://tsduck.io" >&2
        exit 1
    fi
}

analyze() {
    # Single source of truth for the verdict: compliance.py runs the TSDuck
    # tools itself and prints the PASS/WARN/FAIL summary. A second argument is
    # the source TS, which enables the duration-fidelity check (round-trip only). A --source
    # capture may be seconds long, so that check owes only what followed the export's join,
    # where its video measures one.
    local ref=() report=()
    [[ -n "${HARNESS_RUN:-}" ]] && report=(--report-json "$HARNESS_RUN/compliance.json")
    [[ -n "${2:-}" ]] && ref=(--reference "$2" ${SOURCE:+--joined-late})
    python3 "$DIR/compliance.py" --ts "$1" ${ref[@]+"${ref[@]}"} ${report[@]+"${report[@]}"} $STRICT ${PASSTHRU[@]+"${PASSTHRU[@]}"}
}

dump_logs() {
    if [[ -f "$HARNESS_RUN/process-status.log" ]]; then
        cat "$HARNESS_RUN/process-status.log" >&2
    fi
    local role
    for role in pub sub; do
        if [[ -f "$HARNESS_RUN/$role.log" ]]; then
            sed "s/^/  $role: /" "$HARNESS_RUN/$role.log" >&2
        fi
    done
}

grade_decode() {
    if ! python3 "$DIR/decode.py" "$SRC_TS" "$SUB_TS" --output "$HARNESS_RUN/decode"; then
        # The exporter counts what it dropped (late), trimmed (before its output began),
        # and lost upstream (gaps), and logs each loss, so the failure says which it was.
        echo >&2
        echo "error: the decoded capture differs from the source; the exporter reported:" >&2
        grep -E 'TS export release clock|media skipped upstream|missed its deadline|group evicted' \
            "$HARNESS_RUN/sub.log" | sed 's/^/  sub: /' >&2 || true
        exit 1
    fi
}

# GStreamer's demuxer reads both files on its own: the capture must hold every unit of each stream
# from its first, in sync, as FFmpeg's decode above found its pictures and samples.
grade_gst() {
    echo
    # gst-launch links tsdemux's pads once, when the first program's are out, so a stream a PMT
    # revision adds later has nowhere to go; revision.py grades that stream instead.
    if [[ -n "$REVISION" ]]; then
        echo "independent demux (GStreamer): not covered across a PMT revision"
        return
    fi
    if ! python3 "$DIR/gst.py" "$SRC_TS" "$SUB_TS" --report-json "$HARNESS_RUN/gst.json"; then
        echo >&2
        echo "error: GStreamer's demuxer disagrees with the source (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi
}

grade_revision() {
    echo
    if ! python3 "$DIR/revision.py" grade "$SRC_TS" "$SUB_TS" --report-json "$HARNESS_RUN/revision.json"; then
        echo >&2
        echo "error: PMT revision analysis failed (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi
}

report_si() {
    # Which SI survived the round-trip. Informational: the exporter rebuilds SI from the
    # catalog, so a PID the import path does not route simply is not there, and that is a
    # statement about SI_PIDS rather than a malformed stream. compliance.py grades the stream
    # an IRD receives; this says what it was carrying on the way in.
    if [[ -n "$WITH_EIT" ]]; then
        echo
        echo "### SI round-trip (source -> capture)"
        count_pid() {
            tsp -I file "$1" -P count --pid "$2" --total -O drop 2>&1 |
                sed -n 's/.*counted \([0-9,]*\) packets.*/\1/p' | head -1
        }
        printf '  %-10s %-8s %12s %12s\n' TABLE PID SOURCE CAPTURE
        for spec in "NIT:0x0010" "SDT:0x0011" "EIT:0x0012" "TDT/TOT:0x0014"; do
            printf '  %-10s %-8s %12s %12s\n' "${spec%%:*}" "${spec##*:}" \
                "$(count_pid "$SRC_TS" "${spec##*:}")" "$(count_pid "$SUB_TS" "${spec##*:}")"
        done
    fi
}

grade_compliance() {
    echo
    # Pass the source so duration-fidelity can pin the exported stream's rate. A tiny
    # capture still parses, so the round-trip can fail here with a non-empty file;
    # dump the logs and publisher status so the failure is diagnosable, not a mystery.
    if ! analyze "$SUB_TS" "$SRC_TS"; then
        echo >&2
        echo "error: compliance analysis failed (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi
    grade_timing pcr-timing
}

# grade_timing <report>: SUB_TS's PCR timing, written to $HARNESS_RUN/<report>.json.
grade_timing() {
    # compliance.py grades rate in aggregate and over fixed windows, neither of which says
    # whether the bytes between consecutive PCRs are the ones the mux rate implies, so the
    # capture goes through pcr-timing.py as well. Its hard checks gate here as they do under
    # --live, and so does pcr-schedule when the rate is known (SCHEDULE).
    echo
    if ! python3 "$DIR/pcr-timing.py" "$SUB_TS" --report-json "$HARNESS_RUN/$1.json" ${SCHEDULE[@]+"${SCHEDULE[@]}"} $STRICT; then
        echo >&2
        echo "error: PCR timing analysis failed (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi

    # pcr-schedule allows each PCR a packet of slack, but an IRD or a TR 101 290 probe holds
    # every PCR to within 500 ns of its byte position at the mux rate (PCR_accuracy_error).
    # TSDuck's pcrverify measures exactly that, including the first PCR interval.
    if [[ ${#SCHEDULE[@]} -gt 0 ]]; then
        echo
        echo "### PCR accuracy (tsp -P pcrverify, +/-500 ns at ${EXPORT_RATE} b/s)"
        # An export of a fresh import is unpadded until the import has measured the rate.
        local skip=0
        [[ " ${SCHEDULE[*]} " == *" --unpadded-s "* ]] && skip=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["first_null"] or 0)' "$HARNESS_RUN/$1.json")
        if ! python3 "$DIR/accuracy.py" "$SUB_TS" --bitrate "$EXPORT_RATE" --skip "$skip" --log "$HARNESS_RUN/$1-pcrverify.log"; then
            echo >&2
            echo "error: PCRs stray from their byte position (see $HARNESS_RUN/$1-pcrverify.log)" >&2
            dump_logs
            exit 1
        fi
    fi
}

require_tools

# ── analyze-only: no relay, no build ────────────────────────────────────────
if [[ -n "$ANALYZE_ONLY" ]]; then
    [[ -f "$ANALYZE_ONLY" ]] || {
        echo "error: no such file: $ANALYZE_ONLY" >&2
        exit 1
    }
    analyze "$ANALYZE_ONLY"
    exit $?
fi

# ── round-trip capture ──────────────────────────────────────────────────────
# Only the round-trip stands anything up, so `--analyze-only` above needs no run
# directory, no reserved port, and nothing to reap.
harness_begin ts "$RERUN"
ffmpeg -version >"$HARNESS_RUN/ffmpeg-version.txt"
ffprobe -version >"$HARNESS_RUN/ffprobe-version.txt"
tsp --version >"$HARNESS_RUN/tsduck-version.txt" 2>&1

flag=()
[[ "$PROFILE" == "release" ]] && flag=(--release)

BROADCAST="tscompliance-$$-${RANDOM}.hang"
SRC_TS="$HARNESS_RUN/source.ts"
SUB_TS="$HARNESS_RUN/sub.ts"
SUB_B_TS="$HARNESS_RUN/sub-b.ts"

# Source TS: a real capture (preserves all PIDs/PSI) or a generated broadcast-like
# clip (H.264 + AAC, one-second GOP, per-frame PES so audio interleaves evenly).
if [[ -n "$SOURCE" ]]; then
    [[ -f "$SOURCE" ]] || {
        echo "error: no such source: $SOURCE" >&2
        exit 1
    }
    echo "### cutting ~${DURATION}s from $SOURCE with TSDuck (all PIDs preserved)"
    PKTS=$((DURATION * BITRATE / 8 / 188))
    tsp -I file "$SOURCE" -P until --packets "$PKTS" -O file "$SRC_TS" 2>"$HARNESS_RUN/tsp-cut.log" || {
        sed 's/^/  tsp: /' "$HARNESS_RUN/tsp-cut.log" >&2 || true
        exit 1
    }
elif [[ -n "$HRD$HEADROOM" ]]; then
    echo "### generating ~${DURATION}s 1080p clip filling a 9 Mbit CPB${HEADROOM:+, with four audio PIDs,} with ffmpeg"
    # A contribution encoder's shape: CBR video whose HRD declares the whole buffer, kept
    # near full by noise, so the source sends pictures most of a second ahead of their
    # decode time and the export has to as well.
    INPUTS=(-f lavfi -i "testsrc2=size=1920x1080:rate=25,noise=alls=12:allf=t")
    AUDIO=(-an)
    if [[ -n "$HEADROOM" ]]; then
        # A broadcast feed's audio beside it: three MPEG-1 Layer II PIDs and an AC-3 one, in a
        # multiplex faster than the video's Rx (10.8 Mb/s). Only then can video packets arrive
        # faster than its transport buffer drains, so each slot has to interleave them with
        # the audio and the nulls. At 640 kb/s the AC-3 frame nearly fills
        # ATSC's 2,592-byte buffer, so the next frame needs its exact decode-time release.
        AUDIO=(-map 0:v)
        for k in 1 2 3 4; do
            INPUTS+=(-f lavfi -i "sine=frequency=$((330 * k)):sample_rate=48000")
            AUDIO+=(-map "$k:a")
        done
        AUDIO+=(-ac 2 -c:a mp2 -b:a 192k -c:a:3 ac3 -b:a:3 640k)
    fi
    ffmpeg -y -hide_banner -loglevel error \
        "${INPUTS[@]}" \
        -t "$DURATION" "${AUDIO[@]}" \
        -c:v libx264 -profile:v high -level 4.0 -preset veryfast -pix_fmt yuv420p \
        -x264-params "keyint=25:min-keyint=25:scenecut=0:nal-hrd=cbr" -b:v 9M -maxrate 9M -bufsize 9M \
        -f mpegts -muxrate "$BITRATE" -pcr_period 20 -pes_payload_size 0 "$SRC_TS"
elif [[ -n "$SPLICE" ]]; then
    echo "### generating ~${DURATION}s clip whose clock steps 16,844.5 s $SPLICE halfway, unflagged"
    # Nothing in the stream marks the switch: every PID's continuity counter breaks once, the
    # second encode joins mid-GOP, and no packet sets discontinuity_indicator. Passthrough must
    # carry it as it is, so the source's own continuity breaks are its only verdict.
    python3 "$DIR/splice.py" "$SRC_TS" "$SPLICE" --duration "$DURATION" --bitrate "$BITRATE"
elif [[ -n "$MPTS" ]]; then
    echo "### generating ~${DURATION}s two-program clip with ffmpeg"
    # Two services in one multiplex, each with its own PCR PID, their keyframes every 25 and
    # 40 frames: they coincide every 8 s, so most of the importer's groups, which open on
    # program 1's random access points, open mid-GOP for program 2.
    ffmpeg -y -hide_banner -loglevel error \
        -f lavfi -i "testsrc=size=640x360:rate=25" -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
        -f lavfi -i "testsrc2=size=640x360:rate=25" -f lavfi -i "sine=frequency=500:sample_rate=48000" \
        -t "$DURATION" -map 0:v -map 1:a -map 2:v -map 3:a \
        -c:v libx264 -profile:v high -preset veryfast -pix_fmt yuv420p -b:v 2M \
        -x264-params:v:0 "keyint=25:min-keyint=25:scenecut=0" -x264-params:v:1 "keyint=40:min-keyint=40:scenecut=0" \
        -c:a aac -b:a 128k \
        -program program_num=1:st=0:st=1 -program program_num=2:st=2:st=3 \
        -f mpegts -muxrate "$BITRATE" -pcr_period 20 -pes_payload_size 0 "$SRC_TS"
elif [[ -n "$LEAK" ]]; then
    echo "### generating ~${DURATION}s 1080p clip with no HRD at its level's 24 Mb/s leak with ffmpeg"
    # A full-rate feed's shape: with no HRD, level 4.0's leak from MB into EB (Rbx, 24 Mb/s)
    # is the video's only limit, and a target above the VBV's 24 Mb/s ceiling holds the
    # video at it, so the export has to admit the leak's whole rate.
    ffmpeg -y -hide_banner -loglevel error \
        -f lavfi -i "testsrc2=size=1920x1080:rate=25,noise=alls=24:allf=t" \
        -t "$DURATION" -an \
        -c:v libx264 -profile:v high -level 4.0 -preset veryfast -pix_fmt yuv420p \
        -x264-params "keyint=25:min-keyint=25:scenecut=0" -b:v 30M -maxrate 24M -bufsize 24M \
        -f mpegts -muxrate "$BITRATE" -pcr_period 20 -pes_payload_size 0 "$SRC_TS"
elif [[ -n "$FULL" ]]; then
    echo "### generating ~${DURATION}s 1080p clip at its level's leak with two audio PIDs, filling its multiplex with no nulls"
    # A full-rate contribution feed's shape: the --leak video beside an MP2 and a DVB AC-3
    # PID, with its PCR in the video's adaptation field and several audio frames a PES, and
    # no null packets, so the export has no room to spend more packets than the source on
    # clocks or audio framing. ffmpeg pads any multiplex rate it is
    # given, so mux with room to spare, drop the nulls, and stamp the clock at the rate the
    # rest fill. The PTS and DTS stay: moving them with each PCR would move B pictures
    # against their group's keyframe. The video absorbs the time the nulls leave
    # (drop_nulls.py), since it goes out far enough ahead of its DTS for its packets to
    # arrive a little earlier or later: muxed at most 0.5 s ahead, it arrives up to about
    # 0.65 s ahead once the nulls are gone. The audio keeps ffmpeg's placement.
    PADDED_TS="$HARNESS_RUN/padded.ts"
    PADDED_RATE=27000000
    ffmpeg -y -hide_banner -loglevel error \
        -f lavfi -i "testsrc2=size=1920x1080:rate=25,noise=alls=24:allf=t" \
        -f lavfi -i "sine=frequency=440:sample_rate=48000" \
        -f lavfi -i "sine=frequency=880:sample_rate=48000" \
        -t "$DURATION" -map 0:v -map 1:a -map 2:a -ac 2 \
        -c:v libx264 -profile:v high -level 4.0 -preset veryfast -pix_fmt yuv420p \
        -x264-params "keyint=25:min-keyint=25:scenecut=0" -b:v 30M -maxrate 24M -bufsize 24M \
        -c:a:0 mp2 -b:a:0 192k -c:a:1 ac3 -b:a:1 192k \
        -f mpegts -mpegts_flags system_b -muxrate "$PADDED_RATE" -pcr_period 20 -max_delay 500000 "$PADDED_TS"
    PACKETS=$(($(wc -c <"$PADDED_TS") / 188))
    NULLS=$(tsp -I file "$PADDED_TS" -P count --pid 0x1FFF --total -O drop 2>&1 |
        sed -n 's/.*counted \([0-9,]*\) packets.*/\1/p' | tr -d ,)
    [[ -n "$NULLS" ]] || {
        echo "error: could not count the generated clip's null packets" >&2
        exit 1
    }
    BITRATE=$((PADDED_RATE * (PACKETS - NULLS) / PACKETS))
    DROPPED_TS="$HARNESS_RUN/dropped.ts"
    python3 "$DIR/drop_nulls.py" "$PADDED_TS" "$DROPPED_TS" --pid 0x100
    tsp -I file "$DROPPED_TS" -P pcradjust --bitrate "$BITRATE" --ignore-pts --ignore-dts -O file "$SRC_TS"
    echo "  ${NULLS} null packets dropped of ${PACKETS}: ${BITRATE} b/s"
elif [[ -n "$CLOCKLESS" ]]; then
    AUDIO_ARGS=()
    if [[ "$CLOCKLESS" == audio-scte35 ]]; then
        ffmpeg -y -hide_banner -loglevel error -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
            -t "$DURATION" -ac 2 -c:a mp2 -b:a 128k -f mp2 "$HARNESS_RUN/audio.mp2"
        AUDIO_ARGS=(--audio "$HARNESS_RUN/audio.mp2")
    fi
    python3 "$DIR/clockless.py" generate "$CLOCKLESS" "$SRC_TS" --duration "$DURATION" --bitrate "$BITRATE" "${AUDIO_ARGS[@]}"
elif [[ -n "$KLV" ]]; then
    echo "### generating ~${DURATION}s clip with DVB AC-3 and KLV"
    # The importer carries KLV whole and decodes DVB AC-3 (system_b's private data with an
    # AC-3 descriptor) into its sync frames, which the export packs anew and announces as DVB
    # again. FFmpeg's default PES size puts several AC-3 sync frames in each, whose PTS times
    # only the first. klv.py then fills null slots with KLV.
    ffmpeg -y -hide_banner -loglevel error \
        -f lavfi -i "testsrc=size=1280x720:rate=25" \
        -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
        -f lavfi -i "sine=frequency=500:sample_rate=48000" \
        -t "$DURATION" -map 0:v -map 1:a -map 2:a -ac 2 \
        -c:v libx264 -profile:v high -preset veryfast -pix_fmt yuv420p \
        -x264-params "keyint=25:min-keyint=25:scenecut=0" -b:v 8M \
        -c:a:0 aac -b:a:0 128k -c:a:1 ac3 -b:a:1 192k \
        -f mpegts -mpegts_flags system_b -muxrate "$BITRATE" -pcr_period 20 "$HARNESS_RUN/media.ts"
    python3 "$DIR/klv.py" inject "$HARNESS_RUN/media.ts" "$SRC_TS" --report "$HARNESS_RUN/klv-injected.json"
elif [[ -n "$MPEG2" ]]; then
    echo "### generating ~${DURATION}s MPEG-2 video and MPEG audio clip"
    # Main Profile at Main Level with its whole VBV buffer, the shape of an SD contribution
    # feed. Variable rate, so the encoder codes vbv_delay 0xFFFF and the T-STD leak method applies.
    ffmpeg -y -hide_banner -loglevel error \
        -f lavfi -i "testsrc=size=720x576:rate=25" \
        -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
        -t "$DURATION" \
        -c:v mpeg2video -g 25 -bf 2 -b:v 6M -maxrate 8M -bufsize 1835008 \
        -c:a mp2 -b:a 192k \
        -f mpegts -muxrate "$BITRATE" -pcr_period 20 "$SRC_TS"
else
    echo "### generating ~${DURATION}s broadcast-like ${OPEN_GOP:+open-GOP }clip with ffmpeg"
    # CBR with a 20 ms PCR, like a contribution feed. Not cosmetic: `regulate`
    # paces on the source PCR, so a clip whose clock is coarse and whose rate is
    # unconstrained is released unevenly and finishes early (measured: a 20 s clip
    # in 17 s, and release jitter of its own). The harness then grades ffmpeg.
    X264="keyint=25:min-keyint=25:scenecut=0"
    # Open GOP: after the first IDR, every keyframe is a non-IDR I picture with a
    # recovery-point SEI. Fixed B placement in a 24-frame GOP puts three B pictures
    # right after each one in decode order, presented before it: leading pictures.
    [[ -n "$OPEN_GOP" ]] && X264="keyint=24:min-keyint=24:scenecut=0:open-gop=1:bframes=3:b-adapt=0"
    VIDEO=(-c:v libx264 -profile:v high -preset veryfast -pix_fmt yuv420p -x264-params "$X264" -b:v 8M)
    # x265 opens its GOPs by default; the closed-GOP profile needs each keyframe an IDR.
    [[ "$VIDEO_CODEC" == hevc ]] && VIDEO=(-c:v libx265 -preset veryfast -pix_fmt yuv420p
        -x265-params "keyint=25:min-keyint=25:scenecut=0:open-gop=0:log-level=error" -b:v 8M)
    AUDIO=(-c:a aac -b:a 128k)
    # Opus rides private data under its registration descriptor, each PES framed by the TS
    # control header; E-AC-3 rides ATSC's stream_type 0x87.
    [[ "$AUDIO_CODEC" == opus ]] && AUDIO=(-c:a libopus -b:a 128k)
    [[ "$AUDIO_CODEC" == eac3 ]] && AUDIO=(-c:a eac3 -b:a 192k)
    ffmpeg -y -hide_banner -loglevel error \
        -f lavfi -i "testsrc=size=1280x720:rate=25" \
        -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
        -t "$DURATION" "${VIDEO[@]}" "${AUDIO[@]}" \
        -f mpegts -muxrate "$BITRATE" -pcr_period 20 -pes_payload_size 0 "$SRC_TS"
fi
# A broadcast's clock wraps every 26.5 h: halfway through, every PCR, PTS and DTS crosses zero.
if [[ -n "$WRAP" ]]; then
    mv "$SRC_TS" "$HARNESS_RUN/media.ts"
    python3 "$DIR/wrap.py" "$HARNESS_RUN/media.ts" "$SRC_TS" --at "$((DURATION / 2))"
fi
# A KLV stream joins the program a third of the way in and leaves it two thirds in, each
# change announced by a PMT revision, in the clip's null slots.
if [[ -n "$REVISION" ]]; then
    mv "$SRC_TS" "$HARNESS_RUN/media.ts"
    python3 "$DIR/revision.py" inject "$HARNESS_RUN/media.ts" "$SRC_TS" --report "$HARNESS_RUN/revision-injected.json"
fi

if [[ -n "$FRAGMENT_PES" ]]; then
    python3 "$DIR/fragment_pes.py" "$SRC_TS" "$HARNESS_RUN/source-fragmented.ts" \
        --report "$HARNESS_RUN/fragmented-pes.json"
    mv "$HARNESS_RUN/source-fragmented.ts" "$SRC_TS"
fi

# No capture in this repository carries EIT, so the import path's EIT handling is
# otherwise untestable. Synthesise one, and report below which SI PIDs came back.
if [[ -n "$WITH_EIT" ]]; then
    "$DIR/make-eit-fixture.sh" "$SRC_TS" "$HARNESS_RUN/source-eit.ts"
    mv "$HARNESS_RUN/source-eit.ts" "$SRC_TS"
fi

# SCHEDULE carries the rate pcr-timing.py's schedule check grades against, and gates
# on it. The generated clip is muxed at $BITRATE, which is the rate the catalog records.
# The exporter pads to that plus one packet per 25 ms slot (60,160 b/s, its room for its
# own clock), and passthrough carries the source's own rate, on a constant-rate schedule:
# every interval is the bytes the rate implies, to one packet. Passthrough keeps it from the
# first PCR. The exporter joins as the import starts, so it is unpadded for the two seconds
# the import measures the rate over, and the two one-second margin windows it may need to show
# the spare to send audio ahead. A
# --source capture's rate is not known here, so for that, recovered interval included, the
# grader estimates it, says so, and only reports. Neither does a whole --squeeze capture owe
# one: the path dropped media, and the export, catching up on what the queue held, sends what
# it has without the stuffing it fell behind on, so for a second or more its PCRs run ahead of
# the rate. Its recovered interval is graded on the schedule, which is cleared after that.
EXPORT_RATE=$((BITRATE + 60160))
[[ -n "$PASSTHROUGH" ]] && EXPORT_RATE="$BITRATE"
SCHEDULE=()
[[ -z "$SOURCE" ]] && SCHEDULE=(--mux-rate "$EXPORT_RATE" --schedule-pct-min 99)
# Only a padded output times each packet, which a decoder buffer filled this far depends on,
# so these arms give the export the rate from the first byte rather than wait for the catalog's.
if [[ -n "$HRD$HEADROOM$LEAK$FULL" && -z "$SRT$PASSTHROUGH" ]]; then
    EXPORT+=(--mux-rate "$EXPORT_RATE")
elif [[ -z "$SOURCE$PASSTHROUGH" ]]; then
    SCHEDULE+=(--unpadded-s 4)
fi
[[ -n "$EXPORT_RATE_FLAG" ]] && EXPORT+=(--mux-rate "$EXPORT_RATE_FLAG")

# The PMT/content comparison needs clean delivery as the input clock advances.
# An explicitly impaired path still measures what the live transport sheds.
if [[ -n "$REVISION" && -z "$IMPAIRED" ]]; then
    echo "### round-tripping PMT revisions on a paused clock"
    if ! (cd "$WORKSPACE" && cargo run --locked ${flag[@]+"${flag[@]}"} -p moq-cli --example ts-roundtrip -- \
        "$BITRATE" "${EXPORT[1]:-1s}" <"$SRC_TS" >"$SUB_TS" 2>"$HARNESS_RUN/sub.log"); then
        dump_logs
        exit 1
    fi
    if [[ -n "$CAPTURE_OUT" ]]; then
        cp "$SUB_TS" "$CAPTURE_OUT"
    fi
    grade_decode
    grade_gst
    report_si
    grade_revision
    grade_compliance
    exit 0
fi

TARGET_BASE=$(cargo metadata --format-version 1 --manifest-path "$WORKSPACE/Cargo.toml" --no-deps |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
[[ -n "$TARGET_BASE" ]] || {
    echo "error: could not resolve cargo target directory" >&2
    exit 1
}

echo "### building moq-relay + moq-cli ($PROFILE)"
[[ -n "$IMPAIRED$SRT" ]] && flag+=(-p moq-shaper)
(cd "$WORKSPACE" && cargo build --locked ${flag[@]+"${flag[@]}"} -p moq-relay -p moq-cli)
RELAY="$TARGET_BASE/$PROFILE/moq-relay"
MOQ="$TARGET_BASE/$PROFILE/moq"
SHAPER="$TARGET_BASE/$PROFILE/moq-shaper"

# Held for the rest of the run, so a concurrent harness cannot pick the same
# number between here and the relay's bind.
harness_port relay "$PORT"
PORT="$HARNESS_PORT"
URL="http://127.0.0.1:${PORT}"

# The reservation covers other harness runs, not the rest of the machine, so
# still refuse a port some unrelated process is already serving on. Without this
# the readiness probe below would be satisfied by that relay while ours died on
# its failed bind, and the round-trip would grade a binary nobody built here.
if harness_probe "$URL/certificate.sha256"; then
    echo "error: something is already listening on 127.0.0.1:${PORT} (stale relay?)" >&2
    exit 1
fi

echo "### starting relay on 127.0.0.1:${PORT} ($VERSION)"
printf '%s\n' "$VERSION" >"$HARNESS_RUN/moq-version.txt"
harness_spawn relay "$HARNESS_RUN/relay.log" "$RELAY" "$DIR/relay.toml" \
    --listen-version "$VERSION" --listen "127.0.0.1:${PORT}" --web-http-listen "127.0.0.1:${PORT}"
if ! harness_ready "$URL/certificate.sha256" 30 "$HARNESS_PID"; then
    echo "error: relay never became ready" >&2
    sed 's/^/  relay: /' "$HARNESS_RUN/relay.log" >&2 || true
    exit 1
fi
harness_endpoint relay "$URL"

# Subscribers dial the relay directly, or the shaper in front of it under --rate or --outage.
# The shaper carries only UDP, so the certificate's fingerprint comes from the relay itself.
SEED="${TSC_SEED:-1}"
SUB_CONNECT=(--connect "$URL")
if [[ -n "$IMPAIRED" ]]; then
    harness_port shaper
    SUB_PORT="$HARNESS_PORT"
    PATH_DESC="${RATE:+$RATE b/s behind a $QUEUE queue, }${OUTAGE:+$OUTAGE outage, }${RTT} RTT"
    {
        printf 'name = "ts-subscriber"\nseed = %s\n\n[up]\ndelay = "%s"\n\n[down]\ndelay = "%s"\n' "$SEED" "$UP_DELAY" "$DOWN_DELAY"
        # One datagram of burst, so the bucket paces a flight instead of letting it through whole.
        if [[ -n "$RATE" ]]; then
            printf '\n[down.rate]\nbits_per_second = %s\nburst = 1500\nqueue = "%s"\n' "$RATE" "$QUEUE"
        fi
        if [[ -n "$OUTAGE" ]]; then
            printf '\n[[down.steps]]\nat = "%sms"\nloss = 1\n' "$OUTAGE_AT"
            printf '\n[[down.steps]]\nat = "%sms"\nloss = 0\n' "$RESTORE_AT"
        fi
    } >"$HARNESS_RUN/shaper.toml"
    echo "### starting moq-shaper on 127.0.0.1:${SUB_PORT}: ${PATH_DESC} to the subscriber, seed $SEED"
    harness_spawn shaper "$HARNESS_RUN/shaper.log" "$SHAPER" --listen "127.0.0.1:$SUB_PORT" \
        --target "127.0.0.1:$PORT" --profile "$HARNESS_RUN/shaper.toml" --report "$HARNESS_RUN/shaper.json"
    SUB_SHAPER_PID="$HARNESS_PID"
    # It prints its seed and profile once bound; a subscriber dialing before that loses its handshake.
    until grep -q '^shaper:' "$HARNESS_RUN/shaper.log" 2>/dev/null; do
        if harness_exited "$SUB_SHAPER_PID"; then
            echo "error: moq-shaper exited before binding" >&2
            sed 's/^/  shaper: /' "$HARNESS_RUN/shaper.log" >&2 || true
            exit 1
        fi
        sleep 0.05
    done
    # No WebSocket fallback: it would race the impaired QUIC path over TCP, which the shaper does not carry.
    FINGERPRINT=$(curl -fsS "$URL/certificate.sha256")
    SUB_CONNECT=(--connect "https://127.0.0.1:${SUB_PORT}" --connect-tls-fingerprint "$FINGERPRINT" --connect-websocket-enabled=false)
fi

# ── SRT legs ────────────────────────────────────────────────────────────────
# Real libsrt on both sides of moq-srt: FFmpeg calls `import srt --listen` through moq-shaper, and
# calls `export srt --listen` directly, each sending or receiving the TS bytes untouched, at a 1 s
# latency. The ingest carries 1.1 times the mux rate behind a 250 ms queue, 25 ms each way by default: the
# encoder's bursts queue against the 50 ms round trip, well inside the latency, so the round trip
# is graded whole, and on its arrival timing. --squeeze halves the rate for 1.5 s halfway in behind
# a 100 ms queue, more than SRT recovers inside its latency: the capture must lose media, then carry
# the source intact from SQUEEZE_INTACT seconds of its clock on (set with the argument checks).
SRT_LATENCY=1s
# The export follows the finished broadcast this long before closing, so libsrt plays out what its
# TSBPD buffer holds first: moq-srt's sender (kodecs-srt) closes once everything is acknowledged,
# and libsrt drops what it still holds when the close arrives (moq-dev/kodecs#357).
SRT_FOLLOW=3s
if [[ -n "$SRT" ]]; then
    harness_port srt-import
    SRT_IMPORT_PORT="$HARNESS_PORT"
    harness_port srt-export
    SRT_EXPORT_PORT="$HARNESS_PORT"
    harness_port ingest
    INGEST_PORT="$HARNESS_PORT"
    INGEST_RATE=$((BITRATE * 11 / 10))
    INGEST_QUEUE=250ms
    [[ -n "$SQUEEZE" ]] && INGEST_QUEUE=100ms
    INGEST_DESC="${INGEST_RATE} b/s behind a ${INGEST_QUEUE} queue, ${RTT} RTT${SQUEEZE:+, halved for 1.5 s from $((DURATION / 2)) s}"
    {
        printf 'name = "ts-srt"\nseed = %s\n\n[up]\ndelay = "%s"\n' "$SEED" "$UP_DELAY"
        printf '\n[up.rate]\nbits_per_second = %s\nburst = 1500\nqueue = "%s"\n' "$INGEST_RATE" "$INGEST_QUEUE"
        if [[ -n "$SQUEEZE" ]]; then
            printf '\n[[up.steps]]\nat = "%sms"\nbits_per_second = %s\n' $((DURATION * 500)) $((INGEST_RATE / 2))
            printf '\n[[up.steps]]\nat = "%sms"\nbits_per_second = %s\n' $((DURATION * 500 + 1500)) "$INGEST_RATE"
        fi
        printf '\n[down]\ndelay = "%s"\n' "$DOWN_DELAY"
    } >"$HARNESS_RUN/ingest.toml"
    echo "### starting moq-shaper on 127.0.0.1:${INGEST_PORT}: ${INGEST_DESC} into the SRT import, seed $SEED"
    harness_spawn ingest "$HARNESS_RUN/ingest.log" "$SHAPER" --listen "127.0.0.1:$INGEST_PORT" \
        --target "127.0.0.1:$SRT_IMPORT_PORT" --profile "$HARNESS_RUN/ingest.toml" --report "$HARNESS_RUN/ingest.json"
    INGEST_PID="$HARNESS_PID"
    SRT_IMPORT=(import srt --listen "127.0.0.1:$SRT_IMPORT_PORT" --latency "$SRT_LATENCY")
    SRT_EXPORT=(export srt --listen "127.0.0.1:$SRT_EXPORT_PORT" --latency "$SRT_LATENCY" --follow "$SRT_FOLLOW")
    if [[ -n "$PASSTHROUGH" ]]; then
        SRT_IMPORT+=(--passthrough)
        SRT_EXPORT+=(--passthrough)
    fi
    # The readiness wait below reads their INFO lines, which an inherited RUST_LOG=warn would hide.
    SRT_LOG="${RUST_LOG:-info},moq::srt=info"
    harness_spawn srt-import "$HARNESS_RUN/pub.log" env RUST_LOG="$SRT_LOG" \
        "$MOQ" --connect "$URL" --connect-version "$VERSION" --broadcast "$BROADCAST" "${SRT_IMPORT[@]}"
    SRT_IMPORT_PID="$HARNESS_PID"
    harness_spawn srt-export "$HARNESS_RUN/sub.log" env RUST_LOG="$SRT_LOG" \
        "$MOQ" "${SUB_CONNECT[@]}" --connect-version "$VERSION" --broadcast "$BROADCAST" "${SRT_EXPORT[@]}"
    SRT_EXPORT_PID="$HARNESS_PID"
    # Each logs once bound; an SRT call before that goes unanswered.
    for leg in ingest:"$INGEST_PID":ingest.log:'^shaper:' import:"$SRT_IMPORT_PID":pub.log:'SRT listening' \
        export:"$SRT_EXPORT_PID":sub.log:'SRT listening'; do
        IFS=: read -r name pid log pattern <<<"$leg"
        until sed 's/\x1b\[[0-9;]*m//g' "$HARNESS_RUN/$log" 2>/dev/null | grep -q "$pattern"; do
            if harness_exited "$pid"; then
                echo "error: the SRT $name exited before binding" >&2
                sed "s/^/  $name: /" "$HARNESS_RUN/$log" >&2 || true
                exit 1
            fi
            sleep 0.05
        done
    done
fi

# Start the subscriber first so it is waiting on the announce before the
# publisher appears; a live broadcast has no history, so a late joiner would miss
# the start of the stream (or the whole thing for a short clip).
#
# In --live mode the grader reads that stdout directly rather than a capture: it
# stamps each 188-byte read, which is the only way release timing survives at all
# (a file has none left in it). It stops itself after its own window, so the
# round-trip below still bounds the run.

# Both halves matter and `wait` can only report one, so record each. The
# exporter's own status is not incidental here: it decides whether the grader saw
# the whole window or graded a stream that ended under it.
# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
grade_live() {
    # `set -e` would abort on the pipeline's own failure, which is exactly the
    # status we are here to record.
    set +e
    timeout -k 3 $((DURATION + 20)) \
        "$MOQ" "${SUB_CONNECT[@]}" --connect-version "$VERSION" --broadcast "$BROADCAST" export ts ${EXPORT[@]+"${EXPORT[@]}"} 2>"$HARNESS_RUN/sub.log" |
        ts_drain python3 "$DIR/pcr-timing.py" --live --seconds "$DURATION" --release-pct-max 1 $STRICT \
            --report-json "$HARNESS_RUN/pcr-timing.json" \
            ${SCHEDULE[@]+"${SCHEDULE[@]}"} ${PASSTHRU[@]+"${PASSTHRU[@]}"} >"$HARNESS_RUN/timing.out" 2>&1
    printf '%s\n' "${PIPESTATUS[0]} ${PIPESTATUS[1]}" >"$HARNESS_RUN/timing.rc"
}

# FFmpeg's libsrt calls the SRT export and passes what arrives on as it arrives, until the export
# closes the connection after the broadcast's end. A clean path's capture is also stamped on
# arrival by pcr-timing.py, as the --live arm's is: a stall the export later caught up on leaves
# nothing in the file, but fails the release and drift checks.
# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
capture_srt() {
    set +e
    local url="srt://127.0.0.1:$SRT_EXPORT_PORT?mode=caller&streamid=live&latency=$((${SRT_LATENCY%s} * 1000000))"
    if [[ -n "$SQUEEZE$IMPAIRED" ]]; then
        timeout -k 3 $((DURATION + 20)) ffmpeg -nostdin -hide_banner -loglevel error -f data -i "$url" \
            -map 0 -c copy -f data -y "$SUB_TS" 2>"$HARNESS_RUN/srt-receiver.log"
        return
    fi
    timeout -k 3 $((DURATION + 20)) ffmpeg -nostdin -hide_banner -loglevel error -f data -i "$url" \
        -map 0 -c copy -f data - 2>"$HARNESS_RUN/srt-receiver.log" |
        tee "$SUB_TS" |
        ts_drain python3 "$DIR/pcr-timing.py" --live --until-eof --seconds "$DURATION" --release-pct-max 1 \
            --report-json "$HARNESS_RUN/pcr-timing.json" ${SCHEDULE[@]+"${SCHEDULE[@]}"} >"$HARNESS_RUN/timing.out" 2>&1
    local status=("${PIPESTATUS[@]}")
    printf '%s\n' "${status[2]}" >"$HARNESS_RUN/timing.rc"
    ((status[1] == 0)) || return "${status[1]}"
    return "${status[0]}"
}

# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
capture() {
    timeout -k 3 $((DURATION + 20)) \
        "$MOQ" "${SUB_CONNECT[@]}" --connect-version "$VERSION" --broadcast "$BROADCAST" export ts ${EXPORT[@]+"${EXPORT[@]}"} >"$SUB_TS" 2>"$HARNESS_RUN/sub.log"
}

# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
capture_b() {
    # Joining late is the point. Two exporters started together can agree on a
    # cadence by having started together, which is the confound this arm exists to
    # remove: a leg that joins mid-broadcast has to derive its emission points from
    # the media, because it has no shared history to derive them from.
    sleep "$PAIR_JOIN"
    timeout -k 3 $((DURATION + 20)) \
        "$MOQ" "${SUB_CONNECT[@]}" --connect-version "$VERSION" --broadcast "$BROADCAST" export ts ${EXPORT[@]+"${EXPORT[@]}"} >"$SUB_B_TS" 2>"$HARNESS_RUN/sub-b.log"
}

# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
capture_program() {
    sleep "$PROGRAM_JOIN"
    python3 "$DIR/first-byte.py" "$SUB_TS" "$HARNESS_RUN/first-byte.txt" -- timeout -k 3 $((DURATION + 20)) \
        "$MOQ" "${SUB_CONNECT[@]}" --connect-version "$VERSION" --broadcast "${BROADCAST%.hang}/$PROGRAM.hang" \
        export ts ${EXPORT[@]+"${EXPORT[@]}"} 2>"$HARNESS_RUN/sub.log"
}

if [[ -n "$LIVE" ]]; then
    echo "### grading subscriber output live (export ts | pcr-timing.py)"
    harness_spawn sub - grade_live
    SUB_PID="$HARNESS_PID"
elif [[ -n "$SRT" ]]; then
    echo "### capturing the SRT export with libsrt (FFmpeg srt://)"
    harness_spawn sub - capture_srt
    SUB_PID="$HARNESS_PID"
elif [[ -z "$PROGRAM" ]]; then
    echo "### capturing subscriber output (export ts)"
    harness_spawn sub - capture
    SUB_PID="$HARNESS_PID"
fi
if [[ -n "$PAIR" ]]; then
    echo "### capturing a second subscriber, joining ${PAIR_JOIN}s late"
    harness_spawn sub-b - capture_b
    SUB_B_PID="$HARNESS_PID"
fi
sleep 1

# Pace on the source PCR (real media time), not a fixed bitrate: a synthetic clip
# compresses tiny, so bitrate pacing would rush the whole stream out in a blink.
# `--wait-min 5` is what makes that pacing fine-grained enough to measure against:
# at the default, `regulate` releases in ~50 ms chunks, which is jitter of its own
# on top of whatever the exporter does (measured: p95 40 ms at the default, 1 ms
# at 5). It is the publisher's granularity, not the exporter's, so the harness has
# to be well inside it or it grades tsp.
# Bounded like the subscriber: if the relay stalls after readiness, `moq import
# ts` could otherwise block `wait "$PUB_PID"` forever. The bound adds the 30 s
# default max-age a finished import stays up for after EOF. tsp/moq stderr lands
# in pub.log, which the empty-capture handler below dumps on failure.
echo "### publishing PCR-paced TS -> $BROADCAST"
# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
publish() {
    # shellcheck disable=SC2016  # $1..$5 are the child bash -c positionals, not ours.
    timeout -k 3 $((DURATION + 20 + 30)) bash -o pipefail -c '
        tsp -I file "$1" -P regulate --pcr-synchronous --wait-min 5 |
            "$2" --connect "$3" --connect-version "$5" --broadcast "$4" "${@:6}"
    ' _ "$SRC_TS" "$MOQ" "$URL" "$BROADCAST" "$VERSION" "${IMPORT[@]}"
}
# FFmpeg's libsrt sends the paced TS bytes untouched, seven packets a message, to the SRT import
# through the shaper, and closes the connection at its end, which ends the broadcast.
# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
publish_srt() {
    # shellcheck disable=SC2016  # $1..$3 are the child bash -c positionals, not ours.
    timeout -k 3 $((DURATION + 20)) bash -o pipefail -c '
        tsp -I file "$1" -P regulate --pcr-synchronous --wait-min 5 |
            ffmpeg -nostdin -hide_banner -loglevel error -f data -raw_packet_size 1316 -i pipe:0 \
                -map 0 -c copy -f data -flush_packets 1 "srt://127.0.0.1:$2?mode=caller&streamid=live&latency=$3"
    ' _ "$SRC_TS" "$INGEST_PORT" $((${SRT_LATENCY%s} * 1000000))
}
# The source plays live into a UDP port whether or not an import reads it, so a killed
# import loses what it held and what arrives while it is down, as a contribution feed would.
# The export runs on throughout. Each import's input is kept, so passthrough.py can place
# the downtime in the source.
# shellcheck disable=SC2329  # invoked indirectly via 'harness_spawn'
publish_restart() {
    set +e
    local feed status
    # A second without a datagram ends an import's input once the source has finished.
    # The subshell that runs moq records its PID before becoming it, so the kill hits moq alone.
    import_run() {
        # shellcheck disable=SC2016  # $1.. are the child bash -c positionals, not ours.
        timeout -k 3 $((DURATION + 20 + 30)) bash -o pipefail -c '
            tsp -I ip --receive-timeout 1000 "$1" | tee "$2" | {
                echo "$BASHPID" >"$3"
                exec "${@:4}"
            }
        ' _ "$SOURCE_PORT" "$HARNESS_RUN/import-$1.ts" "$HARNESS_RUN/import-$1.pid" \
            "$MOQ" --connect "$URL" --connect-version "$VERSION" --broadcast "$BROADCAST" "${IMPORT[@]}"
    }
    import_run 1 &
    local first=$!
    tsp -I file "$SRC_TS" -P regulate --pcr-synchronous --wait-min 5 -O ip "127.0.0.1:$SOURCE_PORT" &
    feed=$!
    sleep "$RESTART"
    echo "### killing the import ${RESTART}s in"
    kill -KILL "$(cat "$HARNESS_RUN/import-1.pid")"
    wait "$first"
    printf 'killed import: %s\n' "$?" >>"$HARNESS_RUN/process-status.log"
    sleep 0.5
    echo "### restarting the import"
    import_run 2
    status=$?
    printf 'restarted import: %s\n' "$status" >>"$HARNESS_RUN/process-status.log"
    wait "$feed" || return $?
    return "$status"
}
if [[ -n "$RESTART" ]]; then
    harness_port source
    SOURCE_PORT="$HARNESS_PORT"
    harness_spawn pub "$HARNESS_RUN/pub.log" publish_restart
elif [[ -n "$SRT" ]]; then
    harness_spawn pub "$HARNESS_RUN/srt-sender.log" publish_srt
else
    harness_spawn pub "$HARNESS_RUN/pub.log" publish
fi
PUB_PID="$HARNESS_PID"
# The late joiner starts once the publisher has, so its join is that far into the broadcast.
if [[ -n "$PROGRAM" ]]; then
    echo "### capturing program $PROGRAM's broadcast (export ts), joining ${PROGRAM_JOIN}s in"
    harness_spawn sub - capture_program
    SUB_PID="$HARNESS_PID"
fi

if ! ts_wait "$PUB_PID" publisher; then
    dump_logs
    exit 1
fi

# SIGTERM, not the harness's SIGKILL: the shaper writes its counters and fails if the
# profile never acted, which would turn the impaired run into an unimpaired pass.
# shellcheck disable=SC2329  # invoked once the subscriber is done, below
check_path() {
    local pid="$1" name="$2" direction="$3" counter
    shift 3
    kill -TERM -- -"$pid" 2>/dev/null || true
    ts_wait "$pid" "$name" || {
        cat "$HARNESS_RUN/$name.log" >&2
        return 1
    }
    tail -n 1 "$HARNESS_RUN/$name.log"
    for counter in "$@"; do
        if ! python3 -c 'import json, sys; sys.exit(json.load(open(sys.argv[1]))[sys.argv[2]][sys.argv[3]] == 0)' \
            "$HARNESS_RUN/$name.json" "$direction" "$counter"; then
            echo "error: $name $counter none of the $direction datagrams" >&2
            return 1
        fi
    done
}

stop_shaper() {
    [[ -n "$IMPAIRED$SRT" ]] || return 0
    echo "### path (moq-shaper, seed $SEED)"
    if [[ -n "$SRT" ]]; then
        check_path "$INGEST_PID" ingest up throttled ${SQUEEZE:+overflowed} || return 1
    fi
    if [[ -n "$IMPAIRED" ]]; then
        local overflow=""
        [[ -n "$RATE" && "${MOQ_QUIC_CONGESTION_CONTROL:-}" == cubic ]] && overflow=overflowed
        check_path "$SUB_SHAPER_PID" shaper down ${RATE:+throttled} ${OUTAGE:+lost} $overflow || return 1
    fi
    if [[ -n "$EXPECT_SHED" ]] && ! sed 's/\x1b\[[0-9;]*m//g' "$HARNESS_RUN/sub.log" | grep -E 'media skipped upstream|missed its deadline' >/dev/null; then
        echo "error: the export shed nothing, so ${RATE} b/s never narrowed the path below the media; lower --rate" >&2
        return 1
    fi
    # What the path dropped beside what that cost the output: QUIC retransmits the former,
    # and the exporter counts the units that still missed their deadline or never came.
    sed 's/\x1b\[[0-9;]*m//g' "$HARNESS_RUN/sub.log" | grep -E 'TS (export|passthrough) release clock' | tail -n 1 |
        grep -oE 'dropped=[0-9]*( trimmed=[0-9]* gaps=[0-9]*)?' | sed 's/^/  export: /' || true
}

# ── live: the grader owns the verdict ───────────────────────────────────────
if [[ -n "$LIVE" ]]; then
    harness_wait "$SUB_PID" || true
    stop_shaper || exit 1
    if [[ ! -s "$HARNESS_RUN/timing.rc" ]]; then
        echo "error: the live grader never reported a status" >&2
        dump_logs
        exit 1
    fi
    read -r EXPORT_RC GRADE_RC <"$HARNESS_RUN/timing.rc"
    echo
    cat "$HARNESS_RUN/timing.out"
    # The grader drains after its measurement window, so no broken pipe or
    # timeout is an expected successful export.
    printf 'exporter: %s\ngrader: %s\n' "$EXPORT_RC" "$GRADE_RC" >>"$HARNESS_RUN/process-status.log"
    if [[ "$EXPORT_RC" -ne 0 ]]; then
        echo >&2
        echo "error: the exporter exited $EXPORT_RC" >&2
        dump_logs
        exit 1
    fi
    if [[ "$GRADE_RC" -ne 0 ]]; then
        echo >&2
        echo "error: PCR timing analysis failed (see round-trip logs below)" >&2
        dump_logs
        exit "$GRADE_RC"
    fi
    exit 0
fi

# Let the exporter drain to EOF within its existing timeout. Killing it after a
# sleep can both truncate a valid tail and conceal an earlier process failure.
EXPORTED=0
ts_wait "$SUB_PID" exporter || EXPORTED=$?
# The path's counters explain a failed export too, so they come first.
stop_shaper || exit 1
if [[ "$EXPORTED" -ne 0 ]]; then
    dump_logs
    exit 1
fi

if [[ ! -s "$SUB_TS" ]]; then
    echo "error: subscriber captured no data" >&2
    dump_logs
    exit 1
fi

# ── pair: the two captures are the measurement ──────────────────────────────
if [[ -n "$PAIR" ]]; then
    if ! ts_wait "$SUB_B_PID" exporter-b; then
        dump_logs
        cat "$HARNESS_RUN/sub-b.log" >&2
        exit 1
    fi
    if [[ ! -s "$SUB_B_TS" ]]; then
        echo "error: the second subscriber captured no data" >&2
        sed 's/^/  sub-b: /' "$HARNESS_RUN/sub-b.log" >&2 || true
        dump_logs
        exit 1
    fi
    echo "### captured $(wc -c <"$SUB_TS" | tr -d ' ') + $(wc -c <"$SUB_B_TS" | tr -d ' ') bytes -> comparing table anchors"
    echo
    if ! python3 "$DIR/table-anchor.py" "$SUB_TS" "$SUB_B_TS" --source "$SRC_TS" \
        --report-json "$HARNESS_RUN/table-anchor.json" $STRICT \
        ${PASSTHRU[@]+"${PASSTHRU[@]}"}; then
        echo >&2
        echo "error: table anchor analysis failed (see round-trip logs below)" >&2
        sed 's/^/  sub-b: /' "$HARNESS_RUN/sub-b.log" >&2 || true
        dump_logs
        exit 1
    fi
    exit 0
fi

if [[ -n "$CAPTURE_OUT" ]]; then
    cp "$SUB_TS" "$CAPTURE_OUT"
fi

# ── program: one program of the multiplex, joined late ──────────────────────
# Its own export of the program's own broadcast: it must start promptly, carry that program alone,
# and lose nothing from the group it joined on to the end.
if [[ -n "$PROGRAM" ]]; then
    FIRST_BYTE=$(<"$HARNESS_RUN/first-byte.txt")
    echo "### captured $(wc -c <"$SUB_TS" | tr -d ' ') bytes of program $PROGRAM, the first ${FIRST_BYTE}s after the export started"
    if awk -v t="$FIRST_BYTE" -v max="$FIRST_BYTE_MAX" 'BEGIN { exit !(t > max) }'; then
        echo "error: the export's first byte took ${FIRST_BYTE}s, past ${FIRST_BYTE_MAX}s" >&2
        dump_logs
        exit 1
    fi
    echo
    if ! python3 "$DIR/holes.py" "$SUB_TS" "$SRC_TS" --program "$PROGRAM" --join "$PROGRAM_JOIN"; then
        echo >&2
        echo "error: the capture is not program $PROGRAM alone and whole; the exporter reported:" >&2
        sed 's/\x1b\[[0-9;]*m//g' "$HARNESS_RUN/sub.log" |
            grep -E 'TS export release clock|media skipped upstream|missed its deadline|group evicted' |
            tail -n 20 | sed 's/^/  sub: /' >&2 || true
        exit 1
    fi
    exit 0
fi

echo "### captured $(wc -c <"$SUB_TS" | tr -d ' ') bytes -> analyzing"

# ── SRT: arrival timing, or the recovery from a squeeze ─────────────────────
if [[ -n "$SRT" && -z "$SQUEEZE$IMPAIRED" ]]; then
    echo
    cat "$HARNESS_RUN/timing.out"
    if [[ "$(cat "$HARNESS_RUN/timing.rc" 2>/dev/null)" != 0 ]]; then
        echo >&2
        echo "error: the SRT capture did not arrive on the export's schedule (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi
fi
INTACT_TS="$HARNESS_RUN/intact.ts"
grade_recovery() {
    echo
    if ! python3 "$DIR/recovery.py" "$SRC_TS" "$SUB_TS" --after "$SQUEEZE_INTACT" --out "$INTACT_TS" ${PASSTHROUGH:+--passthrough}; then
        echo >&2
        echo "error: the capture did not lose media and then recover (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi
}

# ── passthrough: the source is the oracle ───────────────────────────────────
# Every captured packet must be the source's at its exact position from the first one on, and
# compliance.py must grade the capture as it grades that interval of the source, whatever the
# source's own verdict. A gap fails here as it does under
# holes.py; passthrough.py says whether packets went missing or were rewritten. A path narrower
# than the multiplex (--rate) has to shed, so there gaps are reported rather than failed, but
# the capture must still end on the source's last packet.
if [[ -n "$PASSTHROUGH" ]]; then
    # Under --squeeze only the interval after the recovery is owed, packet for packet.
    GRADED_TS="$SUB_TS"
    if [[ -n "$SQUEEZE" ]]; then
        grade_recovery
        GRADED_TS="$INTACT_TS"
    fi
    echo
    GRADE=(${IMPAIRED:+--loss-ok})
    [[ -n "$RESTART" ]] && GRADE=(--restart "$HARNESS_RUN/import-1.ts" "$HARNESS_RUN/import-2.ts")
    if ! python3 "$DIR/passthrough.py" "$SRC_TS" "$GRADED_TS" ${GRADE[@]+"${GRADE[@]}"} --report-json "$HARNESS_RUN/passthrough.json"; then
        echo >&2
        echo "error: the capture is not the source's packets in place; the exporter reported:" >&2
        sed 's/\x1b\[[0-9;]*m//g' "$HARNESS_RUN/sub.log" |
            grep -E 'TS passthrough release clock|media skipped upstream|missed its deadline|group evicted' |
            tail -n 20 | sed 's/^/  sub: /' >&2 || true
        exit 1
    fi
    echo
    if [[ -z "$SOURCE$OPEN_GOP$HRD$HEADROOM$LEAK$FULL$MPTS$IMPAIRED$SPLICE$RESTART" ]]; then
        python3 "$DIR/decode.py" "$SRC_TS" "$GRADED_TS" --output "$HARNESS_RUN/decode" || exit 1
    else
        echo "decoded-content comparison: not covered for this profile"
    fi
    exit 0
fi

# The initial decoded-content profile is the generated closed-GOP H.264/AAC
# pair. Other arms retain their specific structural/model oracles until their
# acquisition and decoder-priming contracts are covered by fixtures. A path
# narrower than the media sheds groups, which only holes.py grades.
# Under --squeeze the capture is graded from its recovery on, as a capture that joined there.
if [[ -n "$SQUEEZE" ]]; then
    grade_recovery
    FULL_TS="$SUB_TS"
    SUB_TS="$INTACT_TS"
    grade_decode
    grade_gst
    # The export has caught up by the cut, so the interval owes the schedule the loss excuses the
    # whole capture from.
    grade_timing intact-pcr-timing
    SCHEDULE=()
    SUB_TS="$FULL_TS"
elif [[ -z "$SOURCE$OPEN_GOP$HRD$HEADROOM$LEAK$FULL$KLV$MPEG2$CLOCKLESS$IMPAIRED" ]]; then
    grade_decode
    grade_gst
else
    echo "decoded-content comparison: not covered for this profile"
fi

# The other generated clips keep one frame step per stream, so media missing from the capture
# shows in its timestamps even where its content is not compared. The compliance checks below
# grade only the access units that arrived. An impaired path may shed whole groups,
# but never the last, which a stall or a
# latency that grew with the queue would cost.
if [[ -n "$HRD$HEADROOM$LEAK$FULL$KLV$MPEG2" || (-n "$IMPAIRED" && -z "$SOURCE") ]]; then
    echo
    if ! python3 "$DIR/holes.py" "$SUB_TS" "$SRC_TS" ${IMPAIRED:+--shed}; then
        echo >&2
        echo "error: the capture is missing media; the exporter reported:" >&2
        sed 's/\x1b\[[0-9;]*m//g' "$HARNESS_RUN/sub.log" |
            grep -E 'TS export release clock|media skipped upstream|missed its deadline|group evicted' |
            tail -n 20 | sed 's/^/  sub: /' >&2 || true
        exit 1
    fi
fi

report_si

# Leading pictures are only decodable in continuous playback, which is the case this
# subscriber is in, so the round-trip owes every one of them, in decode order.
if [[ -n "$OPEN_GOP" ]]; then
    echo
    if ! python3 "$DIR/open-gop.py" "$SRC_TS" "$SUB_TS" $STRICT; then
        echo >&2
        echo "error: open-GOP analysis failed (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi
fi

# Each private PES is the source's, at the source's placement.
if [[ -n "$CLOCKLESS" ]]; then
    python3 "$DIR/clockless.py" grade "$CLOCKLESS" "$SRC_TS" "$SUB_TS"
fi

if [[ -n "$KLV" ]]; then
    echo
    if ! python3 "$DIR/klv.py" grade "$SRC_TS" "$SUB_TS" --report-json "$HARNESS_RUN/klv.json"; then
        echo >&2
        echo "error: KLV analysis failed (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi
fi

if [[ -n "$MPEG2" ]]; then
    echo
    if ! python3 "$DIR/mpeg2.py" "$SRC_TS" "$SUB_TS"; then
        echo >&2
        echo "error: the MPEG-2 video did not survive the round trip (see round-trip logs below)" >&2
        dump_logs
        exit 1
    fi
fi

# The export announces each layout the source's PMT revised to, at the next version.
if [[ -n "$REVISION" ]]; then
    grade_revision
fi

# The delay's lead over the source's hides packets the export spends beyond the source's
# until it runs out, so they are counted outright.
if [[ -n "$FULL" ]]; then
    echo
    if ! python3 "$DIR/overhead.py" "$SRC_TS" "$SUB_TS"; then
        echo >&2
        echo "error: the export spends more packets than its source on clocks and audio" >&2
        dump_logs
        exit 1
    fi
fi
grade_compliance
