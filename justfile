#!/usr/bin/env just --justfile
# Using Just: https://github.com/casey/just?tab=readme-ov-file#installation
#
# Every recipe is a menu entry: one line that runs a tool, or a script under
# sh/. Logic belongs in the script.

set unstable

# Shared menus. The demo and published-package smoke suites also run standalone.
mod js
mod rs
mod sdk
mod test
mod infra
mod gh '.github'

# Run the demo by default.
default:
    just demo

# Alias for `just demo`.
dev:
    just demo

# Start the web demo or a named demo recipe.
[positional-arguments]
demo *args:
    just --justfile demo/justfile "$@"

# Time the Cargo bench targets with swole, alone or paired with a commit: every target
# without Cargo arguments, or those they select, such as
# `just bench origin/main -- -p moq-net --features _fuzz --bench varint`.
[positional-arguments]
bench *args:
    bench/swole.sh "$@"

# Compare congestion control across QUIC stacks on a deterministic bufferbloat simulator and
# rewrite the scorecard in bench/cc-sim/README.md. On demand only: nothing in CI runs it.
bench-cc:
    cargo run --release --locked --manifest-path bench/cc-sim/Cargo.toml -- --readme bench/cc-sim/README.md

# Run the relay workloads, or compare them with a commit in paired rounds.
# TRANSPORTS picks what chat and fanout dial. Example: `just bench-relay origin/main ws`.
bench-relay $BASE="" $TRANSPORTS="quic ws wss tcp tls":
    BENCH_TRANSPORTS="$TRANSPORTS" bench/run.sh "$BASE"

# Measure a kuic change's instruction counts against its merge-base (`just bench-kuic count`,
# as rs/kuic/AGENTS.md asks), or run the code-size and hardware pass (`just bench-kuic compare
# --hardware --base <rev>` for nightly/pre-release runs; see bench/README.md's kuic section).
[positional-arguments]
bench-kuic *args:
    python3 bench/kuic.py "$@"

[positional-arguments]
kuic-landing *args:
    python3 bench/kuic_landing.py "$@"

# Compare admitted suites across checkouts and worker counts; see bench/README.md.
[positional-arguments]
bench-local *args:
    python3 bench/local.py "$@"

# Measure audio group sizes across relay publisher/subscriber and fanout shapes.
bench-audio:
    bench/run.sh --audio

# Compare one multi-threaded Tokio runtime with independent Tokio/epoll and
# io_uring workers; WORKERS defaults to every logical CPU.
# Example: `just bench-runtime 5 16`.
bench-runtime $ROUNDS="3" $WORKERS="":
    BENCH_RUNTIME_ROUNDS="$ROUNDS" BENCH_RUNTIME_WORKERS="$WORKERS" bench/run.sh --runtime

# Sweep the relay's QUIC shard count against room and fanout connection counts;
# 0 shards is the shared runtime. Example: `just bench-shard "0 1 8" "64 512"`.
bench-shard $SHARDS="0 1 4 16" $CONNECTIONS="16 64 256":
    BENCH_SHARD_COUNTS="$SHARDS" BENCH_SHARD_CONNECTIONS="$CONNECTIONS" bench/run.sh --shard

# Profile the relay at each worker count: std mutex waits by stack (lock), CPU
# stacks (cpu), hardware instructions and fixed-period stacks (instructions), or
# jemalloc heap and churn (heap), over one transport (quic, ws, wss, tcp, or tls).
# Example: `just bench-profile "cpu heap" fanout-heavy 4`, or `just bench-profile cpu chat 4 tokio-workers "" ws`.
# The `idle` workload reports relay memory per idle connection: `just bench-profile heap idle 4`.
bench-profile $MODES $WORKLOAD="fanout" $WORKERS="1 4 16" $RUNTIME="tokio-workers" $BASE="" $TRANSPORT="quic":
    BENCH_PROFILE_MODES="$MODES" BENCH_PROFILE_WORKLOAD="$WORKLOAD" BENCH_PROFILE_WORKERS="$WORKERS" BENCH_PROFILE_RUNTIME="$RUNTIME" BENCH_BASE="$BASE" BENCH_PROFILE_TRANSPORT="$TRANSPORT" bench/run.sh --profile

# Count the chat fan-out's instructions per delivered group on one thread, through the model
# alone and through a relay over the in-memory transport, for each revision in BASE and the
# current tree. The counts don't move with host load: see the Fan-out section of bench/README.md.
bench-fanout $BASE="" $SCENARIOS="model session" $SUBSCRIBERS="1 64 512":
    BENCH_BASE="$BASE" BENCH_FANOUT_SCENARIOS="$SCENARIOS" BENCH_FANOUT_SUBSCRIBERS="$SUBSCRIBERS" bench/run.sh --fanout

# Real-browser transport, CMAF, and publish/watch costs, optionally against a base:
# `just bench-browser origin/main`. `--smoke` is the bounded correctness lane.
[positional-arguments]
bench-browser *args:
    bench/browser/run.sh "$@"

# Install repo-wide tooling. Per-language deps install on first check.
install:
    uv run --no-project python sh/js/install.py update
    cargo install --locked cargo-semver-checks release-plz
    cargo install --locked vango --git https://github.com/kixel-ai/rust2 --rev "$(uv run --no-project python -c 'import json; print(json.load(open("flake.lock"))["nodes"]["rust2"]["locked"]["rev"])')"

# Lints, compiles, and tests only the packages the branch changed plus
# everything depending on them; `check --all` is the unscoped suite. BASE
# defaults to the PR base, then a main/release upstream, then origin/main.
# Rust's test build doubles as the clippy gate, with a targeted default-media
# lint for cfgs hidden by the device features (see sh/rs/select.sh).

# Lint, compile, and test what the branch changed since BASE, plus its dependents.
# A Rust phase that already passed here on the same inputs is skipped; CHECK_RERUN=1 runs it.
check $BASE="":
    sh/dispatch.sh check "$BASE"

# The landing worker runs this gate in one job. The test build also enforces
# clippy; a separate lint covers media tests with default features. The
# feature matrix and optimized bindings run
# nightly. Missing tools fail under CI_STRICT. The host
# land gate also sets CHECK_FAIL_FAST=1, so a failing batch stops at its first
# failed module.

# Run the landing worker's Linux gate over the branch diff against BASE.
# Local runs skip unchanged Rust phases on matching CI_STRICT; CHECK_RERUN=1 forces a rerun.
ci $BASE="":
    CI_STRICT=1 NEXTEST_PROFILE=ci sh/dispatch.sh ci "$BASE"

# Run the queue's Linux gate over every package: `just gate [MODULE|-MODULE]...`
# runs only the named modules, or skips each `-` one (see CHECK_MODULES).
gate *modules:
    CHECK_MODULES={{ quote(modules) }} just ci --all

# Diff every published API against its last release: `just api-diff [--deny] [--changed=BASE] [rust|js|ffi|floors]...`.
# `floors` treats a raised minimum Python, Rust, or JS engine as a break.
# `--deny` fails on any break, as backports into `release` must; `--changed=BASE` diffs only what the diff since BASE can change.
[positional-arguments]
api-diff *args:
    sh/api-diff/run.sh "$@"

# Report what CI selects before installing the dev shell or build caches.
ci-select $BASE="":
    sh/dispatch.sh ci "$BASE" --query

# Check every supported source file, or --files=LIST's; exclusions live in biome.jsonc.
biome *args:
    uv run --no-project python sh/js/install.py frozen
    bun js/common/no-double-cast.ts
    sh/js/biome.sh {{ args }}

# Apply Biome's fixes; installs without a frozen lockfile, like the other fixers.
biome-fix *args:
    uv run --no-project python sh/js/install.py update
    sh/js/biome.sh --write {{ args }}

# Auto-fix lint and formatting for what the branch changed since BASE.
fix $BASE="":
    sh/dispatch.sh fix "$BASE"

# Build .oss-scanner/ with Anthropic's OSS Scanner tools/check: `just oss-scanner [REF] [REPO]`. REF must be pushed.
[positional-arguments]
oss-scanner *args:
    sh/oss-scanner.sh "$@"

# Check versions; `just version 0.22.0` sets every eligible package's minor at a cut, and
# `just version --group kuic 0.2.0` a Rust version group's.
[positional-arguments]
version *args:
    python3 sh/version.py "$@"

# Print the crate bumps release-plz proposes for a commit, run in a throwaway clone:
# `just release-audit [REV] [-- RELEASE_PLZ_OPTIONS]`.
[positional-arguments]
release-audit *args:
    python3 sh/release-audit.py "$@"

# Delete this checkout's build artifacts and caches; `all` includes agent worktrees.
clean SCOPE="here":
    sh/clean.sh {{ SCOPE }}

[no-cd]
[positional-arguments]
c action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} sdk c-"$action" "$@"

[no-cd]
[positional-arguments]
cpp action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} sdk cpp-"$action" "$@"

[no-cd]
[positional-arguments]
go action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} sdk go-"$action" "$@"

[no-cd]
[positional-arguments]
kt action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} sdk kt-"$action" "$@"

[no-cd]
[positional-arguments]
py action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} sdk py-"$action" "$@"

[no-cd]
[positional-arguments]
swift action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} sdk swift-"$action" "$@"

[no-cd]
[positional-arguments]
boy action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} demo boy-"$action" "$@"

[no-cd]
[positional-arguments]
carla action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} demo carla-"$action" "$@"

[no-cd]
[positional-arguments]
pub action="init" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} demo pub-"$action" "$@"

[no-cd]
[positional-arguments]
relay action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} demo relay-"$action" "$@"

[no-cd]
[positional-arguments]
relay-free *args:
    just --justfile {{ quote(justfile()) }} demo relay-free "$@"

[no-cd]
[positional-arguments]
web action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} demo web-"$action" "$@"

[no-cd]
[positional-arguments]
drafts action="default" *args:
    action="$1"; shift; just --justfile {{ quote(justfile()) }} drafts-"$action" "$@"

# List the draft names (the argument to `build` / `publish`).
[working-directory("drafts")]
drafts-default:
    @ls draft-*.md | sed 's/\.md$//'

# Render one draft to <name>.txt and <name>.html (local editor's copy, gitignored).
[working-directory("drafts")]
drafts-build name:
    ../sh/drafts/build.sh {{ name }}

# Render every draft.
[working-directory("drafts")]
drafts-all:
    ../sh/drafts/build.sh

# Validate that every draft parses and that its generated XML passes validation.
[working-directory("drafts")]
drafts-check:
    ../sh/drafts/check.sh

# `just drafts publish draft-lcurley-moq-lite 05 you@example.com`.
[working-directory("drafts")]
drafts-publish name version email:
    ../sh/drafts/publish.sh {{ name }} {{ version }} {{ email }}
