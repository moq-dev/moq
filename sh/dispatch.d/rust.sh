# shellcheck shell=bash disable=SC2154
# The Rust workspace, and the repository checks over its manifests and sources.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# Standalone manifests can live outside the Rust workspace selection. It takes seconds and runs
# before every other lane, so a stale lock is the one failure a CHECK_FAIL_FAST run reports: no
# other lane's `--locked` build can fail on it first and cancel this one, which would keep
# `quest land` from regenerating the lock (see check_standalone_locks).
module standalone_locks '((^|/)Cargo\.(toml|lock)|^sh/rs/standalone-locks\.py)$' tools='cargo python3' alone

# sh/rs/select.sh widens to the whole workspace for inputs every crate shares.
# moq-cli builds the Rust interop clients as examples from outside its
# crate; sh/rs/select.test.py fails when a target's directory is missing.
# libmoq's lint compiles the C doc samples. The files Rust reads outside rs/,
# which sh/rs/reads.sh lists and select.test.py holds this scope to, come
# last: the relay's configs, unit, and NixOS module, the pages their
# specs are checked against, the scripts the tests run, the vectors the
# tests share with JS and the docs, and the Rattle crates' parity scripts and cases.
module rs '^(vectors/|\.cargo/|fuzz/|doc/lib/c/|doc/lib/samples\.sh$|sh/local\.(sh|ts)$|rs/|test/interop/clients/rust/|sh/rs/|Cargo\.(toml|lock)$|clippy\.toml$|rust-toolchain\.toml$|\.rustfmt\.toml$|\.config/(nextest|hakari)\.toml$|nix/modules/moq-relay\.nix$|(demo/relay|packaging|test)/.*\.toml$|doc/bin/cli/|doc/bin/(cli|relay/(config|http))\.md$|packaging/moq-relay/moq-relay\.service$|test/interop/[^/]*\.ts$|test/(audio-properties|datagram-tracks/client|kixel-net/client|max-age/client|receive-credit/sender|relay-fill/relay|stream-limits/client)\.ts$|doc/concept/audio-jitter/.*\.json$|rattle/parity/(src/.*\.rt|mir/cases\.txt)$)' \
    tools='cargo jq cc python3' compiles='check fix' lane=rust fix memo
# Separate target directories keep Cargo's lock out of the test lane.
module rs_doc "${scope[rs]}" tools='cargo jq python3' compiles=check lane=rust parallel=rs_doc strict memo
module rs_lint_targets "${scope[rs]}" tools='cargo jq python3' compiles=check lane=rust parallel=rs_lint_targets memo
# Each selected library crate alone with `--no-default-features`, its tests included, which a workspace build hides by
# unifying features. Nightly's isolated shard and the full gate cover every library.
module rs_minimal "${scope[rs]}" tools='cargo jq python3' compiles=check lane=rust parallel=rs_minimal strict pr=false memo
# Compile the Rust guide and README fences against the local crates, sharing Cargo's target.
# A crate change can break a fence too, but selecting every rs/ diff cost the
# queue a minute each; Weekly release's `just gate` catches that drift.
module rs_snippets '^(README\.md$|doc/.*\.md$|rs/.*/README\.md$|doc/lib/snippets/|Cargo\.toml$|\.cargo/|rust-toolchain\.toml$|\.rustfmt\.toml$)' \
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
# Fixed after rs, whose Hakari and sort passes edit the manifests the locks follow.
fixes+=(standalone_locks)
# deny.toml alone can only move its bans and licenses, which `rs lint` checks on
# every Rust diff, so it checks those rather than running the Rust build.
module deny '^deny\.toml$' \
    tools='cargo cargo-deny'
# No tracked `[patch]` or `paths` override: builds resolve what crates.io users get.
module cargo_patch '(^|/)(Cargo\.toml|\.cargo/config(\.toml)?)$|^sh/cargo-patch\.py$' \
    tools='uv'
# The notices (LICENSE-OPUS, LICENSE-IJG, LICENSE-OPENH264) linking artifacts ship against the resolved crates'.
module license_notices '^(LICENSE-(OPUS|IJG|OPENH264)|Cargo\.(toml|lock)|sh/license-notices\.sh)$' \
    tools='cargo jq'
# Check Cargo's file lists without building tarballs or contacting the registry.
module crate_licenses '(^|/)(Cargo\.toml|LICENSE-(APACHE|MIT)|\.gitignore)$|^sh/rs/verify-packages\.py$' \
    tools='cargo python3'
# A model doc's Coverage table against the source it names, so a rename
# or deletion of modelled code fails until the table follows it.
module coverage_tables '^(rs/|\.claude/skills/verify-|sh/coverage-tables\.py$)' \
    tools='python3'

# Under CI_STRICT, check also runs rustdoc and the isolated Rust lints;
# the test phase enforces the remaining clippy checks in its existing build.
check_rs() { if [[ "$rs_list" == --all ]]; then run just rs lint-changed "$rs_list"; else MOQ_CHANGED_FILES="$rs_list" run just rs lint-changed "$rs_list"; fi; }
check_rs_target() {
    local target=${1%-changed}
    if [[ "${GITHUB_ACTIONS:-}" == true ]]; then
        CARGO_TARGET_DIR="$PWD/target/check-$target" run just rs "$1" "$rs_list"
    elif [[ -n "${CHECK_PARALLEL_RUST:-}" ]]; then
        # The phase runs in its own shell. Remove only this run's target when it exits.
        # mbx may have evicted the directory behind the target symlink.
        mkdir -p "$(realpath -m "$PWD/target")"
        check_target=$(mktemp -d "$PWD/target/check-$target.XXXXXX")
        trap 'rm -rf "$check_target"' EXIT
        CARGO_TARGET_DIR="$check_target" run just rs "$1" "$rs_list"
    else
        run just rs "$1" "$rs_list"
    fi
}
check_rs_doc() { check_rs_target doc-changed; }
check_rs_lint_targets() { check_rs_target lint-targets-changed; }
check_rs_minimal() { check_rs_target minimal; }
test_rs() { run just rs test-changed "$rs_list"; }
fix_rs() { run just rs fix-changed "$rs_list"; }
check_rs_snippets() { run bash sh/local.sh python3 doc/lib/snippets/check.py rust; }
check_rs_cross() { run just rs cross-lint-changed "$rs_list"; }
check_rs_send_depth() { run just rs send-depth-changed "$rs_list"; }
check_api_diff() {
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
}
# The queue runs no `quest test`, so print the line it would for a failed task: `quest land`
# reads it to regenerate the locks (quest.toml's on_failure_units). Other modules print none,
# since a named unit whose output lacks its prefix hides a transient failure from the queue's retry.
check_standalone_locks() {
    local status=0
    if cached; then
        task --only standalone_locks
        return
    fi
    run just rs standalone-locks --check || status=$?
    ((status == 0)) || ! github || say "quest: standalone_locks failed"
    return "$status"
}
fix_standalone_locks() { run just rs standalone-locks; }
check_deny() { run just rs bans; }
check_cargo_patch() { run uv run --no-project --python '>=3.11' python sh/cargo-patch.py; }
check_license_notices() { run sh/license-notices.sh; }
check_crate_licenses() { run python3 sh/rs/verify-packages.py --workspace; }
check_coverage_tables() { run python3 sh/coverage-tables.py rs/kixel-net/verify/warm/README.md; }
