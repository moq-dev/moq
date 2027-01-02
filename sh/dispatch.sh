#!/usr/bin/env bash
# Run `just check`, `just fix`, or `just ci` over one resolved branch diff.
# check and ci run CHECK_JOBS lanes of modules at once (default 2 locally, 6 on dedicated CI); 1 runs
# them in order and streams their output. CHECK_MODULES limits the selection to
# the modules it names, or skips those named with a leading `-`, so a gate too
# large for one job splits across several.
# CHECK_FAIL_FAST=1 stops every lane at the first failed module, for the land
# gate, which ejects a failing batch either way and gains nothing from the rest.
# CHECK_PARALLEL_RUST=1 gives each Rust module that builds in a Cargo target
# directory of its own a lane of its own (see parallel=). Concurrent Cargo builds
# oversubscribe fewer cores, so it defaults on with six lanes only on dedicated
# CI runners. Empty turns it off locally.
# CHECK_TIMES=FILE also writes each phase's wall seconds, CPU milliseconds, and
# label there, one per line, ending with the whole run's.
# `--query` prints the selection before CI installs its toolchain and caches.
# A local run skips a `memo` module's phase that last passed in this worktree
# on the same inputs, and in the dev shell runs the modules quest.toml declares
# as its tasks, which skip one that passed on this host on the same inputs;
# CHECK_RERUN=1 runs them anyway. GitHub Actions never skips one.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=workers.sh
source "${BASH_SOURCE[0]%/*}/workers.sh"

# The environment as the caller passed it, for the memo below. Taken first: the
# dev shell exports names such as `name` and `phases` that this script reuses.
inherited=$(export -p)

usage="usage: sh/dispatch.sh check|fix|ci [BASE|--all] [--query]"
action=${1:?$usage}
base=${2:-}
query=${3:-}
if [[ $# == 2 && "$base" == --query ]]; then
    query=--query
    base=
fi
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
# The default shell exports IN_MOQ_DEV_SHELL. Narrow .#rs and .#js shells
# export IN_MOQ_NARROW_SHELL and are admitted when every selected module has
# its tools available. Host toolchains remain an explicit opt-in.
if [[ -z "$query" && -z "${IN_MOQ_DEV_SHELL:-}" && -z "${IN_MOQ_NARROW_SHELL:-}" && -z "${ALLOW_HOST_TOOLCHAIN:-}" && "$OSTYPE" != msys && "$OSTYPE" != cygwin ]]; then
    echo "error: run inside the Nix dev shell ('nix develop' or direnv) so tools match CI" >&2
    echo "       or set ALLOW_HOST_TOOLCHAIN=1 to use the host toolchain anyway" >&2
    exit 1
fi

domains=$(cd "${BASH_SOURCE[0]%/*}" && pwd)/dispatch.d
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
    base=$(bash sh/quest.sh changed --base "$base")
    CHANGED_BASE=$(bash sh/quest.sh changed --merge-base "$base")
    export CHANGED_BASE
    bash sh/quest.sh changed "$CHANGED_BASE" >"$changed"

    # These files hold the selection and the runner every module goes through,
    # so a change to them would otherwise validate none of it. The modules
    # themselves are in sh/dispatch.d/, which selects only its own.
    if grep -qE '^(justfile|sh/(dispatch|quest|workers)\.sh|sh/local\.(sh|ts))$' "$changed"; then
        say "$action: root orchestration changed; running everything." >&2
        all=1
    fi
fi

if [[ "${GITHUB_ACTIONS:-}" == true || "${CHECK_DEDICATED_HOST:-}" == 1 ]]; then
    CHECK_JOBS=${CHECK_JOBS:-6}
    CHECK_PARALLEL_RUST=${CHECK_PARALLEL_RUST-1}
else
    CHECK_JOBS=${CHECK_JOBS:-2}
    CHECK_PARALLEL_RUST=${CHECK_PARALLEL_RUST-}
fi
if [[ -z "${QUEST_WORKERS+x}" ]]; then QUEST_WORKERS=$(moq_workers); fi
export QUEST_WORKERS

# The impact map: each module registers once, in a sh/dispatch.d/ file, in the
# order its lane starts, so the slowest come first. A module is in scope when a
# changed path matches its pattern or its domain file changed; an empty pattern
# is a repository-wide lint that runs on every diff.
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
#   pr=COMMAND      Further restrict diff runs, even on orchestration edits.
#                   Called with the module name, except for --all and explicit
#                   CHECK_MODULES picks. Use pr=false for full-gate checks.
#   flake='...'     The flake.lock root inputs it reads that few modules do,
#                   which select it, and only the modules naming them, when a
#                   flake.lock change moves only such inputs.
#   memo            A local check or ci skips a phase of it that passed before
#                   in this worktree when its inputs, including the relevant
#                   diff, tools, and environment, have not changed (see
#                   memo_key). It is for modules that cost minutes even on a
#                   rerun: Rust's tests, its builds once mbx evicts an idle
#                   worktree's target directory.
#   full='...'      A lint that reads one file at a time checks only the
#                   changed files its pattern matches, unless a path matching
#                   this pattern changed, such as its config, its runner, or the
#                   flake.lock pinning its version, which can move every file's
#                   verdict, and selects the module too. --all and modules
#                   without it check every file.
declare -A scope=() tools=() compiles=([check]="" [fix]="") lane=() alone=() strict=() pr=() memo=() full=() flake=() origin=()
checks=()
fixes=()
module() {
    local name=$1 option each solo=
    scope[$name]=$2
    tools[$name]=
    origin[$name]=sh/dispatch.d/$domain.sh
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
            pr=*) pr[$name]=${option#pr=} ;;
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

# Each domain file registers its modules and defines their runners (see step). A
# change to one selects just the modules it registers, so what is not here
# never widens a run to everything.
for domain in rust proofs js ffi rattle nix gh docs lint; do
    # shellcheck source=/dev/null
    source "$domains/$domain.sh"
done

# CI and the local check share one selection and one lint/test dispatch.
verb=$action
[[ "$verb" != ci ]] || verb=check

modules=("${checks[@]}")
[[ "$action" != fix ]] || modules=("${fixes[@]}")

# CHECK_MODULES names the modules to run, or with a leading `-` those to skip.
declare -A only=() skip=()
for word in ${CHECK_MODULES:-}; do
    name=${word#-}
    names=("$name")
    # `proofs` names every formal proof, all of sh/dispatch.d/proofs.sh.
    if [[ "$name" == proofs ]]; then
        names=()
        for each in "${modules[@]}"; do
            [[ "${origin[$each]}" != sh/dispatch.d/proofs.sh ]] || names+=("$each")
        done
    fi
    if ((${#names[@]} == 0)) || [[ "$name" != proofs && " ${modules[*]} " != *" $name "* ]]; then
        echo "error: CHECK_MODULES names '$name', which $action does not run; pick from: ${modules[*]}" >&2
        exit 2
    fi
    # js_test is js's test phase in a lane of its own, and js_doc owns the
    # static/doc-only paths, so naming or excluding js covers all three.
    if [[ "$name" == js ]]; then
        [[ " ${modules[*]} " != *" js_test "* ]] || names+=(js_test)
        [[ " ${modules[*]} " != *" js_doc "* ]] || names+=(js_doc)
        [[ " ${modules[*]} " != *" js_static "* ]] || names+=(js_static)
    fi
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
moved_inputs=
if [[ -z "$all" ]] && grep -qx 'flake\.lock' "$changed"; then
    moved_inputs=$(python3 sh/flake-inputs.py "$CHANGED_BASE")
    flake_moved=$moved_inputs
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

# True when the module reads a flake.lock input the change moved, alone or with others.
reads_moved_input() {
    local input
    for input in ${flake[$1]-}; do
        [[ " $moved_inputs " != *" $input "* ]] || return 0
    done
    return 1
}

# True when the domain file that registers the module changed.
edited() {
    grep -qxF "${origin[$1]}" "$changed"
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
    if [[ -z "$all" && -n "$pattern" ]] && ! grep -qE "$pattern" "$selecting" && ! reads_moved_input "$module" && ! edited "$module"; then
        continue
    fi
    if [[ "$base" != --all && -v "pr[$module]" && ! -v "only[$module]" ]]; then
        "${pr[$module]}" "$module" || {
            [[ $? == 1 ]] && continue
            echo "error: failed to select $module" >&2
            exit 2
        }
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
    elif [[ "${IN_MOQ_NARROW_SHELL:-}" == js && "$module" == audio_properties ]]; then
        selected+=("$module")
    elif [[ -n "${IN_MOQ_NARROW_SHELL:-}" && -z "${IN_MOQ_DEV_SHELL:-}" &&
        (-n "${scope[$module]}" || -v "only[$module]") ]]; then
        echo "error: narrow .$IN_MOQ_NARROW_SHELL dev shell is missing tools for $module: ${absent[*]}" >&2
        exit 1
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
# shellcheck disable=SC2034 # sh/dispatch.d/ reads it.
[[ -z "$all" ]] || rs_list=--all

# large_files diffs against the same base, or checks every file.
large_base=$base
# shellcheck disable=SC2034 # sh/dispatch.d/ reads it.
[[ -z "$all" ]] || large_base=--all

# Pass only JS-impacting paths, so an unrelated quest or Rust file does not
# turn a narrow package selection into the shared-input fallback.
js_list=--all
if [[ -z "$all" ]]; then
    grep -E "(${scope[js]})|(${scope[js_doc]})" "$selecting" >"$js_changed" || true
    # shellcheck disable=SC2034 # sh/dispatch.d/ reads it.
    js_list=$js_changed
fi

# Likewise for the tooling tests, which run every test for a path no
# test names (see sh/gh/tooling-tests.py).
tooling_list=--all
if [[ -z "$all" ]]; then
    grep -E "${scope[tooling]}" "$selecting" >"$tooling_changed" || true
    # shellcheck disable=SC2034 # sh/dispatch.d/ reads it.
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
    [[ -n "$all" || ! -v "full[$1]" ]] || grep -qE "${full[$1]}" "$selecting" || edited "$1"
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

# One phase of one module: its domain file's `PHASE_MODULE` function, or else
# `just MODULE PHASE`. A runner runs every command through `run`, and may use
# rs_list, js_list, tooling_list, large_base, and `files`' $listed. The bindings
# run their tests in their check; rs and py test right after it, in the same
# lane. Locally, the modules quest.toml declares run as its tasks; a lint that
# checks only the diff's files (see whole) runs directly, as it costs less than
# a cache lookup.
step() {
    # shellcheck disable=SC2034 # sh/dispatch.d/ reads it.
    local listed=$logs/$2.files
    if [[ "$1" == check && -v "full[$2]" ]] && cached && whole "$2"; then
        task --only "$2"
    elif declare -F "$1_$2" >/dev/null; then
        "$1_$2"
    else
        run just "$2" "$1"
    fi
}

# Lanes run at most this many at a time. fix stays serial: its fixers rewrite
# files the others read, such as taplo under `cargo clippy --fix`.
limit=${CHECK_JOBS:-2}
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

# Selection patterns cover direct Rust reads (see select.test.py). Add the
# runner itself and the workspace lints' inputs. Bun interop is opt-in.
# Unclassified phases keep the whole tree and CI_STRICT in their key.
memo_inputs() {
    local phase=$1 module=$2
    pattern=.
    keep_strict=1
    case "$module" in
        rs | rs_doc | rs_lint_targets | rs_minimal | rs_snippets | rs_cross | rs_send_depth)
            pattern="${scope[rs]}"'|^(justfile$|sh/(dispatch\.sh|dispatch\.d/rust\.sh|jq\.sh|quest\.sh|workers\.sh)$)'
            keep_strict=
            case "$module" in
                rs_snippets | rs_cross | rs_send_depth) pattern+="|${scope[$module]}" ;;
                rs)
                    if [[ "$phase" == check ]]; then
                        keep_strict=1
                        # xtask jobs lint also checks the workflow target list,
                        # protocol registries and binding stats documentation.
                        pattern+='|^(sh/(xtask|checks\.sh|protocol-registry\.py)$|deny\.toml$|\.github/workflows/|drafts/|doc/lib/[^/]+/index\.md$|flake\.(nix|lock)$)'
                    else
                        keep_strict=$(bash sh/rs/select.sh test-strict "$rs_list")
                    fi
                    ;;
            esac
            ;;
    esac
}

# Capture tracked and new files, modes and deletions without touching the
# real index. Start with its stat cache so git needn't rehash unchanged files.
snapshot_for() (
    set -e
    local filter=$1 index
    index=$(mktemp "$logs/index.XXXXXX")
    trap 'rm -f "$index" "$index.paths"' EXIT
    # Git rehashes a file edited in the second the index was written, which it
    # tells from the index's own time.
    cp -p "$(git rev-parse --git-path index)" "$index"
    export GIT_INDEX_FILE=$index
    # A file that became a directory, or the reverse, conflicts with its old entry.
    git diff-files -z --name-only --diff-filter=D | git update-index --force-remove -z --stdin
    git ls-files -z --cached --others --exclude-standard >"$index.paths"
    git rm -r --cached -f --ignore-unmatch -- quest/ >/dev/null
    # Either stage can legitimately select no paths. Keep real errors visible to pipefail.
    paths() {
        local status=0
        grep -z "$@" || status=$?
        ((status <= 1)) || return "$status"
    }
    paths -Ev "$filter" "$index.paths" | git update-index --force-remove -z --stdin
    paths -E "$filter" "$index.paths" | paths -v '^quest/' | git update-index --add --remove -z --stdin
    git write-tree
)

# The same scope filters both the tree and the diff that selects crates.
# Every exported variable counts except the shell's, systemd's, `quest gate`'s,
# and agent-harness per-run bookkeeping, the dispatcher's own CHECK_* controls,
# NEXTEST_NO_FAIL_FAST, and the default/ci NEXTEST_PROFILE values (which only
# change timeouts or output, never test coverage; other profiles such as sweep
# stay distinct). Only phases that can branch on CI_STRICT keep it.
# Ignored files are left out: what they hold, such as node_modules, follows from
# tracked ones like bun.lock.
memo_key() (
    set -e
    local phase=$1 module=$2 tree=$3 ignore=
    [[ -n "${strict_keys["$phase $module"]}" ]] || ignore='CI_STRICT|'
    {
        echo "$phase $module $tree ${all:+all}"
        # The base's lockfiles narrow the selection too, beyond the changed paths.
        [[ -n "$all" ]] || {
            echo "$CHANGED_BASE"
            grep -Ev '^quest/' "$selecting" | grep -E "${patterns["$phase $module"]}" || [[ $? == 1 ]]
        }
        grep -Ev '^declare -x (('"$ignore"'PWD|OLDPWD|SHLVL|_|INVOCATION_ID|JOURNAL_STREAM|SYSTEMD_EXEC_PID|MANAGERPID|CHECK_[A-Za-z0-9_]*|QUEST_GATE_[A-Za-z0-9_]*|CPU_PRESSURE_[A-Za-z0-9_]*|ANTIGRAVITY_SOURCE_METADATA|NEXTEST_NO_FAIL_FAST)(=|$)|NEXTEST_PROFILE(="(default|ci)?")?$)' <<<"$inherited"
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
            if [[ -n "$key" ]] && after=$(snapshot_for "${patterns["$phase $module"]}") && after=$(memo_key "$phase" "$module" "$after") &&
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
# read and write passes. CHECK_RERUN=1 only writes one, and any local failure
# forgets the pass of that phase so a flaky failure is never skipped.
memo_dir=
declare -A keys=() patterns=() strict_keys=() snapshots=()
if [[ -z "${GITHUB_ACTIONS:-}" ]]; then
    for module in "${selected[@]}"; do
        [[ -v "memo[$module]" ]] || continue
        memo_dir=$(git rev-parse --path-format=absolute --git-path moq-check)
        [[ "$verb" == check ]] || break
        phases_of "$module"
        for phase in "${phases[@]}"; do
            memo_inputs "$phase" "$module"
            patterns["$phase $module"]=$pattern
            strict_keys["$phase $module"]=$keep_strict
            if [[ ! -v "snapshots[$pattern]" ]]; then snapshots[$pattern]=$(snapshot_for "$pattern"); fi
            keys["$phase $module"]=$(memo_key "$phase" "$module" "${snapshots[$pattern]}")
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
