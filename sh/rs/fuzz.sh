#!/usr/bin/env bash
# Coverage-guided fuzzing: sh/rs/fuzz.sh [--minimize] TARGET [ARGS...]
#
# TARGET names a shim in fuzz/fuzz_targets/<crate>/, such as moq-net's lite or
# moq-mux's fmp4; names are unique across crates, since fuzz/Cargo.toml builds them all
# as one package. ARGS pass to `cargo fuzz run`, so
# `just rs fuzz lite -- -max_total_time=300` bounds a run.
# See fuzz/Cargo.toml and the README in each rs/<crate>/fuzz/.
#
# Seeds are regenerated first so the corpus follows the code rather than a
# stale run, and libFuzzer writes what it discovers to the FIRST corpus
# directory, which is why the generated seeds are passed second and stay
# read-only.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

action=run
if [[ ${1:-} == --minimize ]]; then
    action=cmin
    shift
fi
target=${1:?usage: sh/rs/fuzz.sh [--minimize] TARGET [ARGS...]}
shift

shopt -s nullglob
shims=(fuzz/fuzz_targets/*/"$target".rs)
shopt -u nullglob
if [[ ${#shims[@]} -ne 1 ]]; then
    echo "rs: expected one fuzz target named $target, found ${#shims[@]}: ${shims[*]}" >&2
    exit 1
fi
if ! command -v cargo-fuzz >/dev/null 2>&1; then
    echo "rs: cargo-fuzz is missing: cargo install --locked cargo-fuzz" >&2
    exit 1
fi

if ! sysroot=$(rustup run nightly rustc --print sysroot 2>/dev/null); then
    if command -v nix >/dev/null; then
        # Root the toolchain so a store collection cannot delete it between runs.
        # mbx may have evicted the directory a `target` symlink points to, so create that.
        mkdir -p "$(readlink -m "${CARGO_TARGET_DIR:-$PWD/target}")"
        sysroot=$(nix build --out-link "${CARGO_TARGET_DIR:-$PWD/target}/nix-rust-nightly" --print-out-paths .#rust-nightly)
    else
        echo "rs: the nightly toolchain is missing: rustup toolchain install nightly" >&2
        exit 1
    fi
fi

corpora=("fuzz/corpus/$target")
mkdir -p "${corpora[0]}"
if [[ "$action" == run ]]; then
    crate=$(basename "$(dirname "${shims[0]}")")
    # By manifest, since a crate may also depend on its own published release (qmux, moq-auth).
    cargo run --locked -q --manifest-path rs/"$crate"/Cargo.toml --features _fuzz --example fuzz-seeds -- fuzz/seeds
    corpora+=("fuzz/seeds/$target")
fi

# fuzz/ is its own workspace, so nothing building the root one compiles libFuzzer. Its
# gitignored lockfile starts from the root's every time, so the crates under test resolve
# as every other build pins them, but not the root's release profile, whose fat LTO drops
# the sanitizer-coverage globals ASan references and whose stripping hides symbol names
# from crash reports. It builds into the root's target directory rather than a second one
# in fuzz/target. libFuzzer writes failure inputs to fuzz/artifacts/TARGET.
cp Cargo.lock fuzz/Cargo.lock
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

# Nightly by PATH rather than by `cargo +nightly`: the dev shell puts a
# Nix-provided cargo ahead of the rustup shim, so the `+` form is not
# understood, and cargo-fuzz shells out to a bare `cargo` and `rustc` anyway.
# Both have to be the nightly ones or the sanitizer flags are rejected.
export PATH="$sysroot/bin:$PATH"

# Nightly checks the trait solver's recursion depth while compiling the model.
# Fail here before an overflow becomes a hard error on stable.
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-D recursion_depth_exceeding_limit"

# cargo-fuzz's one codegen unit takes rustc 11 GB for moq-net alone, which ends a 16 GB hosted runner; 16 take 7 GB and a
# third of the time.
cargo fuzz "$action" --fuzz-dir fuzz --codegen-units 16 "$target" "${corpora[@]}" "$@"
