#!/usr/bin/env bash
# Count the deterministic benches' instructions under SwoleSim, swole's own
# simulator, as the nightly Instructions workflow does (x86-64 Linux).
#
# Usage: sh/rs/instructions.sh run|compare <base>|fingerprint [swole options], or inspect <benchmark> [<base>]
#
# `inspect` shows which functions and source lines hold one benchmark's count, or what moved it from
# <base>, built as `run` and `compare` build it.
#
# With `--benchmarks <file>`, Cargo builds only the bench targets its names live in, since each
# name starts with its target's file (`rs/<package>/benches/<target>.rs::`), so a bisect step
# builds its suspects' targets alone. With `--package <name>`, it builds only that package's
# targets, as `bench/kuic.py` counts kuic's. Either way it still selects every package and feature,
# so Cargo resolves the same features, and the targets link the same code, as a full count's.
set -euo pipefail

usage="usage: sh/rs/instructions.sh run|compare <base>|fingerprint [swole options], or inspect <benchmark> [<base>]"
command=${1:?$usage}

bench=(nix run .#swole --)

# swole's `sim` counts under SwoleSim; `run` counts this commit and `compare <base>` both sides.
shift
case "$command" in
    fingerprint) exec "${bench[@]}" fingerprint sim "$@" ;;
    help | -h | --help)
        echo "$usage"
        echo "Options are swole sim's, below:"
        exec "${bench[@]}" --help
        ;;
    run | compare | inspect) ;;
    *)
        echo "$usage" >&2
        exit 2
        ;;
esac

# mbx can compile a rebuilt crate incrementally even with CARGO_INCREMENTAL=0.
# Use plain, non-incremental Cargo for both sides of a comparison and on CI,
# where the Rust cache action installs the shim.
export MBX_DISABLE=1
export CARGO_INCREMENTAL=0

# Cargo's home differs by host, and its registry paths land in the binaries' panic locations,
# which shifts their data and so the instructions they count. Remapped, the same code builds the
# same binary on every host. Cargo ignores RUSTFLAGS when CARGO_ENCODED_RUSTFLAGS is set.
# Exported RUSTFLAGS also replaces any rustflags a Cargo config sets, so a count builds what CI's does.
if [[ -n ${CARGO_ENCODED_RUSTFLAGS+set} ]]; then
    echo "instructions.sh: set RUSTFLAGS instead of CARGO_ENCODED_RUSTFLAGS" >&2
    exit 1
fi
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=${cargo_home%/}=/cargo"

# Only single-threaded targets without real I/O, since a count holds what other threads ran beside a
# call, which swole counts five times over, and none of a syscall's kernel work. Nightly still
# times them all. A self-timed benchmark's count covers its whole call, such as kuic's client
# side beside the server work its timing keeps.
targets=(
    "kio tasks" "kio waiter"
    "moq-audio bus"
    "moq-auth jwt"
    "moq-e2ee protect"
    "moq-json allocations" "moq-json codec" "moq-json table" "moq-json window"
    "moq-mux catalog" "moq-mux containers" "moq-mux decode_clock" "moq-mux export" "moq-mux jitter"
    "moq-mux media_paths" "moq-mux parameter_sets" "moq-mux sync" "moq-mux ts_programs" "moq-mux ts_schedule" "moq-mux ts_video"
    "moq-net announce" "moq-net auth" "moq-net backing" "moq-net claims" "moq-net bandwidth" "moq-net canonical" "moq-net codec" "moq-net frame"
    "moq-net interests" "moq-net priority" "moq-net retirement" "moq-net schedule" "moq-net stats"
    "moq-net prefixes" "moq-net synced" "moq-net tail" "moq-net track" "moq-net tracks" "moq-net varint" "moq-net viewers"
    "kuic endpoint" "kuic receive" "kuic receive_bursts" "kuic sent_packets" "kuic streams" "kuic wire"
)
# The feature a package's targets need.
declare -A features=(["moq-json"]=bench ["moq-net"]=_fuzz ["kuic"]=_fuzz)

# The targets the `--benchmarks` file names, and the package `--package` names, when given.
# swole knows no `--package`, so it is taken out of the arguments passed on.
named=()
package=""
args=("$@")
set --
for ((i = 0; i < ${#args[@]}; i++)); do
    if [[ ${args[i]} == --package ]]; then
        package=${args[i + 1]:?--package takes a package}
        i=$((i + 1))
        continue
    fi
    set -- "$@" "${args[i]}"
    if [[ ${args[i]} == --benchmarks ]]; then
        file=${args[i + 1]:?--benchmarks takes a file}
        while IFS= read -r name || [[ -n $name ]]; do
            if [[ $name =~ ^[[:space:]]*rs/([^/]+)/benches/([^/]+)\.rs:: ]]; then
                named+=("${BASH_REMATCH[1]} ${BASH_REMATCH[2]}")
            fi
        done <"$file"
    fi
done

if [[ $command == inspect ]]; then
    benchmark=${1:-}
    if [[ -z $benchmark || $benchmark == -* || ${2:-} == -* ]]; then
        echo "instructions.sh: inspect takes a benchmark, then only a base commit; $usage" >&2
        exit 2
    fi
    # A whole name builds its own target alone; part of one is looked up in every target.
    if [[ $benchmark =~ ^rs/([^/]+)/benches/([^/]+)\.rs:: ]]; then
        named+=("${BASH_REMATCH[1]} ${BASH_REMATCH[2]}")
    fi
fi

packages=() benches=()
for target in "${targets[@]}"; do
    packages+=("${target% *}")
    [[ -z $package || ${target% *} == "$package" ]] || continue
    if ((${#named[@]})); then
        wanted=false
        for name in "${named[@]}"; do [[ $name == "$target" ]] && wanted=true; done
        $wanted || continue
    fi
    benches+=("${target#* }")
done
if ((${#benches[@]} == 0)); then
    echo "instructions.sh: --benchmarks, --package, or inspect names no benchmark in a target this counts" >&2
    exit 1
fi

# Cargo can treat artifacts left by the shim as fresh after MBX_DISABLE.
# Keep plain builds separate from prior instruction runs and ordinary benches.
cargo=(--locked --target-dir "${CARGO_TARGET_DIR:-target}/instructions")
features_list=()
for package in $(printf '%s\n' "${packages[@]}" | sort -u); do
    cargo+=(-p "$package")
    [[ -n ${features[$package]:-} ]] && features_list+=("$package/${features[$package]}")
done
features_arg=$(
    IFS=,
    echo "${features_list[*]}"
)
for target in $(printf '%s\n' "${benches[@]}" | sort -u); do
    cargo+=(--bench "$target")
done

base=""
if [[ $command == compare ]]; then
    base=${1:-}
    if [[ -z $base || $base == -* ]]; then
        echo "instructions.sh: compare takes a base commit first; $usage" >&2
        exit 2
    fi
elif [[ $command == inspect ]]; then
    base=${2:-}
fi
# A base before the rename to `_fuzz` names the feature `fuzz` (see bench/legacy_fuzz.py).
if [[ -n $base ]]; then
    features_arg=$(python3 "$(dirname "${BASH_SOURCE[0]}")/../../bench/legacy_fuzz.py" "$base" "$features_arg")
fi
if [[ $command == inspect ]]; then
    exec "${bench[@]}" inspect "$@" -- "${cargo[@]}" --features "$features_arg"
fi
exec "${bench[@]}" sim "$@" -- "${cargo[@]}" --features "$features_arg"
