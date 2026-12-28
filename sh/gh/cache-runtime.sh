#!/usr/bin/env bash
# Build the four runtime packages that Smoke and deploys pin.
# The caller decides whether the resulting store paths are published.
set -euo pipefail

output=${CACHE_RUNTIME_OUTPUT_DIR:-${RUNNER_TEMP:-.tmp}/cache-runtime}
mkdir -p "$output"
rm -f "$output"/result "$output"/result-[0-9]* "$output"/roots

nix_options=()
mbx_enabled=false
if command -v mbx >/dev/null 2>&1 && [[ -n "${MBX_CACHE_DIR:-}" && -d "$MBX_CACHE_DIR" ]]; then
    # Pull the reviewed task manifest before Nix enters its sandbox. The cache
    # itself is mounted into the Nix build below.
    if mbx prefetch build --release; then
        mbx_enabled=true
        nix_options+=(--option extra-sandbox-paths "/nix-mbx/cache=$MBX_CACHE_DIR /nix-mbx/bin=$(readlink -f "$(command -v mbx)")")
    else
        echo "warning: mbx prefetch failed, building without mbx" >&2
    fi
fi

# Nix's sandbox has no network, so an mbx invocation inside a derivation can
# only use the local store. Warm that store on the trusted runner first, using
# the exact filtered source and pinned toolchain that each Nix package exposes.
# The following Nix build consumes that local store inside its offline sandbox.
if [[ "$mbx_enabled" == true ]]; then
    runtime_packages=(
        "moq-relay|moq-relay|jemalloc"
        "moq|moq-cli|jemalloc"
        "moq-boy|moq-boy|jemalloc,openh264"
        "moq-shaper|moq-shaper|"
    )
    mbx_sources="$(cd "${RUNNER_TEMP:-.tmp}" && pwd)/moq-mbx-sources"
    rm -rf "$mbx_sources"
    mkdir -p "$mbx_sources"

    warm_mbx_package() {
        local flake_package=$1
        local cargo_package=$2
        local features=$3
        local source vendor work
        source=$(nix build --no-link --print-out-paths ".#$flake_package.src")
        vendor=$(nix build --no-link --print-out-paths ".#$flake_package.cargoDeps")
        work="$mbx_sources/$flake_package"
        mkdir -p "$work"
        cp -aL "$source"/. "$work"/
        chmod -R u+w "$work"
        mkdir -p "$work/.cargo-home/registry/src/index.crates.io-1949cf8c6b5b557f"
        cp -aL "$vendor"/. "$work/.cargo-home/registry/src/index.crates.io-1949cf8c6b5b557f/"
        chmod -R u+w "$work/.cargo-home"
        rm -rf "$work/.cargo-home/registry/src/index.crates.io-1949cf8c6b5b557f/.cargo"
        rm -f "$work/.cargo-home/registry/src/index.crates.io-1949cf8c6b5b557f/Cargo.lock"
        mkdir -p "$work/.cargo"
        cp "$vendor/.cargo/config.toml" "$work/.cargo/config.toml"
        sed -i "s|directory = \"cargo-vendor-dir\"|directory = \"$work/.cargo-home/registry/src/index.crates.io-1949cf8c6b5b557f\"|" "$work/.cargo/config.toml"

        local args=(build --release --offline --package "$cargo_package")
        [[ -z "$features" ]] || args+=(--features "$features")
        echo "==> mbx warm $flake_package ($cargo_package${features:+, $features})"
        (
            export CARGO_HOME="$work/.cargo-home"
            export CARGO_TARGET_DIR="$work/target"
            export MBX_TARGET_ROOT="$work/target"
            export MBX_OUT_DIR_ROOT="$work/out"
            export MBX_INCREMENTAL_ROOT="$work/incremental"
            export MBX_SHIMS_DIR="$work/shims"
            export MBX_SHARE_WORKSPACE_ROOT=true
            export MBX_SHARE_OUT_DIR=true
            export MBX_SHARED_INCREMENTAL=false
            export MBX_GC_AUTO=false
            export MBX_SCHED_DISABLE=1
            export MBX_TARGET_LANES=false
            export RUSTFLAGS="-C force-frame-pointers=yes"
            # shellcheck disable=SC2016 # The nested shell must expand its own runtime variables.
            nix develop --command bash -c '
            target=$(rustc -vV | sed -n "s/^host: //p")
            target_env=$(printf "%s" "$target" | tr "[:lower:]-" "[:upper:]_")
            : "${NIX_CC:?nix develop did not provide NIX_CC}"
            export "CARGO_TARGET_${target_env}_LINKER=$NIX_CC/bin/cc"
            cd "$1"
            shift
            exec mbx "$@"
          ' -- "$work" "${args[@]}"
        )
    }

    for package in "${runtime_packages[@]}"; do
        IFS='|' read -r flake_package cargo_package features <<<"$package"
        warm_mbx_package "$flake_package" "$cargo_package" "$features"
    done
    # Nix runs the final build as nixbld, so make every warmed cache entry
    # readable and every directory traversable regardless of the runner umask.
    chmod -R a+rwX "$MBX_CACHE_DIR"
fi

nix build "${nix_options[@]}" .#moq-relay .#moq .#moq-boy .#moq-shaper \
    --print-build-logs --out-link "$output/result"

find "$output" -maxdepth 1 -type l -name 'result*' -print0 |
    xargs -0 -r readlink -f | sort -u >"$output/roots"
test "$(wc -l <"$output/roots")" -eq 4
