# shellcheck shell=bash disable=SC2154
# Workflows, repository tooling, and quests.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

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
module tooling '^(rs/moq-net/INTEROP\.md$|rs/xtask/|quest\.toml$|sh/|js/common/coverage-symbols\.ts$|bench/|test/smoke/|test/interop/((staging|scope)\.test\.py|scope\.py|(interop|run|compat)\.sh|compat/container\.rs)$|test/lib/(harness|release)\.sh$|rs/moq-gst/smoke\.sh$|rs/libmoq/native-libs/|rs/manual\.just$|packaging/|nix/|\.github/workflows/(cache|release-(remeasure|winget)|suite-kani)\.yml$|\.cargo/|\.config/hakari\.toml$|\.release-plz\.toml$|Cargo\.(toml|lock)$|go/wrapper/|infra/maven/|infra/go/|rs/[^/]+/Cargo\.toml$|js/[^/]+/package\.json$|package\.json$|bun\.lock$|flake\.(nix|lock)$)|(^|/)justfile$' \
    tools='bun python3 uv cargo cc release-plz dpkg-deb nfpm rpm shellcheck shfmt' compiles=check
# swole's Valgrind counts the benches' instructions.
module bench '^bench/' \
    tools='cargo' compiles=check flake=swole
# Quest documents form one graph, so any change validates the whole tree,
# as does a bump of the flake-pinned validator.
module quest '^(quest/|quest\.toml$|flake\.lock$|sh/quest\.sh$)' \
    tools='quest' flake=quest
module moq_sh '^infra/moq-sh/' \
    tools='dash'

check_gh() {
    # The native queue needs the raw diff, including flake.lock even when
    # the dispatcher narrowed it to specific inputs. CHANGED_BASE is shared.
    if [[ ${CHECK_NVIDIA:-} == true ]]; then
        local affected
        run sh/rs/select.sh nvidia "$changed" >"$listed"
        affected=$(<"$listed")
        [[ "$affected" == true || "$affected" == false ]]
        printf 'nvidia=%s\n' "$affected" >>"$GITHUB_OUTPUT"
    fi
    if [[ -n "${CI_STRICT:-}" || -n "$all" || -v "only[gh]" ]] ||
        grep -qE '^(\.github/|sh/gh/|sh/(version|swole-pin)\.py$|version\.json$|sh/dispatch\.d/gh\.sh$)' "$selecting"; then
        run just gh check
    fi
}
check_tooling() { if cached; then task --tag tooling; else run just gh test "$tooling_list"; fi; }
check_bench() {
    run python3 bench/compare.test.py
    run bash sh/local.sh cargo check --locked --package moq-relay --package moq-bench
}
check_quest() { run bash sh/quest.sh check; }
check_moq_sh() { run just infra moq-sh test; }
