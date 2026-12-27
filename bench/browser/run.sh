#!/usr/bin/env bash
# Real-browser transport and media benchmarks against a temporary relay.
#
#     bench/browser/run.sh [BASE] [--smoke] [--rounds N] [--warmup N] [--timeout SECONDS]
#                          [--scenarios micro,transport,cmaf,media,racing,stats]
#
# With no --scenarios, everything runs: the in-memory microbenchmarks (micro),
# this harness's own tests, and every relay scenario. --scenarios runs only what
# it names: no harness tests, and no relay when it names only micro.
#
# Variants, each bundled from the same page sources:
#   current  this checkout, the reference
#   aa       this checkout again, so A/A spread shows the noise floor
#   copy     this checkout with one extra copy of every received stream chunk
#   base     BASE's checkout, when given
#
# --smoke checks correctness only, so it drops the aa and copy controls and
# runs each micro benchmark once.
#
# The run directory is always kept: each microbenchmark's JSON and, from the relay
# scenarios, report.json, gzipped Chrome traces, the relay log and page consoles.
# See bench/browser/README.md.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$HERE/../.." && pwd)

# shellcheck source-path=SCRIPTDIR source=../../test/lib/harness.sh
source "$WORKSPACE/test/lib/harness.sh"

RERUN="$(harness_env BENCH_PROFILE RELAY_BIN BROWSER_BIN)just bench-browser$(harness_argv "$@")"

# The arguments joined by commas.
join() {
    local IFS=,
    echo "$*"
}

ARGS=("$@")
BASE=
SMOKE=
DRIVER=()
SCENARIOS=
# The last argument only a relay scenario reads.
RELAY_ONLY=
while [[ $# -gt 0 ]]; do
    case "$1" in
        --smoke)
            SMOKE=1
            DRIVER+=(--smoke)
            shift
            ;;
        --rounds | --warmup | --scenarios | --timeout)
            if [[ $# -lt 2 || -z "${2:-}" || "$2" == -* ]]; then
                echo "error: $1 requires a value" >&2
                exit 2
            fi
            if [[ $1 == --scenarios ]]; then
                SCENARIOS="$2"
            else
                DRIVER+=("$1" "$2")
                RELAY_ONLY="$1"
            fi
            shift 2
            ;;
        -*)
            echo "unknown arg: $1" >&2
            exit 2
            ;;
        *)
            [[ -z $BASE ]] || {
                echo "error: one base revision at most" >&2
                exit 2
            }
            BASE="$1"
            RELAY_ONLY="base revision $1"
            shift
            ;;
    esac
done

# Selected before anything is built, so a typo fails at once and nothing unselected can fail the run.
# `micro` runs here; driver.ts runs the rest against the relay.
MICRO=1
SELECTED=(transport cmaf media racing stats)
if [[ -n $SCENARIOS ]]; then
    MICRO=
    SELECTED=()
    if [[ ",$SCENARIOS," == *,,* ]]; then
        echo "error: --scenarios has an empty name: $SCENARIOS" >&2
        exit 2
    fi
    IFS=, read -ra requested <<<"$SCENARIOS"
    for name in "${requested[@]}"; do
        case "$name" in
            micro) MICRO=1 ;;
            transport | cmaf | media | racing | stats) SELECTED+=("$name") ;;
            *)
                echo "error: unknown scenario: $name (expected micro, transport, cmaf, media, racing or stats)" >&2
                exit 2
                ;;
        esac
    done
    if [[ ${#SELECTED[@]} -eq 0 && -n $RELAY_ONLY ]]; then
        echo "error: $RELAY_ONLY applies only to relay scenarios; use bench/browser/micro.ts to compare microbenchmarks" >&2
        exit 2
    fi
fi

# Evidence outlives the run, under the benchmark artifact root rather than $TMPDIR.
export HARNESS_RUNS="${HARNESS_RUNS:-$WORKSPACE/target/bench/browser}"
export HARNESS_KEEP=1
PROFILE="${BENCH_PROFILE:-release}"
RELAY="${RELAY_BIN:-}"

BASE_COMMIT=
if [[ -n $BASE ]]; then
    BASE_COMMIT=$(git -C "$WORKSPACE" rev-parse --verify "$BASE^{commit}")
fi

# shellcheck source-path=SCRIPTDIR source=../lock.sh
source "$HERE/../lock.sh"
bench_lock "$0" ${ARGS[@]+"${ARGS[@]}"}

harness_begin bench-browser "$RERUN"

for tool in cargo bun git; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "error: $tool not found; run inside 'nix develop'" >&2
        exit 1
    }
done

# ── build ───────────────────────────────────────────────────────────────────
# One relay serves every variant: these benchmarks measure the browser, not the relay.
if [[ ${#SELECTED[@]} -gt 0 && -z $RELAY ]]; then
    echo "building moq-relay ($PROFILE)..."
    flag=()
    [[ "$PROFILE" == "debug" ]] || flag=(--profile "$PROFILE")
    (cd "$WORKSPACE" && cargo build --locked ${flag[@]+"${flag[@]}"} -p moq-relay)
    RELAY="${CARGO_TARGET_DIR:-$WORKSPACE/target}/$PROFILE/moq-relay"
fi

cd "$WORKSPACE"
uv run --no-project python sh/js/install.py frozen
# BROWSER_BIN overrides the Chromium provided by the root devShell.

cd "$HERE"
# The controls only calibrate timing, which smoke never reads.
micro=(--rounds 1 current="$WORKSPACE" aa="$WORKSPACE")
variants=(current="$WORKSPACE" aa="$WORKSPACE" copy="$WORKSPACE:copy")
names=current,aa,copy
if [[ -n $SMOKE ]]; then
    micro=(--smoke current="$WORKSPACE")
    variants=(current="$WORKSPACE")
    names=current
fi
# The in-memory paths share Chromium installation and artifact retention with this lane.
ran=()
if [[ -n $MICRO ]]; then
    for benchmark in frames drift ledger bandwidth replay resume-history buffered; do
        bun micro.ts --bench "$benchmark" --out "$HARNESS_RUN/$benchmark.json" "${micro[@]}"
        ran+=("$benchmark")
    done
fi
if [[ -z $SCENARIOS ]]; then
    bun test ./fixture.test.ts ./summary.test.ts ./consoles.browser.ts
fi
[[ ${#SELECTED[@]} -gt 0 ]] || exit 0

if [[ -n $BASE_COMMIT ]]; then
    # Bundled then removed at once: the run directory keeps evidence, not a checkout.
    base="$HARNESS_RUN/base"
    (
        trap 'git -C "$WORKSPACE" worktree remove --force "$base" >/dev/null 2>&1 || true' EXIT
        git -C "$WORKSPACE" worktree add --detach "$base" "$BASE_COMMIT" >/dev/null
        (cd "$base" && bun install --frozen-lockfile >/dev/null)
        bun build.ts "$HARNESS_RUN/dist" base="$base"
    )
    names="base,$names"
fi
bun build.ts "$HARNESS_RUN/dist" "${variants[@]}"

dirty=$(git -C "$WORKSPACE" status --porcelain | wc -l)
BENCH_REVISIONS=$(printf '{"current":"%s","dirty_paths":%d,"base":"%s"}' \
    "$(git -C "$WORKSPACE" rev-parse HEAD)" "$dirty" "$BASE_COMMIT")
export BENCH_REVISIONS

# ── relay ───────────────────────────────────────────────────────────────────
harness_port relay "${BENCH_PORT:-}"
url="http://127.0.0.1:${HARNESS_PORT}"
if harness_probe "$url/certificate.sha256"; then
    echo "error: something is already listening on 127.0.0.1:${HARNESS_PORT}" >&2
    exit 1
fi
harness_spawn relay "$HARNESS_RUN/relay.log" "$RELAY" "$HERE/relay.toml" \
    --listen "127.0.0.1:${HARNESS_PORT}" --web-http-listen "127.0.0.1:${HARNESS_PORT}"
if ! harness_ready "$url/certificate.sha256" 30 "$HARNESS_PID"; then
    echo "relay never became ready" >&2
    sed 's/^/  relay: /' "$HARNESS_RUN/relay.log" >&2 || true
    exit 1
fi

# ── run ─────────────────────────────────────────────────────────────────────
# Spawned so a SIGTERM reaches teardown while the shell waits, instead of after the driver.
status=0
harness_spawn driver - bun driver.ts --relay "$url" --dist "$HARNESS_RUN/dist" --out "$HARNESS_RUN" \
    --variants "$names" --scenarios "$(join "${SELECTED[@]}")" --micro "$(join ${ran[@]+"${ran[@]}"})" \
    ${DRIVER[@]+"${DRIVER[@]}"}
harness_wait "$HARNESS_PID" || status=$?
if [[ $status -ne 0 ]]; then
    echo "── relay log tail ($HARNESS_RUN/relay.log) ──" >&2
    tail -n 20 "$HARNESS_RUN/relay.log" | sed 's/^/  relay: /' >&2 || true
fi
exit $status
