#!/usr/bin/env bash
# kuic, built from this checkout, through the pinned QUIC Interop Runner
# against the peers in cases.toml, as server and as client. Fails on any cell
# whose result differs from what cases.toml expects.
#
#   run.sh [--peers quic-go,ngtcp2] [--cases handshake,transfer] [--roles server,client]
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi

DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../.." && pwd)
# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$DIR/../lib/harness.sh"

# `--peers kuic` is the self pair, off by default.
peers=$(python3 -I "$DIR/matrix.py" peers)
cases=""
roles="server,client"
argv=("$@")
while [[ $# -gt 0 ]]; do
    case "$1" in
        --peers)
            peers="$2"
            shift 2
            ;;
        --cases)
            cases="$2"
            shift 2
            ;;
        --roles)
            roles="$2"
            shift 2
            ;;
        *)
            echo "usage: run.sh [--peers A,B] [--cases A,B] [--roles server,client]" >&2
            exit 2
            ;;
    esac
done
for role in ${roles//,/ }; do
    [[ "$role" == server || "$role" == client ]] || {
        echo "unknown role: $role" >&2
        exit 2
    }
done

# The self pair runs in the server pass only.
others=$(tr , '\n' <<<"$peers" | grep -vx kuic | paste -sd , || true)
passes=()
for role in ${roles//,/ }; do
    if [[ "$role" == server || -n "$others" ]]; then
        passes+=("$role")
    fi
done
if [[ ${#passes[@]} -eq 0 ]]; then
    echo "nothing to run: the self pair runs as server only, so --roles client needs another peer" >&2
    exit 2
fi

# The runner names its containers and networks, so one Docker daemon runs one matrix at a
# time. The lock sits in /tmp whatever TMPDIR says, since every run shares the daemon.
exec {lock}>"/tmp/kuic-interop-$(id -u).lock"
if ! flock -n "$lock"; then
    echo "waiting for another quic-interop run on this host" >&2
    flock "$lock"
fi

system=$(nix eval --impure --raw --expr builtins.currentSystem)
tools=$(nix build --cores 4 --no-link --print-out-paths "$WORKSPACE#legacyPackages.$system.quic-interop")
commit=$(python3 -I -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["runner"]["commit"])' "$DIR/cases.toml")

# Cargo names the binary it built, wherever its target directory resolves.
binary=$(cargo build --locked --release -p moq-tokio --example quic-interop \
    --manifest-path "$WORKSPACE/Cargo.toml" --message-format=json-render-diagnostics |
    python3 -I -c '
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("reason") == "compiler-artifact" and message["target"]["name"] == "quic-interop":
        print(message["executable"])
')
[[ -x "$binary" ]] || {
    echo "cargo built no quic-interop example" >&2
    exit 1
}

harness_begin quic-interop "just test quic-interop$(harness_argv "${argv[@]}")"

# The image carries the binary and the exact loader and libraries it links, at the
# store paths it names, since the endpoint's Ubuntu cannot run a newer glibc's build.
context="$HARNESS_RUN/image"
harness_stage image/bin/quic-interop "$binary"
cp "$DIR/Dockerfile" "$DIR/run_endpoint.sh" "$context/"
mkdir -p "$context/nix"
while read -r lib; do
    mkdir -p "$context$(dirname "$lib")"
    cp -L "$lib" "$context$lib"
done < <(ldd "$binary" | grep -o '/nix/store/[^ ]*')
image=localhost/kuic-interop:latest
docker build --quiet --tag "$image" "$context" >"$HARNESS_RUN/image.log"

runner="$HARNESS_RUN/runner"
git init --quiet "$runner"
# This public fork carries the pinned commit while quic-interop's repository is unavailable.
git -C "$runner" fetch --quiet --depth 1 https://github.com/pylaterreur/quic-interop-runner.git "$commit"
git -C "$runner" checkout --quiet FETCH_HEAD
podman=()
if docker --version | grep -qi podman; then
    podman=(--podman)
fi
python3 -I "$DIR/matrix.py" prepare "$runner" "$image" ${podman[@]+"${podman[@]}"}

# A cancelled run leaves the containers and networks of the cell in progress, since run.py
# dies before stopping them. Compose names the project after the runner's directory, and the
# lock means no other run on this daemon holds it; `down` by name needs no compose file.
# shellcheck disable=SC2329 # called by the traps below
stop_runner() {
    harness_reap_all
    (cd "$HARNESS_RUN" && PATH="$tools/bin:$PATH" docker compose -p "$(basename "$runner")" down --timeout 0) >/dev/null 2>&1 || true
}
trap 'stop_runner; harness_finish 130; exit 130' INT
trap 'stop_runner; harness_finish 143; exit 143' TERM

# The dev shell limits uv to its own Python, which is newer than 3.12.
UV_PYTHON_PREFERENCE=managed uv venv --quiet --python 3.12 "$HARNESS_RUN/venv"
uv pip install --quiet --python "$HARNESS_RUN/venv" -r "$DIR/requirements.txt"
# A .pth line loads the fix: a sitecustomize would lose to the one Ubuntu's Python ships.
purelib=$("$HARNESS_RUN/venv/bin/python" -c 'import sysconfig; print(sysconfig.get_path("purelib"))')
cp "$DIR/reap_status.py" "$purelib/"
echo "import reap_status" >"$purelib/reap_status.pth"

# run_runner ROLE ARGS...: the runner's run.py in its own directory. The runner calls a
# client that fails every server unsupported unless told not to (-m), which would hide a
# kuic regression that breaks against every peer.
# shellcheck disable=SC2329 # called by harness_spawn
run_runner() {
    local role="$1"
    shift
    cd "$runner" && exec env -u PYTHONPATH PATH="$tools/bin:$PATH" "$HARNESS_RUN/venv/bin/python" run.py \
        "$@" -n "kuic${others:+,$others}" -l "$HARNESS_RUN/logs/$role" -j "$HARNESS_RUN/$role.json" -m
}

tests=()
[[ -z "$cases" ]] || tests=(-t "$cases")
results=()
status=0
for role in "${passes[@]}"; do
    if [[ "$role" == server ]]; then
        pair=(-s kuic -c "$peers")
    else
        pair=(-s "$others" -c kuic)
    fi
    echo "kuic as $role: run.py ${pair[*]}"
    # Spawned, not run in the foreground, so a signal interrupts the wait instead of
    # waiting out the matrix.
    harness_spawn "run.py as $role" - run_runner "$role" "${pair[@]}" ${tests[@]+"${tests[@]}"}
    harness_wait "$HARNESS_PID" || true
    if [[ ! -s "$HARNESS_RUN/$role.json" ]]; then
        echo "the runner wrote no results for kuic as $role" >&2
        status=1
        continue
    fi
    results+=("$HARNESS_RUN/$role.json")
done
if [[ ${#results[@]} -gt 0 ]]; then
    python3 -I "$DIR/matrix.py" check "${results[@]}" || status=1
fi
exit "$status"
