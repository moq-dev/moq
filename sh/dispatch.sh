#!/usr/bin/env bash
# Run `just check`, `just fix`, or `just ci` over one resolved branch diff.
# check and ci run CHECK_JOBS lanes of modules at once (default 3); 1 runs
# them in order and streams their output. CHECK_MODULES limits the selection to
# the modules it names, or skips those named with a leading `-`, so a gate too
# large for one job splits across several.
# CHECK_FAIL_FAST=1 stops every lane at the first failed module, for the land
# gate, which ejects a failing batch either way and gains nothing from the rest.
# CHECK_PARALLEL_RUST=1 gives each Rust module that builds in a Cargo target
# directory of its own a lane of its own (see parallel=). Concurrent Cargo builds
# oversubscribe fewer cores, so it defaults on, with 6 lanes, only from the 64
# the merge queue's runner has (queue-build.yml). Empty turns it off.
# CHECK_TIMES=FILE also writes each phase's wall seconds, CPU milliseconds, and
# label there, one per line, ending with the whole run's.
# `--query` prints the selection before CI installs its toolchain and caches.
# A local run skips a `memo` module's phase that last passed in this worktree
# on the same inputs, and in the dev shell runs the modules quest.toml declares
# as its tasks, which skip one that passed on this host on the same inputs;
# CHECK_RERUN=1 runs them anyway. GitHub Actions never skips one.
set -euo pipefail

# The environment as the caller passed it, for the memo below. Taken first: the
# dev shell exports names such as `name` and `phases` that this script reuses.
inherited=$(export -p)

usage="usage: sh/dispatch.sh check|fix|ci [BASE|--all] [--query]"
action=${1:?$usage}
base=${2:-}
query=${3:-}
if [[ $# -gt 3 || (-n "$query" && "$query" != --query) ]]; then
    echo "$usage" >&2
    exit 2
fi
case "$action" in
    check | fix | ci) ;;
    *)
        echo "$usage" >&2
        exit 2
        ;;
esac

# A host toolchain fails deep in a build instead: its gcc keeps the
# _FORTIFY_SOURCE the dev shell disables, which breaks jemalloc's -Werror
# configure probes. Only this flake's default dev shell sets IN_MOQ_DEV_SHELL,
# since a narrow one lacks other modules' tools. Windows has no Nix, so it
# always runs on the host.
if [[ -z "$query" && -z "${IN_MOQ_DEV_SHELL:-}" && -z "${ALLOW_HOST_TOOLCHAIN:-}" && "$OSTYPE" != msys && "$OSTYPE" != cygwin ]]; then
    echo "error: run inside the Nix dev shell ('nix develop' or direnv) so tools match CI" >&2
    echo "       or set ALLOW_HOST_TOOLCHAIN=1 to use the host toolchain anyway" >&2
    exit 1
fi

cd "$(git rev-parse --show-toplevel)"

# The run's own output goes through tee, never echo or cat: stdout and stderr
# may be a non-blocking pipe, such as one SSH or a child set up, where a reader
# that falls behind fails their writes and with them the run. GNU tee waits for
# the reader instead.
say() {
    tee <<<"$1"
}

changed=$(mktemp)
selecting=$(mktemp)
js_changed=$(mktemp)
tooling_changed=$(mktemp)
trap 'rm -f "$changed" "$selecting" "$js_changed" "$tooling_changed"' EXIT

all=
if [[ "$base" == --all ]]; then
    all=1
else
    # Resolved once, so sh/rs/select.sh and quest test (see task) diff from the
    # same commit, a stacked PR's base included.
    base=$(sh/changed.sh --base "$base")
    CHANGED_BASE=$(sh/changed.sh --merge-base "$base")
    export CHANGED_BASE
    sh/changed.sh "$CHANGED_BASE" >"$changed"

    # These files hold the map and the recipes that call it, and match no
    # module, so a change to them would otherwise validate none of it.
    if grep -qE '^(justfile|sh/(dispatch|changed)\.sh|sh/local\.(sh|ts))$' "$changed"; then
        say "$action: root orchestration changed; running everything." >&2
        all=1
    fi
fi

if (($(getconf _NPROCESSORS_ONLN) >= 64)); then
    CHECK_JOBS=${CHECK_JOBS:-6}
    CHECK_PARALLEL_RUST=${CHECK_PARALLEL_RUST-1}
fi

# The impact map: each module registers once, in the order its lane starts, so
# the slowest come first. A module is in scope when a changed path matches its
# pattern; an empty pattern is a repository-wide lint that runs on every diff.
# After the pattern:
#   tools='...'     The commands it needs. A module missing one is skipped
#                   locally, so an incomplete toolchain checks less; under
#                   CI_STRICT (CI) it is an error, up front, because there a skip
#                   is indistinguishable from a pass.
#   compiles='...'  The actions (check, fix) whose run compiles Rust through
#                   Cargo, so CI restores the Rust build cache only when one is
#                   selected.
#   lane=NAME       Modules that share mutable state run in one lane, in module
#                   order; every other module is a lane of its own, and lanes
#                   run concurrently.
#   parallel=NAME   Its lane instead under CHECK_PARALLEL_RUST=1. Modules that
#                   build in one Cargo target directory must share a lane.
#   alone           Its lane runs with no other lane beside it, so it waits for
#                   the rest.
#   fix             `just fix` runs it too; check and ci run every module.
#   strict          Runs only under CI_STRICT (just ci / merge queue), unless
#                   named explicitly in CHECK_MODULES; still selected by --query.
#   flake='...'     The flake.lock root inputs it reads that few modules do,
#                   which select it, and only the modules naming them, when a
#                   flake.lock change moves only such inputs.
#   memo            A local check or ci skips a phase of it that passed before
#                   in this worktree when no file in the working tree, nor the
#                   diff, its tools, or the environment, changed since (see
#                   memo_key). It is for modules that cost minutes even on a
#                   rerun: Rust's tests, its builds once mbx evicts an idle
#                   worktree's target directory.
#   full='...'      A lint that reads one file at a time checks only the
#                   changed files its pattern matches, unless a path matching
#                   this pattern changed, such as its config, its runner, or the
#                   flake.lock pinning its version, which can move every file's
#                   verdict, and selects the module too. --all and modules
#                   without it check every file.
declare -A scope=() tools=() compiles=([check]="" [fix]="") lane=() alone=() strict=() memo=() full=() flake=()
checks=()
fixes=()
module() {
    local name=$1 option each solo=
    scope[$name]=$2
    tools[$name]=
    checks+=("$name")
    shift 2
    for option; do
        case "$option" in
            tools=*) tools[$name]=${option#tools=} ;;
            compiles=*) for each in ${option#compiles=}; do compiles[$each]+=" $name"; done ;;
            lane=*) lane[$name]=${option#lane=} ;;
            parallel=*) [[ -z "${CHECK_PARALLEL_RUST:-}" ]] || lane[$name]=${option#parallel=} ;;
            alone) solo=1 ;;
            fix) fixes+=("$name") ;;
            strict) strict[$name]=1 ;;
            memo) memo[$name]=1 ;;
            flake=*) flake[$name]=${option#flake=} ;;
            full=*) full[$name]=${option#full=} ;;
            *)
                echo "error: module $name has an unknown option '$option'" >&2
                exit 2
                ;;
        esac
    done
    [[ -z "$solo" ]] || alone[${lane[$name]:-$name}]=1
    # A change that makes a lint check every file selects it too.
    [[ -z "${scope[$name]}" || ! -v "full[$name]" ]] || scope[$name]="(${scope[$name]})|(${full[$name]})"
}

# maturin bundles rs/moq-ffi into the moq-ffi wheel, and the other bindings
# generate from it, built by the `cargo build-ffi` alias in .cargo/config.toml.
# Each binding's check also compiles its doc samples, and py, go, and cpp build
# or type-check their interop client. Python, Kotlin, and Swift
# render through the rs/uniffi-bindgen generator fork. kt, swift, go, and cpp
# each build moq-ffi's cdylib with the same features and profile
# before reading target/debug/libmoq_ffi.so. Cargo runs one build at a time per
# target directory and leaves a fresh output untouched, so the first of those
# lanes builds it while the rest wait in Cargo, and none rewrites it while
# another reads it. py takes target/ffi-testing for its testing,openh264
# build, and carla runs its tools outside py's venv.
module py '^(sdk/|py/|test/interop/clients/python/|sh/py/|pyproject\.toml$|uv\.lock$|rs/moq-ffi/|rs/uniffi-bindgen/|doc/lib/py/|doc/lib/samples\.sh$)' \
    tools='uv' compiles=check
# sh/rs/select.sh widens to the whole workspace for inputs every crate shares.
# moq-cli builds the Rust interop clients as examples from outside its
# crate; sh/rs/select.test.py fails when a target's directory is missing.
# libmoq's lint compiles the C doc samples. The files Rust reads outside rs/,
# which sh/rs/reads.sh lists and select.test.py holds this scope to, come
# last: the relay's configs, unit, and NixOS module, the pages their
# specs are checked against, the scripts the tests run, and the vectors the
# tests share with JS and the docs.
module rs '^(vectors/|\.cargo/|fuzz/|doc/lib/c/|doc/lib/samples\.sh$|sh/local\.(sh|ts)$|rs/|test/interop/clients/rust/|sh/rs/|Cargo\.(toml|lock)$|clippy\.toml$|rust-toolchain\.toml$|\.config/(nextest|hakari)\.toml$|nix/modules/moq-relay\.nix$|(demo/relay|packaging|test)/.*\.toml$|doc/bin/(cli|relay/(config|http))\.md$|packaging/moq-relay/moq-relay\.service$|test/interop/[^/]*\.ts$|test/(audio-properties|datagram-tracks/client|max-age/client|receive-credit/sender|relay-fill/relay|stream-limits/client)\.ts$|doc/concept/audio-jitter/.*\.json$)' \
    tools='cargo jq cc python3' compiles='check fix' lane=rust fix memo
# Compile the Rust guide and README fences against the local crates, sharing Cargo's target.
# A crate change can break a fence too, but selecting every rs/ diff cost the
# queue a minute each; Weekly release's `just gate` catches that drift.
module rs_snippets '^(doc/.*\.md$|rs/.*/README\.md$|doc/lib/snippets/|Cargo\.toml$|\.cargo/|rust-toolchain\.toml$)' \
    tools='cargo python3' compiles=check lane=rust memo
# Clippy for macOS and Windows over the crates in rs's selection that name a
# platform (sh/rs/select.sh), so a platform-gated error
# fails in `just ci` and the merge queue rather than in the nightly native
# lanes. Local `just check` skips it (strict); `just ci` (CI_STRICT) runs it,
# after rs unless CHECK_PARALLEL_RUST gives it a lane of its own. The flake pins
# its toolchain and the zig that compiles its build scripts' C, so a change
# there lints every such crate (see sh/rs/select.sh). Nightly's Features
# lints the browser crates for WASI (`just rs wasm`).
module rs_cross "${scope[rs]%)}|flake\.(nix|lock)$)" \
    tools='cargo jq nix zig python3' compiles=check lane=rust parallel=rs_cross strict memo
# The Send-depth proofs of the selected crates that spawn or nest deep futures,
# on the nightly compiler the flake pins (see sh/rs/send-depth.sh).
module rs_send_depth "${scope[rs]%)}|flake\.(nix|lock)$)" \
    tools='cargo jq nix python3' compiles=check lane=rust parallel=rs_send_depth strict memo
# scope.py selects the published surfaces, including non-Rust ones. Never
# memoize this verdict: a new release can move the baseline under the same diff.
module api_diff '' tools='bun cargo jq python3' compiles=check lane=rust parallel=api_diff strict
# Standalone manifests can live outside the Rust workspace selection.
module standalone_locks '((^|/)Cargo\.(toml|lock)|^sh/rs/standalone-locks\.py)$' tools='cargo python3' fix
# rs/Cargo.nix records each crate's dependencies, features, and targets,
# read from the manifests, the lockfile, and the files cargo discovers targets
# from. The pinned crate2nix comes from flake.lock.
module cargo_nix '((^|/)(Cargo\.(toml|lock)|build\.rs)$|^rs/.*/src/(lib\.rs|main\.rs|bin/)|^rs/(Cargo\.nix|crate-hashes\.json)$|^sh/rs/cargo-nix\.sh$|^flake\.lock$)' \
    tools='nix nixfmt cargo' fix
# The C package links libmoq's native-libs lists, and the C++ package's FFI
# pin. Both packages format with sh/clang-format.sh and root .clang-format.
module c '^(sdk/|\.cargo/config\.toml$|c/|sh/c/|sh/clang-format\.sh$|\.clang-format$|rs/moq-ffi/|rs/libmoq/native-libs/|cpp/moq/FFI_VERSION$|cpp/moq/cmake/moq-ffi\.cmake$)' \
    tools='cargo cmake cc c++ pkg-config uniffi-bindgen-cpp clang-format' compiles=check fix
# The package links libmoq's native-libs lists, and compiles its doc samples.
module cpp '^(sdk/|\.cargo/config\.toml$|cpp/moq/|test/interop/clients/cpp/|sh/cpp/|sh/clang-format\.sh$|\.clang-format$|rs/moq-ffi/|rs/libmoq/native-libs/|doc/lib/cpp/|doc/lib/samples\.sh$)' \
    tools='cargo cmake c++ uniffi-bindgen-cpp clang-format' compiles=check lane=cpp fix
# Dependency setup uses sh/js/install.py (locked) across every entry point,
# and fix already sets limit=1, so read-only JS/Bun checks run in parallel.
# Biome lints every file type below; it also reads Markdown, but with its
# formatter off (biome.jsonc) finds nothing there, so a doc diff skips it. YAML
# stays for its parse errors. Its type-aware rules (noFloatingPromises,
# useExhaustiveSwitchCases) and noImportCycles read across files, so a change
# to a script, a GritQL rule, or what resolves imports checks the whole
# repository, while data and docs check alone. It registers before js so that
# fix runs it first, since Biome can fix sources that the package build
# rejects, such as a type-only export. `just biome` also holds js/common/*.allow, the
# shrinking lint lists, so editing one selects it without widening Biome's own run.
module biome '\.([mc]?[jt]sx?|vue|svelte|astro|grit|jsonc?|css|html|graphql|gql|ya?ml)$|(^|/)\.gitignore$|^sh/js/biome\.sh$|^js/common/[^/]*\.allow$' \
    tools='bun uv' fix \
    full='\.([mc]?[jt]sx?|vue|svelte|astro|grit)$|(^|/)(tsconfig[^/]*\.json|package\.json|bun\.lockb?|biome\.jsonc|\.gitignore)$|^sh/js/biome\.sh$'
# The JS tests also read shared JSON vectors; sh/js/workspace.py
# fails a check that reads a cross-tree input this pattern misses.
# Root Nix inputs own the browser version every npm Playwright pin matches.
# JS package builds replace js/*/dist/, which fallow resolves js/*/test-dts/*.ts
# imports against, so `just js dead-code` takes the dist lock.
module js '^(vectors/|js/|bench/browser/|doc/|drafts/|skills/|demo/(boy|web|carla/web|relay-free)/|test/|rs/[^/]+/.*\.json$|sh/js/|sh/rs/stats-docs\.py$|package\.json$|bun\.lock(b)?$|biome\.jsonc$|flake\.(nix|lock)$)' \
    tools='bun python3 uv' lane=js_dist fix
module js_test '^(vectors/|js/|bench/browser/|doc/|drafts/|skills/|demo/(boy|web|carla/web|relay-free)/|test/|rs/[^/]+/.*\.json$|sh/js/|sh/rs/stats-docs\.py$|package\.json$|bun\.lock(b)?$|biome\.jsonc$|flake\.(nix|lock)$)' \
    tools='bun python3 uv' lane=js_test
# fallow over the whole workspace: removing the last use of an export in one
# package leaves it dead in the package that defines it, which a run scoped to
# the changed packages would never analyze.
module dead_code '(\.([mc]?[jt]sx?|vue)|(^|/)package\.json|^bun\.lock|^\.fallowrc\.jsonc)$' \
    tools='bun uv'
# The recorded-trace replays play through the player's container consumer and
# ring on a simulated clock: deterministic, seconds long, and only Bun (plus uv
# for the install step), so they gate every diff that can move a row. It shares
# its own install lock so it can run beside js.
module audio_quality '^(js/(hang|watch|net|signals|clock)/|test/audio-quality/|test/lib/|test/justfile$)' \
    tools='bun uv'
# Compare generated arrivals, PCM and stretch decisions in both receivers.
module audio_properties '^(js/hang/src/container/jitter\.ts$|js/watch/src/audio/|rs/moq-audio/|rs/moq-mux/src/estimate\.rs$|test/audio-properties\.ts$)' \
    tools='bun uv cargo' compiles=check lane=rust
# The video-quality pop metric and grade, on rows built by hand: the scoring itself
# needs the corpus and minutes of CPU, so it runs nightly.
module video_quality '^test/video-quality/' \
    tools='python3'
module kt '^(sdk/|\.cargo/config\.toml$|kt/|sh/kt/|rs/moq-ffi/|rs/uniffi-bindgen/|doc/lib/kt/|doc/lib/samples\.sh$)' \
    tools='cargo gradle java ktfmt' compiles=check fix
# Rust source is compiled below. Nix reads Cargo metadata, packaging inputs,
# and its own modules and test helpers; those still gate the full flake.
module flake '(^\.cargo/|^rs/.*\.(toml|txt|ptx|spv|in)$|^Cargo\.(toml|lock)$|^rust-toolchain\.toml$|^flake\.lock$|^nix/|\.nix$)' \
    tools='nix' flake=swole
# swole's Valgrind counts the benches' instructions.
module bench '^bench/' \
    tools='cargo' compiles=check flake=swole
# The CARLA demo's simulator worker and launchers. Its player is a JS
# package, so that module covers it. Both Python demos type-check against the
# in-tree moq wrapper, so its changes run them too.
module carla '^(demo/carla/sim/|demo/python/|demo/justfile$|py/moq-rs/)' \
    tools='uv'
# The CARLA demo's GPU bridge and the relay-free producer, each a Cargo workspace
# of its own that path-depends on rs/ crates. A crate change does not select
# them: their builds share nothing with the workspace's and mbx cannot store
# them, so each cost the queue over a minute on nearly every rs/ diff. Weekly
# release's `just gate` checks both against rs/.
module carla_bridge '^(\.cargo/config\.toml$|Cargo\.toml$|clippy\.toml$|rust-toolchain\.toml$|demo/carla/bridge/|demo/justfile$)' \
    tools='cargo' compiles='check fix' lane=rust parallel=carla_bridge fix memo
module relay_free_rust '^(\.cargo/config\.toml$|Cargo\.toml$|clippy\.toml$|rust-toolchain\.toml$|demo/justfile$|demo/relay-free/(Cargo\.(toml|lock)$|.*\.rs$|justfile$))' \
    tools='cargo' compiles='check fix' lane=rust parallel=relay_free fix memo
# Run the browser smoke when the demo itself changes; nightly runs it against all packages.
module relay_free_smoke '^(demo/justfile$|demo/relay-free/)' \
    tools='cargo bun uv' lane=rust parallel=relay_free compiles=check
# swift needs no tools: it skips off macOS by design, and platform.yml is its
# real gate. Every Linux dev shell carries its formatter (see flake.nix), so
# flake.lock selects it and the queue checks a formatter bump.
module swift '^(sdk/|\.cargo/config\.toml$|flake\.lock$|swift/|sh/swift/|rs/moq-ffi/|rs/uniffi-bindgen/|doc/lib/swift/|doc/lib/samples\.sh$)' \
    fix
module go '^(sdk/|\.cargo/config\.toml$|go/|test/interop/clients/go/|sh/go/|rs/moq-ffi/|doc/lib/go/|doc/lib/samples\.sh$)' \
    tools='cargo go uniffi-bindgen-go' compiles=check fix
module drafts '^(drafts/|sh/drafts/|doc/\.vitepress/drafts\.ts$)' \
    tools='kramdown-rfc xml2rfc'
# rumdl, configured in .rumdl.toml.
module markdown '\.(md|markdown)$' \
    tools='rumdl' fix full='^(\.rumdl\.toml|flake\.lock)$'
# Workflow lints and repository-wide policy, such as every opt-in test having a
# caller, so they gate every diff.
module gh '' \
    tools='actionlint zizmor bun python3 uv cargo jq' compiles=check
# `just gh test`, the repository tooling tests, follow what they run and read,
# including the selectors under sh/, the release-plz configuration, the nfpm
# configs, the Cargo and Bun workspace manifests and lockfiles, and the flake
# that pins their tools. Local checks let
# Quest select and cache individual tests. The merge queue and host toolchains
# keep the uncached xtask runner.
module tooling '^(rs/moq-net/INTEROP\.md$|rs/xtask/|quest\.toml$|sh/|js/common/coverage-symbols\.ts$|bench/|test/smoke/|test/interop/(staging\.test\.py|(interop|run|compat)\.sh|compat/container\.rs)$|test/lib/(harness|release)\.sh$|rs/moq-gst/smoke\.sh$|rs/libmoq/native-libs/|packaging/|nix/|\.github/workflows/(cache|release-(remeasure|winget))\.yml$|\.cargo/|\.config/hakari\.toml$|\.release-plz\.toml$|Cargo\.(toml|lock)$|go/wrapper/|infra/maven/|infra/go/|rs/[^/]+/Cargo\.toml$|js/[^/]+/package\.json$|package\.json$|bun\.lock$|flake\.(nix|lock)$)|(^|/)justfile$' \
    tools='bun python3 uv cargo cc release-plz dpkg-deb nfpm rpm shellcheck shfmt' compiles=check
# The drill mutations patch Rust source, so a Rust change can move the code
# they target. Only nightly runs the drills; this catches a stale patch.
module drill '^(rs/|test/drill/)'
# Workers with lockfiles outside the Bun workspace.
module workers '^(infra/|demo/pub/|sh/js/workers\.sh$)' \
    tools='bun'
module moq_sh '^infra/moq-sh/' \
    tools='dash'
# Quest documents form one graph, so any change validates the whole tree,
# as does a bump of the flake-pinned validator.
module quest '^(quest/|flake\.lock$|sh/quest\.sh$)' \
    tools='quest' flake=quest
# Ruff lints and formats every Python file under the nearest pyproject.toml.
module python '(\.pyi?|(^|/)pyproject\.toml)$' \
    tools='ruff' fix
# Any file can be a script: shfmt finds the extensionless ones by shebang and
# .editorconfig. shellcheck -x reads the scripts a changed one sources.
module shell '' \
    tools='shellcheck shfmt' fix full='^(sh/shell\.sh|\.editorconfig|flake\.lock)$'
module large_files ''
# Only the release cut edits a MIGRATE.md. A widened run still has a diff to
# check; only an explicit --all has none.
module migrate '(^|/)MIGRATE\.md$'
module text ''
# The notices (LICENSE-OPUS, LICENSE-IJG, LICENSE-OPENH264) linking artifacts ship against the resolved crates'.
module license_notices '^(LICENSE-(OPUS|IJG|OPENH264)|Cargo\.(toml|lock)|sh/license-notices\.sh)$' \
    tools='cargo jq'
# deny.toml alone can only move its bans and licenses, which `rs lint` checks on
# every Rust diff, so it checks those rather than running the Rust build.
module deny '^deny\.toml$' \
    tools='cargo cargo-deny'
# No tracked `[patch]` or `paths` override: builds resolve what crates.io users get.
module cargo_patch '(^|/)(Cargo\.toml|\.cargo/config(\.toml)?)$|^sh/cargo-patch\.py$' \
    tools='uv'
# A verify-* skill's Coverage table against the source it names, so a rename
# or deletion of modelled code fails until the table follows it.
module coverage_tables '^(rs/|\.claude/skills/verify-|sh/coverage-tables\.py$)' \
    tools='python3'
module toml '\.toml$' \
    tools='taplo' fix full='^(\.taplo\.toml|flake\.lock)$'
module nix '\.nix$' \
    tools='nixfmt' fix full='^flake\.lock$'
module justfile '(^|/)justfile$' \
    fix full='^flake\.lock$'

# CI and the local check share one selection and one lint/test dispatch.
verb=$action
[[ "$verb" != ci ]] || verb=check

modules=("${checks[@]}")
[[ "$action" != fix ]] || modules=("${fixes[@]}")

# CHECK_MODULES names the modules to run, or with a leading `-` those to skip.
declare -A only=() skip=()
for word in ${CHECK_MODULES:-}; do
    name=${word#-}
    if [[ " ${modules[*]} " != *" $name "* ]]; then
        echo "error: CHECK_MODULES names '$name', which $action does not run; pick from: ${modules[*]}" >&2
        exit 2
    fi
    names=("$name")
    # js_test is js's test phase in a lane of its own, so naming js covers both.
    [[ "$name" != js || " ${modules[*]} " != *" js_test "* ]] || names+=(js_test)
    for name in "${names[@]}"; do
        if [[ "$word" == -* ]]; then skip[$name]=1; else only[$name]=1; fi
    done
done

# A flake.lock change that moves only root inputs some module names in `flake=`
# (sh/flake-inputs.py) selects those modules, and drops out of the list the
# patterns, rs, and js select from, so a quest bump checks quest alone. Any
# other flake.lock change keeps flake.lock, and every module it selects.
cat "$changed" >"$selecting"
flake_moved=
if [[ -z "$all" ]] && grep -qx 'flake\.lock' "$changed"; then
    flake_moved=$(python3 sh/flake-inputs.py "$CHANGED_BASE")
    declare -A narrow=()
    for each in "${flake[@]}"; do
        for input in $each; do narrow[$input]=1; done
    done
    for input in $flake_moved; do
        # `full`, which names no input, lands here too.
        [[ -v "narrow[$input]" ]] || flake_moved=
    done
    [[ -z "$flake_moved" ]] || grep -vx 'flake\.lock' "$changed" >"$selecting" || true
fi

# True when the module reads a narrow flake.lock input the change moved.
reads_moved_input() {
    local input
    for input in ${flake[$1]-}; do
        [[ " $flake_moved " != *" $input "* ]] || return 0
    done
    return 1
}

selected=()
missing=()
for module in "${modules[@]}"; do
    if [[ -v "skip[$module]" ]] || { ((${#only[@]})) && [[ ! -v "only[$module]" ]]; }; then
        continue
    fi
    if [[ -v "strict[$module]" && -z "${CI_STRICT:-}" && -z "$query" && ! -v "only[$module]" ]]; then
        continue
    fi
    pattern=${scope[$module]}
    if [[ -z "$all" && -n "$pattern" ]] && ! grep -qE "$pattern" "$selecting" && ! reads_moved_input "$module"; then
        continue
    fi
    # Selection must not depend on the tools setup has yet to install.
    if [[ -n "$query" ]]; then
        selected+=("$module")
        continue
    fi
    absent=()
    for tool in ${tools[$module]}; do
        command -v "$tool" >/dev/null 2>&1 || absent+=("$tool")
    done
    if ((${#absent[@]} == 0)); then
        selected+=("$module")
    elif [[ -n "${CI_STRICT:-}" ]]; then
        missing+=("${absent[@]}")
    else
        say "$action: skipping $module; missing ${absent[*]}" >&2
    fi
done

# A query runs on the host before Nix or cache restore. Keep the normal
# selection loop authoritative, including its repository-wide lints.
if [[ -n "$query" ]]; then
    needed=false
    rust=false
    for module in "${selected[@]}"; do
        needed=true
        [[ " ${compiles[$verb]} " != *" $module "* ]] || rust=true
    done
    echo "needed=$needed"
    echo "rust=$rust"
    exit
fi

if ((${#missing[@]})); then
    echo "error: CI_STRICT is set but these tools are missing: $(printf '%s\n' "${missing[@]}" | sort -u | tr '\n' ' ')" >&2
    echo "       run inside 'nix develop', or unset CI_STRICT to skip what isn't installed" >&2
    exit 1
fi

# rs selects crates from the same list, or the whole workspace.
rs_list=$selecting
[[ -z "$all" ]] || rs_list=--all

# large_files diffs against the same base, or checks every file.
large_base=$base
[[ -z "$all" ]] || large_base=--all

# Pass only JS-impacting paths, so an unrelated quest or Rust file does not
# turn a narrow package selection into the shared-input fallback.
js_list=--all
if [[ -z "$all" ]]; then
    grep -E "${scope[js]}" "$selecting" >"$js_changed" || true
    js_list=$js_changed
fi

# Likewise for the tooling tests, which run every test for a path no
# test names (see sh/gh/tooling-tests.py).
tooling_list=--all
if [[ -z "$all" ]]; then
    grep -E "${scope[tooling]}" "$selecting" >"$tooling_changed" || true
    tooling_list=$tooling_changed
fi

# A trapped shell defers its trap while a foreground command runs, and a TERM
# that lands just before the fork never reaches the command, so a cancel would
# wait for the whole phase. A lane and its phase therefore fork every command
# as a job: `wait` runs the trap at once, and Bash runs a trap left pending
# across the fork as soon as the fork returns. Without job control, an async
# list ignores INT and QUIT, which the job restores for the command, and may
# read /dev/null instead of the caller's stdin, which it redirects explicitly.
run() {
    {
        trap - INT QUIT
        exec "$@"
    } <&0 &
    wait "$!"
}

# A TERM trap's body: resend TERM to the lane's process group, which reaches a
# job forked after the first TERM, then return once every job has exited. The
# resend can land while Bash still records `wait` as its builtin, which makes
# the next `wait` return at once (see the EXIT trap below), so it waits again.
stop() {
    trap '' TERM
    kill -TERM 0
    until wait; do :; done
}

# Whether a lint checks every file rather than the changed ones (see full=).
whole() {
    [[ -n "$all" || ! -v "full[$1]" ]] || grep -qE "${full[$1]}" "$selecting"
}

# Writes the files a module's lint checks to $listed, NUL-separated: the
# tracked and new files matching the globs, skipping whatever .gitignore does
# (node_modules, target), or only the changed files its pattern matches (see
# whole). Either way it skips files deleted from the working tree, which no
# formatter can read. Each lint still applies its own config's exclusions.
files() {
    local module=$1 file
    shift
    if whole "$module"; then
        run git ls-files -z --cached --others --exclude-standard -- "$@" >"$listed.all"
    else
        { grep -E "${scope[$module]}" "$selecting" || true; } | tr '\n' '\0' >"$listed.all"
    fi
    while IFS= read -r -d '' file; do
        [[ ! -f "$file" ]] || printf '%s\0' "$file"
    done <"$listed.all" >"$listed"
}

# Whether a module's quest.toml task runs through `quest test`, which skips it
# while its inputs match a pass from this host or the shared cache: in the dev
# shell with Nix and Quest on PATH. GitHub Actions runs each
# module's own command instead, so the merge queue checks everything it
# selects, as it does for a memo module, and so does a host toolchain.
cached() {
    [[ -n "${IN_MOQ_DEV_SHELL:-}" ]] && ! github
}

# Run quest.toml's tasks over the same diff, or every unit under --all.
# CHECK_RERUN=1 runs them whatever passed before.
task() {
    local args=("$@")
    [[ -z "${CHECK_RERUN:-}" ]] || args+=(--no-cache)
    if [[ "$*" == *"--only js-doc"* ]] && {
        [[ -n "${MOQ_DOC_FULL_BUILD:-}" ]] || { [[ -n "$all" ]] && [[ -n "${CHECK_RERUN:-}" ]]; } ||
            { [[ -z "$all" ]] && grep -qE '^(flake\.nix|flake\.lock)$' "$changed"; }
    }; then
        args+=(--no-cache)
    fi
    if [[ -n "$all" ]]; then
        run bash sh/quest.sh test "${args[@]}" --all
    else
        run bash sh/quest.sh test "${args[@]}" --base "$CHANGED_BASE"
    fi
}

# One phase of one module, run through `run`. The bindings run their tests in
# their check; rs, js, and py test right after it, in the same lane. Locally,
# the modules quest.toml declares run as its tasks; a lint that checks only the
# diff's files (see whole) runs directly, as it costs less than a cache lookup.
step() {
    local listed=$logs/$2.files
    case "$1:$2" in
        check:biome | check:markdown | check:toml | check:nix | check:justfile | check:shell)
            if cached && whole "$2"; then
                task --only "$2"
                return
            fi
            ;;
    esac
    case "$1:$2" in
        check:js)
            if cached; then
                # Give the site only this dispatch's completed package builds. Quest passes
                # TMPDIR through without making its unique path part of the task cache key.
                : >"$logs/moq-js-built"
                TMPDIR="$logs" task --only js-check
                if [[ -n "$all" ]]; then MOQ_DOC_FULL_BUILD=1 TMPDIR="$logs" task --only js-doc; else TMPDIR="$logs" task --only js-doc; fi
            else
                if [[ -n "$all" ]]; then MOQ_DOC_FULL_BUILD=1 run just js check-changed "$js_list"; else run just js check-changed "$js_list"; fi
                run python3 doc/lib/snippets/check.py ts
            fi
            ;;
        check:go | check:c | check:cpp)
            if cached; then task --only "$2"; else run just "$2" check; fi
            ;;
        check:workers) run just js workers ;;
        check:dead_code) run just js dead-code ;;
        check:moq_sh) run just infra moq-sh test ;;
        # Under CI_STRICT, check also runs rustdoc and the isolated Rust lints;
        # the test phase enforces the remaining clippy checks in its existing build.
        check:rs) run just rs lint-changed "$rs_list" ;;
        check:rs_snippets) run python3 doc/lib/snippets/check.py rust ;;
        check:rs_cross) run just rs cross-lint-changed "$rs_list" ;;
        check:rs_send_depth) run just rs send-depth-changed "$rs_list" ;;
        check:api_diff)
            # --all has no diff. A root orchestration change still has one,
            # even though it widens the other modules to the whole repository.
            case "$base" in
                --all | release | */release) return 0 ;;
            esac
            local additive
            additive=$(sh/api-diff/additive.sh)
            [[ "$additive" == true ]] || return 0
            # Remove after rollout: queue-build.yml runs from main, so the
            # group introducing this lane still runs the old, token-bearing
            # API diff step after Check.
            if [[ "${GITHUB_WORKFLOW:-}" == Queue && -z "${GH_TOKEN:-}" ]] &&
                git grep -qF -e '--changed=' "$CHANGED_BASE" -- .github/workflows/queue-build.yml; then
                say "api-diff: handled by the separate queue step"
                return 0
            fi
            CARGO_TARGET_DIR="$PWD/target/api-diff-build" run bash sh/local.sh just api-diff --deny --changed="$CHANGED_BASE"
            ;;
        check:relay_free_rust) run just relay-free rust-check ;;
        check:relay_free_smoke) run just relay-free smoke ;;
        check:carla_bridge) run just carla bridge-check ;;
        check:bench)
            run python3 bench/compare.test.py
            run bash sh/local.sh cargo check --locked --package moq-relay --package moq-bench
            ;;
        check:quest) run bash sh/quest.sh check ;;
        check:tooling)
            if cached; then task --tag tooling; else run just gh test "$tooling_list"; fi
            ;;
        check:audio_quality) run just test audio-quality --replays --enforce ;;
        check:audio_properties) run just test audio-properties ;;
        check:video_quality) run python3 test/video-quality/analyze.test.py ;;
        check:drill) run just test drill-sensitivity --apply-only ;;
        check:flake)
            # Full build logs name a failing check; Nix otherwise keeps only
            # the last 25 lines.
            run bash sh/local.sh nix flake check --print-build-logs
            ;;
        check:standalone_locks) run just rs standalone-locks --check ;;
        check:cargo_nix) run just rs cargo-nix --check ;;
        check:biome)
            files biome
            [[ ! -s "$listed" ]] || run just biome --files="$listed"
            ;;
        check:markdown)
            files markdown '*.md' '*.markdown'
            [[ ! -s "$listed" ]] || run xargs -0 rumdl check --quiet -- <"$listed"
            ;;
        check:large_files) run sh/large-files.sh "$large_base" ;;
        check:migrate) [[ "$base" == --all ]] || run sh/migrate.sh "$base" ;;
        check:text) run sh/text.sh ;;
        check:license_notices) run sh/license-notices.sh ;;
        check:deny) run just rs bans ;;
        check:cargo_patch) run uv run --no-project --python '>=3.11' python sh/cargo-patch.py ;;
        check:coverage_tables) run python3 sh/coverage-tables.py ;;
        check:python)
            files python '*.py' '*.pyi'
            run xargs -0 ruff check --force-exclude <"$listed"
            run xargs -0 ruff format --check --force-exclude <"$listed"
            ;;
        check:toml)
            files toml '*.toml'
            [[ ! -s "$listed" ]] || RUST_LOG=error run xargs -0 taplo format --check <"$listed"
            ;;
        check:nix)
            files nix '*.nix'
            [[ ! -s "$listed" ]] || run xargs -0 nixfmt --check <"$listed"
            ;;
        check:justfile)
            files justfile justfile '*/justfile'
            [[ ! -s "$listed" ]] || run xargs -0 -n1 just --fmt --check --justfile <"$listed"
            ;;
        test:rs) run just rs test-changed "$rs_list" ;;
        test:js | test:js_test)
            if cached; then task --only js-test; else run just js test-changed "$js_list"; fi
            ;;
        # A check's own build already installed the test features.
        test:py) if [[ "$verb" == check ]]; then run just py pytest; else run just py test; fi ;;
        fix:rs) run just rs fix-changed "$rs_list" ;;
        fix:relay_free_rust) run just relay-free rust-fix ;;
        fix:carla_bridge) run just carla bridge-fix ;;
        fix:standalone_locks) run just rs standalone-locks ;;
        fix:cargo_nix) run just rs cargo-nix ;;
        fix:js) run just js fix-changed "$js_list" ;;
        fix:biome)
            files biome
            [[ ! -s "$listed" ]] || run just biome-fix --files="$listed"
            ;;
        fix:markdown)
            files markdown '*.md' '*.markdown'
            [[ ! -s "$listed" ]] || run xargs -0 rumdl fmt --quiet -- <"$listed"
            ;;
        fix:python)
            files python '*.py' '*.pyi'
            run xargs -0 ruff check --fix --force-exclude <"$listed"
            run xargs -0 ruff format --force-exclude <"$listed"
            ;;
        fix:toml)
            files toml '*.toml'
            [[ ! -s "$listed" ]] || RUST_LOG=error run xargs -0 taplo format <"$listed"
            ;;
        fix:nix)
            files nix '*.nix'
            [[ ! -s "$listed" ]] || run xargs -0 nixfmt <"$listed"
            ;;
        fix:justfile)
            files justfile justfile '*/justfile'
            [[ ! -s "$listed" ]] || run xargs -0 -n1 just --fmt --justfile <"$listed"
            ;;
        *:shell)
            files shell
            [[ ! -s "$listed" ]] || run sh/shell.sh "$1" --files="$listed"
            ;;
        *) run just "$2" "$1" ;;
    esac
}

# Lanes run at most this many at a time. fix stays serial: its fixers rewrite
# files the others read, such as taplo under `cargo clippy --fix`.
limit=${CHECK_JOBS:-3}
[[ "$action" != fix ]] || limit=1
if [[ ! "$limit" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: CHECK_JOBS must be a positive integer, not '$limit'" >&2
    exit 2
fi

lanes=()
declare -A members=()
for module in "${selected[@]}"; do
    name=${lane[$module]:-$module}
    [[ -v "members[$name]" ]] || lanes+=("$name")
    members[$name]+=" $module"
done

github() {
    [[ -n "${GITHUB_ACTIONS:-}" ]]
}

# Sets cpu to the CPU milliseconds, user and system, of every child this shell
# has waited for. `times` must run in this shell, not a command substitution's
# fork, whose children are its own. Bash prints three decimals, with the
# locale's decimal point.
lane_cpu() {
    local user system each minutes seconds
    times >"$times.cpu"
    { read -r _ _ && read -r user system; } <"$times.cpu"
    cpu=0
    for each in "$user" "$system"; do
        minutes=${each%%m*}
        seconds=${each#*m}
        seconds=${seconds%s}
        cpu=$((cpu + minutes * 60000 + 10#${seconds%[.,]*} * 1000 + 10#${seconds#*[.,]}))
    done
}

# A tree of the working tree as `git add -A` would stage it, tracked and new
# files alike, written without touching the real index.
# Errexit does not reach into a command substitution, so it is set here.
snapshot() (
    set -e
    index=$(mktemp "$logs/index.XXXXXX")
    trap 'rm -f "$index"' EXIT
    cat "$(git rev-parse --git-path index)" >"$index"
    GIT_INDEX_FILE=$index git add -A
    GIT_INDEX_FILE=$index git write-tree
)

# A hash of everything one phase of a module could read, from a snapshot: the
# whole working tree, not the files its pattern matches, since a phase reads
# more than selects it (moq-net's unit tests run test/interop's scripts, which
# import js/), and no list of those reads stays complete. Beside the tree: the
# diff and its base, which pick the crates a phase covers, its tools, and the
# environment.
# Every exported variable counts except the shell's, systemd's, `quest gate`'s,
# and agent-harness per-run bookkeeping, the dispatcher's own CHECK_* controls,
# NEXTEST_NO_FAIL_FAST, and the default/ci NEXTEST_PROFILE values (which only
# change timeouts or output, never test coverage; other profiles such as sweep
# stay distinct). CI_STRICT stays in the key because Rust tests and isolated
# lints branch on it, so a local `just check` pass never satisfies `just ci`.
# Ignored files are left out: what they hold, such as node_modules, follows from
# tracked ones like bun.lock.
memo_key() (
    set -e
    phase=$1 module=$2 tree=$3
    {
        echo "$phase $module $tree ${all:+all}"
        # The base's lockfiles narrow the selection too, beyond the changed paths.
        [[ -n "$all" ]] || {
            echo "$CHANGED_BASE"
            cat "$changed"
        }
        grep -Ev '^declare -x ((PWD|OLDPWD|SHLVL|_|INVOCATION_ID|JOURNAL_STREAM|SYSTEMD_EXEC_PID|MANAGERPID|CHECK_[A-Za-z0-9_]*|QUEST_GATE_[A-Za-z0-9_]*|CPU_PRESSURE_[A-Za-z0-9_]*|ANTIGRAVITY_SOURCE_METADATA|NEXTEST_NO_FAIL_FAST)(=|$)|NEXTEST_PROFILE(="(default|ci)?")?$)' <<<"$inherited"
        read -ra list <<<"${tools[$module]}"
        tool_identity "${list[@]}"
    } | git hash-object --stdin
)

# What each tool resolves to. A Nix store path names its contents; any other
# binary, such as a shim or a distribution's compiler, is hashed, since an
# upgrade replaces it in place. Cargo brings the toolchain it drives, which a
# rustup shim hides behind the same file, so rustc reports its own version.
tool_identity() (
    set -e
    for tool in "$@"; do
        [[ "$tool" != cargo ]] || set -- "$@" rustc rustdoc clippy-driver cargo-nextest
    done
    for tool in "$@"; do
        if ! path=$(command -v "$tool"); then
            echo "$tool absent"
            continue
        fi
        path=$(realpath "$path")
        case "$path" in
            /nix/store/*) echo "$tool $path" ;;
            *) echo "$tool $path $(git hash-object --no-filters "$path")" ;;
        esac
    done
    if [[ " $* " == *" rustc "* ]] && command -v rustc >/dev/null; then
        rustc -vV
    fi
)

# The phases a module runs for this verb: a check also runs the tests of the
# modules that have them.
phases_of() {
    if [[ "$1" == js_test ]]; then
        phases=(test)
        return
    fi
    phases=("$verb")
    if [[ "$verb" == check ]]; then
        case "$1" in
            rs | py) phases+=(test) ;;
        esac
    fi
}

# Run one lane's modules in order, appending each phase's wall seconds and CPU
# milliseconds to the lane's times file and announcing each phase's start and
# end on fd 3. A failed phase skips the rest of that module, but independent
# modules still run. A TERM stops the running phase, waits for it, and records
# the phase it cut short. CPU counts only processes the phase waited for, so
# not the work of a daemon such as Nix's or Gradle's.
run_lane() {
    times=$1
    shift
    current=
    lane_status=0
    trap 'stop; cancelled; exit 143' TERM
    for module in "$@"; do
        phases_of "$module"
        for phase in "${phases[@]}"; do
            current="$phase $module"
            began=$SECONDS
            lane_cpu
            cpu_began=$cpu
            if github; then echo "::group::$current"; else echo "==> $current"; fi
            say "$action: $current started" >&3
            key=${keys["$phase $module"]:-}
            if [[ -n "$key" && -z "${CHECK_RERUN:-}" && -f "$memo_dir/$phase-$module" &&
                "$(<"$memo_dir/$phase-$module")" == "$key" ]]; then
                echo "$action: $current passed on these same inputs; skipping it (CHECK_RERUN=1 runs it)"
                record unchanged
                current=
                continue
            fi
            # A job, as `run` explains; errexit stays on inside it. Untrapped,
            # the phase would die on TERM at once, orphaning its commands.
            # Trapped, it exits once they do, so a cancel returns only after
            # the whole tree has exited.
            (
                trap - INT QUIT
                set -e
                trap 'stop; exit 143' TERM
                step "$phase" "$module"
            ) &
            set +e
            wait "$!"
            status=$?
            set -e
            ! github || echo "::endgroup::"
            if ((status)); then
                [[ -z "$memo_dir" || ! -v "memo[$module]" ]] || rm -f "$memo_dir/$phase-$module"
                record failed
                ((lane_status)) || lane_status=$status
                current=
                [[ -z "${CHECK_FAIL_FAST:-}" ]] || return "$lane_status"
                break
            fi
            record
            current=
            # Recorded only when nothing it reads changed while it ran.
            if [[ -n "$key" ]] && after=$(snapshot) && after=$(memo_key "$phase" "$module" "$after") &&
                [[ "$after" == "$key" ]]; then
                mkdir -p "$memo_dir"
                echo "$key" >"$memo_dir/$phase-$module.$BASHPID"
                mv -f "$memo_dir/$phase-$module.$BASHPID" "$memo_dir/$phase-$module"
            fi
        done
    done
    return "$lane_status"
}
record() {
    local seconds=$((SECONDS - began))
    lane_cpu
    echo "$seconds $((cpu - cpu_began)) $current${1:+ ($1)}" >>"$times"
    say "$action: $current ${1:-passed} in ${seconds}s" >&3
}
cancelled() {
    [[ -n "$current" ]] || return 0
    ! github || echo "::endgroup::"
    record cancelled
}

# Each phase's wall and CPU time, printed when the run ends, pass or fail, so
# the slow module of a check or a queue run is named without reading log
# timestamps. GitHub Actions also gets it in the job summary, and CHECK_TIMES
# in its file. Concurrent phases overlap, so the whole run comes last.
report() {
    local name row seconds cpu label total=0 rows=()
    for name in "${lanes[@]:0:next}"; do
        [[ ! -f "$logs/$name.times" ]] || mapfile -t -O "${#rows[@]}" rows <"$logs/$name.times"
    done
    ((${#rows[@]})) || return 0
    for row in "${rows[@]}"; do
        read -r seconds cpu label <<<"$row"
        total=$((total + cpu))
    done
    rows+=("$SECONDS $total whole run")
    [[ -z "${CHECK_TIMES:-}" ]] || printf '%s\n' "${rows[@]}" >"$CHECK_TIMES"
    {
        echo "$action: wall and CPU seconds per module"
        for row in "${rows[@]}"; do
            read -r seconds cpu label <<<"$row"
            printf '%6d %7d  %s\n' "$seconds" "$((cpu / 1000))" "$label"
        done
    } | tee >&2
    [[ -n "${GITHUB_STEP_SUMMARY:-}" ]] || return 0
    {
        printf '| %s module | Wall seconds | CPU seconds |\n| --- | ---: | ---: |\n' "$action"
        for row in "${rows[@]}"; do
            read -r seconds cpu label <<<"$row"
            printf '| %s | %d | %d |\n' "$label" "$seconds" "$((cpu / 1000))"
        done
    } >>"$GITHUB_STEP_SUMMARY"
}

# Stop every running lane, whose process group holds its whole tree. The job
# table also holds a lane a signal interrupted before `running` recorded it.
cancel() {
    local pid
    for pid in $(jobs -pr); do
        kill -TERM -- "-$pid" 2>/dev/null || true
    done
}

logs=$(mktemp -d)

# The memo lives in this worktree's git directory, so it goes with the worktree.
# GitHub Actions (CI and the merge queue) always runs every phase.
# Each memo phase's key is taken here, before any phase runs, where errexit
# stops the run if one cannot be computed. Local `just check` and `just ci` both
# read and write passes (with CI_STRICT in the key, so a non-strict check never
# satisfies `just ci`, while identical `just ci` or `CI_STRICT=1 just check` ->
# `just ci` runs hit), CHECK_RERUN=1 only writes one, and any local failure
# forgets the pass of that phase so a flaky failure is never skipped.
memo_dir=
tree=
declare -A keys=()
if [[ -z "${GITHUB_ACTIONS:-}" ]]; then
    for module in "${selected[@]}"; do
        [[ -v "memo[$module]" ]] || continue
        memo_dir=$(git rev-parse --path-format=absolute --git-path moq-check)
        [[ "$verb" == check ]] || break
        [[ -n "$tree" ]] || tree=$(snapshot)
        phases_of "$module"
        for phase in "${phases[@]}"; do
            keys["$phase $module"]=$(memo_key "$phase" "$module" "$tree")
        done
    done
fi
# Prints the process tree under PID, one indented line per process.
processes() {
    local -A kids=() lines=()
    local pid ppid row
    while read -r pid ppid row; do
        kids[$ppid]+=" $pid"
        lines[$pid]=$row
    done < <(ps -A -o pid= -o ppid= -o etime= -o args=)
    walk() {
        local each
        printf '%*s%s %.240s\n' "$2" '' "$1" "${lines[$1]-}"
        for each in ${kids[$1]-}; do walk "$each" $(($2 + 2)); done
    }
    walk "$1" 0
}

# A TERM is a cancel or a job timeout, and those come when a lane hangs, whose
# output would otherwise die with it in its buffer. So before stopping the
# lanes, print each running lane's processes and buffered output, naming what
# it waits on. This comes first because a runner kills the job seconds after
# its TERM, so each log prints only its tail, whose last lines name the wait.
# An INT is a local Ctrl-C, which needs neither.
stopped() {
    local pid name
    for pid in "${!running[@]}"; do
        name=${running[$pid]}
        if github; then say "::error::$action: lane $name was still running"; else say "$action: lane $name was still running" >&2; fi
        {
            processes "$pid"
            tail -c 65536 "$logs/$name.log"
            ! github || echo "::endgroup::"
        } | tee
    done
}

declare -A running=()
lone=
next=0
failed=()
failed_status=0
# A trapped signal that lands after `wait -n` returns, before the next builtin
# runs, makes Bash end the exit trap's first wait at once, though that signal's
# trap already ran; the next wait blocks until every lane has exited.
trap 'cancel; until wait; do :; done; report; rm -rf "$logs" "$changed" "$selecting" "$js_changed" "$tooling_changed"' EXIT
trap 'exit 130' INT
trap '((limit == 1)) || stopped; exit 143' TERM

# Each lane runs in its own process group, so a cancel reaches its whole tree;
# a lane shell stops its running phase and waits for it before it exits.
# Concurrent lanes buffer their output and print it whole when they finish; a
# serial run streams instead. A buffered lane still announces each phase on the
# run's stderr as it starts and ends, so even a run killed mid-phase without a
# signal it traps names the phase it stopped in.
# Every lane completes even when another fails, so one unavailable check cannot
# hide unrelated failures; under CHECK_FAIL_FAST the first failure cancels the
# running lanes and starts no more.
set -m
stopping=
while true; do
    while [[ -z "$lone$stopping" ]] && ((next < ${#lanes[@]} && ${#running[@]} < limit)); do
        name=${lanes[next]}
        if [[ -v "alone[$name]" ]] && ((${#running[@]})); then
            break
        fi
        next=$((next + 1))
        read -ra lane_modules <<<"${members[$name]}"
        if ((limit == 1)); then
            run_lane "$logs/$name.times" "${lane_modules[@]}" </dev/null 3>/dev/null &
        else
            run_lane "$logs/$name.times" "${lane_modules[@]}" </dev/null 3>&2 >"$logs/$name.log" 2>&1 &
        fi
        running[$!]=$name
        [[ ! -v "alone[$name]" ]] || lone=$!
    done
    ((${#running[@]})) || break

    status=0
    wait -n -p pid "${!running[@]}" || status=$?
    name=${running[$pid]}
    unset "running[$pid]"
    [[ "$pid" != "$lone" ]] || lone=
    if ((status)) && [[ -z "$stopping" ]]; then
        failed+=("$name")
        ((failed_status)) || failed_status=$status
        if [[ -n "${CHECK_FAIL_FAST:-}" ]]; then
            stopping=1
            cancel
        fi
    fi
    ((limit == 1)) || tee <"$logs/$name.log"
done

# Name every failed module after all independent work has completed.
if ((${#failed[@]})); then
    for name in "${failed[@]}"; do
        failed_phases=$(sed -n 's/^[0-9]* [0-9]* \(.*\) (failed)$/\1/p' "$logs/$name.times")
        while IFS= read -r phase; do
            if github; then say "::error::$action: $phase failed"; else say "$action: $phase failed" >&2; fi
        done <<<"${failed_phases:-${members[$name]# }}"
    done
    exit "$failed_status"
fi
