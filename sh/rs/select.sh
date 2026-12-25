#!/usr/bin/env bash
# Run `just rs check|check-test|lint|fix|test` on the crates a diff touches,
# plus their dependents. `platform` is the Windows and macOS compile on those
# hosts, `cross` lints for both from any host, and `send-depth` proves the
# selected crates that sh/rs/send-depth.sh covers.
#
# Usage: sh/rs/select.sh check|check-test|lint|fix|test|sweep|platform|cross|send-depth|nvidia LISTFILE|--all
#
# LISTFILE holds the changed paths, one per line. `--all` is the whole
# workspace, as is a change to anything every crate is built or tested by. A
# root Cargo.toml or Cargo.lock change selects the crates it reaches when
# CHANGED_BASE names the commit the list is diffed from, else everything.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"

usage="usage: sh/rs/select.sh check|check-test|lint|fix|test|sweep|platform|cross|send-depth|nvidia LISTFILE|--all"
action=${1:?$usage}
list=${2:?$usage}

cd "$(git rev-parse --show-toplevel)"

# Print `ALL`, nothing (no crate affected), or cargo package ids.
select_packages() {
    # The flake pins the cross toolchain, zig, and send-depth's nightly.
    if [[ "$action" =~ ^(cross|send-depth)$ && -f "$list" ]] && grep -qE '^flake\.(nix|lock)$' "$list"; then
        echo ALL
        return
    fi
    if [[ "$action" == send-depth && -f "$list" ]] && grep -qx 'sh/rs/send-depth\.sh' "$list"; then
        echo ALL
        return
    fi
    if [[ "$list" == --all ]] || grep -qE '^(\.cargo/.*|sh/local\.(sh|ts)|clippy\.toml|rust-toolchain\.toml|rs/justfile|sh/rs/(select|platform|cross-lint|zig-(cc|c\+\+|ar)|nextest)\.sh|sh/rs/lock-seeds\.py|\.config/(nextest|hakari)\.toml)$' "$list"; then
        echo ALL
        return
    fi

    # The root manifest and lockfile seed the crates their change reaches
    # (sh/rs/lock-seeds.py), diffed from CHANGED_BASE, the commit the list is
    # diffed from (sh/dispatch.sh sets it). Without one, every crate.
    # The workspace's own lints (bans, hakari) run only
    # beside a crate, so a root manifest or lockfile change that selects none
    # still selects every crate.
    local lock_seeds='' lockfile=''
    if grep -qxE 'Cargo\.(toml|lock)' "$list"; then
        lockfile=1
        if [[ -z "${CHANGED_BASE:-}" ]]; then
            echo ALL
            return
        fi
        lock_seeds=$(python3 sh/rs/lock-seeds.py "$CHANGED_BASE")
        if [[ "$lock_seeds" == ALL ]]; then
            echo ALL
            return
        fi
    fi

    # `--no-deps` keeps this to workspace members and off the network.
    local metadata
    metadata=$(cargo metadata --format-version 1 --no-deps)

    # The separator is normalized first so Windows paths split too.
    metadata=$(jq --binary '.workspace_root |= gsub("\\\\"; "/") | .packages |= map(.manifest_path |= gsub("\\\\"; "/"))' <<<"$metadata")

    local seeds targets readers edges selected
    # A crate's `benches/`, `tests/`, and `examples/` build only its own
    # targets, which no other crate can depend on, so a change there selects
    # that crate alone rather than every dependent, unless its library reads
    # the file (sh/rs/reads.sh lists those reads too).
    # Its proofs (`verify*/`) and top-level Markdown build nothing, so they select
    # it only through a read, such as kio's README in its docs. Rust sources and
    # manifests among them still count as the library's.
    # A crate that reads a file outside itself, such as a fixture, a script its
    # tests run, or another crate's bench module, is a seed when that file
    # changes, or only a target change when the reading source is one of its
    # targets or a `test`/`tests` module, always `cfg(test)`, in its library.
    # sh/rs/reads.sh lists the reads as globs, made regexes here. A read is followed through the files it reads: a change to a module that an
    # included module includes in turn reaches the crate at the top.
    readers=$(bash sh/rs/reads.sh | jq --binary -nrR --rawfile list "$list" '
        def escape: gsub("(?<c>[.+?^$()\\[\\]{}|\\\\])"; "\\\(.c)");
        def regex: split("**/") | map(split("**") | map(split("*") | map(escape) | join("[^/]*")) | join(".*"))
            | "^\(join("(.*/)?"))(/.*)?$";
        [inputs | capture("^(?<crate>rs/[^ ]+) (?<glob>[^ ]*) (?<file>.*):[0-9]+$") | .regex = (.glob | regex)] as $reads
        | def hit($paths): [$reads[] | select(.regex as $regex | any($paths[]; test($regex)))];
          def changed: (. + [hit(.)[].file] | unique) as $more | if $more == . then . else $more | changed end;
        ($list | split("\n") | map(select(. != "")) | unique | changed) as $paths
        | hit($paths)[]
        | "\(.crate) \(.file)"')
    # Each changed path, and each source reading one, belongs to the crate whose
    # directory is its deepest prefix, so a nested crate such as kio-macros (at
    # rs/kio/macros) owns its own files. Prints `<crate> target|library`, or
    # nothing for a proof or doc.
    local owned
    owned=$(jq --binary -r --rawfile list "$list" --arg readers "$readers" '
        (.workspace_root | sub("/?$"; "/")) as $root
        | [.packages[] | {name, dir: (.manifest_path | ltrimstr($root) | rtrimstr("Cargo.toml"))}]
        | sort_by(-(.dir | length)) as $crates
        | ($readers | split("\n") | map(select(. != "") | split(" ")
            | select(.[0] + "/" as $dir | any($crates[]; .dir == $dir)) | .[1])) as $sources
        | ($list | split("\n") | map(select(. != "") | {path: ., reads: false})) + ($sources | map({path: ., reads: true}))
        | .[]
        | . as {$path, $reads}
        | first($crates[] | select(.dir as $dir | $path | startswith($dir))) // empty
        | .name as $name
        | .dir as $dir
        | ($path | ltrimstr($dir))
        | if test("^(benches|tests|examples)/") or ($reads and test("^src/(.*/)?tests?(/|\\.rs$)")) then "\($name) target"
          elif test("^(verify[^/]*/|[^/]*\\.md$)") and (test("\\.(rs|toml|lock)$") | not) then empty
          else "\($name) library" end' <<<"$metadata")
    targets=$(sed -n 's/ target$//p' <<<"$owned" | sort -u)
    # A target can also sit outside its crate, as moq-interop's clients
    # under test/interop/clients/rust/ do, so a change in the directory of a
    # target's root file, which holds that file's modules, seeds its crate.
    # Cargo leaves the manifest's `..` in `src_path`, so they are resolved here.
    # sh/dispatch.sh's `rs` scope must match those directories too; the
    # selector's tests check that.
    seeds=$({
        sed -n 's/ library$//p' <<<"$owned"
        [[ -z "$lock_seeds" ]] || printf '%s\n' "$lock_seeds"
        # The proof that kuic's receive loop drops no decoded frame whole runs with kuic.
        sed -n 's|^sh/rs/frame-drop\.sh$|kuic|p' "$list"
        # The gate compiles the C fixtures and doc samples against libmoq's header.
        sed -nE 's#^(sh/rs/c-tests\.sh|doc/lib/c/.*|doc/lib/samples\.sh)$#libmoq#p' "$list"
        # The fuzz/ harness's shims sit in a directory named after the crate they fuzz,
        # and its manifest builds them all; the crate's lint checks and resolves them.
        sed -nE 's#^fuzz/fuzz_targets/([^/]+)/.*#\1#p' "$list"
        if grep -qx 'fuzz/Cargo\.toml' "$list"; then ls fuzz/fuzz_targets; fi
        jq --binary -r --rawfile list "$list" '
            def resolve: gsub("\\\\"; "/") | reduce split("/")[] as $s ([];
                if $s == ".." then .[:-1] elif $s == "." then . else . + [$s] end) | join("/");
            ($list | split("\n") | map(select(. != ""))) as $paths
            | ((.workspace_root | resolve) + "/") as $root
            | .packages[]
            | (.manifest_path | split("/")) as $p
            | ($p[:-1] | join("/") + "/") as $crate
            | select(any(.targets[].src_path | resolve | select(startswith($crate) | not)
                    | ltrimstr($root) | sub("[^/]*$"; ""); . as $dir | any($paths[]; startswith($dir))))
            | .name' <<<"$metadata"
    } | sort -u)
    edges=$(jq --binary -r '.packages[] | .name as $name | .dependencies[] | "\($name) \(.name) \(.kind // "normal")"' <<<"$metadata")

    # A library is rebuilt when a normal or build dependency changed, so walk
    # those edges backwards until the selection stops growing. A dev-dependency
    # reaches only the tests of the crate that takes it, whose library and
    # dependents stay as they were, so it selects that crate and stops there.
    # Test the value, not the key: awk creates a key on every `want[dep[i]]`
    # read. The id lookup below drops names that are not workspace crates, such
    # as a seed from `rs/AGENTS.md`. The seeds go through the environment
    # because BSD awk (macOS) rejects a newline in a `-v` value.
    selected=$(SEEDS="$seeds" awk '
		BEGIN { split(ENVIRON["SEEDS"], s, "\n"); for (i in s) want[s[i]] = 1 }
		{ pkg[NR] = $1; dep[NR] = $2; dev[NR] = $3 == "dev" }
		END {
			do {
				grew = 0
				for (i = 1; i <= NR; i++)
					if (!dev[i] && want[dep[i]] && !want[pkg[i]]) { want[pkg[i]] = 1; grew = 1 }
			} while (grew)
			for (i = 1; i <= NR; i++) if (dev[i] && want[dep[i]]) tests[pkg[i]] = 1
			for (name in want) if (want[name]) print name
			for (name in tests) print name
		}
	' <<<"$edges")
    selected=$(printf '%s\n%s\n' "$selected" "$targets" | sed '/^$/d' | sort -u)

    if [[ -z "$selected" ]]; then
        [[ -z "$lockfile" ]] || echo ALL
        return 0
    fi

    # Cargo's own package ids, not bare names: a workspace crate that is also
    # pulled from crates.io (kio) makes `--package kio` ambiguous, and cargo
    # refuses before compiling anything.
    local pkg_flags
    pkg_flags=$(jq --binary -r --arg selected "$selected" '
		($selected | split("\n")) as $want
		| .packages[]
		| select(.name as $name | $want | index($name) != null)
		| "--package \(.id)"
	' <<<"$metadata" | sort -u | tr '\n' ' ')
    if [[ -z "$pkg_flags" ]]; then
        [[ -z "$lockfile" ]] || echo ALL
        return 0
    fi
    printf '%s\n%s\n' "$pkg_flags" "$(printf '%s\n' "$seeds" | tr '\n' ' ')"
}

# A command substitution clears -e, so a failing jq inside selection would
# otherwise print a partial selection. Restore it there; Bash 4.4's
# `inherit_errexit` would too, but macOS ships Bash 3.2.
selection=$(
    set -e
    select_packages
)
packages=${selection%%$'\n'*}
if [[ "$selection" == *$'\n'* ]]; then
    seed_names=${selection#*$'\n'}
else
    seed_names=
fi

# The crate names behind cargo package ids: `path+file://<dir>#<name>@<version>`,
# or `path+file://<dir>#<version>` for a directory named after its crate.
id_names() {
    tr ' ' '\n' | sed -nE -e 's|.*#([^@#]+)@.*|\1|p' -e t -e 's|.*/([^/#]*)#.*|\1|p' | sort -u | tr '\n' ' '
}

names=$(id_names <<<"$packages")

# True when the selection includes a crate whose whole name matches the
# pattern. `grep -w` would not do: `-` ends a word, so `moq-net` would match
# `moq-net-tests`.
wants() {
    [[ "$packages" == ALL ]] || grep -qxE "$1" <<<"${names// /$'\n'}"
}

if [[ "$action" == nvidia ]]; then
    if wants '(moq-video|moq-transcode)' || grep -qxE '(flake\.(lock|nix)|nix/.*|sh/rs/nvidia\.sh|\.github/actions/rust-cache/.*|\.github/workflows/queue(-nvidia|-build)?\.yml)' "$list"; then
        echo true
    else
        echo false
    fi
    exit 0
fi

# True when the diff directly seeded a crate whose whole name matches the
# pattern (or selected ALL).
seeded() {
    [[ "$packages" == ALL ]] || grep -qxE "$1" <<<"${seed_names// /$'\n'}"
}

# The crates whose source or manifest names a platform: a cfg on the OS,
# family, environment, vendor, or architecture, an OS-specific module of `std`
# or Tokio, a Unix socket, a system bindings crate, a build script reading the
# target, or a target-specific dependency. An unguarded use counts too: that is
# the error the cross lint is there to find.
# Target pointer width and endianness are left out: the host and both cross
# targets are 64-bit little-endian.
platform_crates() {
    local files rc=0
    files=$(git grep --untracked -lE \
        'target_(os|family|env|vendor|arch)([^a-z_]|$)|cfg(_attr)?!?\((.*[^a-z_:])?(unix|windows)([^a-z_]|$)|^[[:space:]]*(unix|windows)[[:space:]]*[,)]|std::os::|CARGO_CFG_TARGET_|^\[target\.([^.]*-|.*(unix|windows|target_))|signal::(\{.*)?(unix|windows)|Unix(Stream|Listener|Datagram)|(^|[^[:alnum:]_])(libc|nix|rustix|windows_sys)::|^(\[.*dependencies\.)?(libc|nix|rustix|windows(-[a-z]+)*)([[:space:]]*=|[].])' \
        -- 'rs/*.rs' 'rs/*/Cargo.toml') || rc=$?
    ((rc <= 1)) || return "$rc"
    cut -d/ -f2 <<<"$files" | sort -u
}

# The `package/feature` pairs named by `required-features` on the targets of
# the crates in $1 (every crate under ALL). Cargo skips a target whose
# required features are off without a word. $2 is `tests` for tested targets
# (`.test`), `bins-examples` for `--bins --examples`, or `all` for `--all-targets`.
required_features() {
    cargo metadata --locked --format-version 1 --no-deps | jq --binary -r --arg names "$1" --arg all "$packages" --arg which "$2" '
        ($names | split(" ") | map(select(. != ""))) as $want
        | .packages[]
        | select($all == "ALL" or (.name as $n | $want | index($n) != null))
        | .name as $name
        | .targets[]
        | select(
            $which == "all"
            or ($which == "tests" and .test)
            or ($which == "bins-examples" and any(.kind[]; . == "bin" or . == "example"))
        )
        | (.["required-features"] // [])[]
        | "\($name)/\(.)"' | LC_ALL=C sort -u | tr '\n' ' '
}

# Cargo unifies workspace features even when a selected package reaches a
# dependency through another workspace member. Recreate that union from the
# full metadata resolution and pass qualified features to a narrowed build.
workspace_features() {
    local selected_names="$1" requested="$2"
    cargo metadata --locked --format-version 1 --features "$requested" | jq --binary -r \
        --arg names "$selected_names" '
        ($names | split(" ") | map(select(. != ""))) as $want
        | .packages as $packages | .workspace_root as $root
        | [$packages[] | select(.name as $n | $want | index($n)) | .id] as $selected
        | (.resolve.nodes // []) as $nodes
        | def walk($ids):
            ([$nodes[] | select(.id as $id | $ids | index($id)) | (.deps // [])[]?.pkg] | unique) as $next
            | (($ids + $next) | unique) as $all
            | if ($all | length) == ($ids | length) then $all else walk($all) end;
          (walk($selected)) as $closure
        | $nodes[] | select(.id as $id | $closure | index($id)) | .id as $id
        | ($packages[] | select(.id == $id and (.manifest_path | startswith($root))) | .name) as $name
        | (.features // [])[] | "\($name)/\(.)"' | sort -u
}

# Prints Cargo arguments (`--package <id>`, `--bench <name>`, `--example <name>`,
# and optional `--features <list>`) for every bench and example target of the
# selected crates in $1 (every crate under ALL), one argument per line,
# or nothing when no selected crate defines a bench or example. Naming targets
# explicitly avoids `--benches`'s implicit `lib --test` compile on every crate.
# Features are bare names, which Cargo enables on each selected package that has
# them, since a qualified `moq-uring/_fuzz` is refused under `--package` on macOS.
lint_target_args() {
    cargo metadata --locked --format-version 1 --no-deps | jq --binary -r --arg names "$1" --arg all "$packages" '
        ($names | split(" ") | map(select(. != ""))) as $want
        | [
            .packages[]
            | select($all == "ALL" or (.name as $n | $want | index($n) != null))
            | . + {be: [.targets[] | select(.kind // [] | any(. == "bench" or . == "example"))]}
            | select(.be | length > 0)
        ] as $pkgs
        | if ($pkgs | length) == 0 then empty else
            ($pkgs | map(.id) | unique | .[] | ("--package", .)),
            ([$pkgs[].be[] | select(.kind // [] | index("bench")) | .name] | unique | .[] | ("--bench", .)),
            ([$pkgs[].be[] | select(.kind // [] | index("example")) | .name] | unique | .[] | ("--example", .)),
            ([$pkgs[].be[] | (.["required-features"] // [])[]] | unique | if length > 0 then ("--features", join(" ")) else empty end)
        end'
}

# Prints `true` when any selected crate in $1 (or any crate under ALL)
# has a library target, else `false`. `cargo clippy --lib` fails on a selection
# of bin-only crates, such as moq-cli, rather than skipping them.
has_lib() {
    cargo metadata --locked --format-version 1 --no-deps | jq --binary -r --arg names "$1" --arg all "$packages" '
        ($names | split(" ") | map(select(. != ""))) as $want
        | any(
            .packages[];
            ($all == "ALL" or (.name as $n | $want | index($n) != null))
            and any(.targets[]; .kind // [] | any(. == "lib" or . == "rlib" or . == "dylib" or . == "cdylib" or . == "staticlib" or . == "proc-macro"))
        )'
}

case "$packages" in
    "")
        echo "rs: no crates affected; skipping."
        exit 0
        ;;
    ALL) echo "rs: selecting the workspace" ;;
    *) echo "rs: selecting $names" ;;
esac

# Selection and empty crate sets stay outside admission. The paths are
# root-relative because the `cd` above invalidates a relative `$0`.
if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash sh/local.sh bash sh/rs/select.sh "$@"
fi

workspace=(--workspace)
if [[ "$packages" == ALL ]]; then
    flags=("${workspace[@]}")
else
    # Space-separated `--package <id>` pairs; ids contain no spaces.
    # shellcheck disable=SC2206
    flags=($packages)
fi

case "$action" in
    check | check-test | lint)
        fail=0
        # The isolated feature builds stay out of the gate, `no-async`,
        # `net-fuzz`, and `media-defaults` among them: each recompiles moq-net or
        # the media crates in a shape nothing else shares. The Features workflow
        # runs them nightly (`just rs features`), and queue-build.yml on `release`.
        just rs "$action" "${flags[@]}" || fail=1
        # Lint benches and examples in check mode (no codegen or linking) by
        # naming their targets explicitly, so Cargo does not re-check every
        # crate's `lib --test` unit suite before `test` builds it.
        if [[ "$fail" -eq 0 && ("$action" == lint || "$action" == check-test) ]]; then
            target_args=$(
                set -e
                lint_target_args "$names"
            ) || fail=1
            if [[ "$fail" -eq 0 && -n "$target_args" ]]; then
                mapfile -t target_flags <<<"$target_args"
                just rs lint-targets "${target_flags[@]}" || fail=1
            fi
        fi
        # Device code behind the off-by-default `capture` feature. check-test
        # lints it through the test build, as for the default features.
        if [[ "$fail" -eq 0 && "$action" != lint ]] && wants '(moq-video|moq-audio)'; then
            if [[ "$action" == check-test ]]; then just rs capture-test || fail=1; else just rs capture || fail=1; fi
        fi
        # kuic's receive loop drops no decoded `Frame` outside unwinding, a MIR
        # property that its dependencies can change too (a field gaining drop glue).
        # Under CI_STRICT (`just ci` and the merge queue), like `cargo doc`, so a
        # local `just check` stays lean.
        # Matched as a whole name, since `wants` takes `kuic-sock` for kuic.
        if [[ "$fail" -eq 0 && "$action" == lint && -n "${CI_STRICT:-}" ]] && [[ "$packages" == ALL || " $names" == *" kuic "* ]]; then
            just rs frame-drop || fail=1
        fi
        # Every C caller still matches libmoq's generated header. rs/libmoq/build.rs
        # generates moq.h from rs/libmoq/src alone, so transitive upstream edits
        # cannot alter the header (and `test rs` still compiles libmoq against them).
        if [[ "$fail" -eq 0 && "$action" == lint ]] && seeded libmoq; then just rs c-tests --syntax || fail=1; fi
        # moq-cli's media tasks are behind `play`; only check-test runs tests.
        if [[ "$fail" -eq 0 && "$action" == check-test ]] && wants moq-cli; then just rs play || fail=1; fi
        # kuic's suite again on the many-path route, matched as a whole name, since `wants` takes
        # `kuic-sock` for kuic.
        if [[ "$fail" -eq 0 && "$action" == check-test ]] && [[ "$packages" == ALL || " $names" == *" kuic "* ]]; then
            KUIC_TEST_MAX_PATHS=4 just rs test --no-tests=pass "${flags[@]}" -E 'package(=kuic) & kind(lib)' || fail=1
        fi
        exit "$fail"
        ;;
    fix)
        just rs fix "${flags[@]}"
        ;;
    test | sweep)
        # One build for every selection: the whole workspace with the full
        # build's features, narrowed only in which tests run. Cargo names features
        # of selected crates alone, so a selection's dependencies otherwise
        # compile with whatever features its crates unify (cargo-hakari unifies
        # third-party features, not workspace ones), keying moq-net and everything
        # above it apart from the full build and missing the cache it filled. A
        # selection's dependency closure holds most of the workspace anyway.
        # The device and runtime features only add code, so every test still runs.
        build=("${workspace[@]}")
        # moq-gst links GStreamer via pkg-config, which a host outside the dev
        # shell may lack; it adds no feature to any other crate.
        if [[ "$action" == sweep ]] || ! wants moq-gst; then build+=(--exclude moq-gst); fi
        # CI keeps Cargo's per-crate build timings, which queue-build.yml uploads.
        timings=()
        [[ "${GITHUB_ACTIONS:-}" != true ]] || timings=(--timings)
        features=(moq-video/capture moq-video/openh264 moq-audio/capture moq-audio/playback moq-audio/filter moq-cli/play moq-cli/openh264 moq-relay/test-support)
        # moq-net's own dev-dependency leaves `async` off so `just rs no-async`
        # still builds without it, yet most of its integration tests open with
        # `#![cfg(feature = "async")]`, so a test-only diff would compile them away.
        features+=(moq-net/async)
        # Cargo skips a target whose `required-features` are off without a word,
        # and a crate alone in the selection (such as moq-boy, whose one target
        # is its binary) has no dependent to turn them on. Turn on every one
        # named by a tested target; benches and examples are linted in check
        # mode during `lint` instead of linked here.
        required=$(
            set -e
            packages=ALL required_features "" tests
        )
        for feature in $required; do
            [[ " ${features[*]} " == *" $feature "* ]] || features+=("$feature")
        done
        if [[ "$packages" != ALL ]]; then
            resolved_features=$(workspace_features "$names" "${features[*]}")
            while read -r feature; do
                [[ -z "$feature" ]] || features+=("$feature")
            done <<<"$resolved_features"
            build=("${flags[@]}")
        fi
        build+=(--features "${features[*]}")
        if [[ "$action" == sweep ]]; then
            sim=$(python3 sh/rs/sweep.py)
            # Keep both schedules and every reproducer in the log even on failure.
            status=0
            for schedule in random pct; do
                echo "rs: KIO_SIM_SCHEDULE=$schedule KIO_SIM_PROBE=1"
                KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=$schedule just rs test "${build[@]}" --no-fail-fast -E "$sim" || status=1
            done
            exit "$status"
        fi
        run=()
        if [[ "$packages" != ALL ]]; then
            filter=
            for name in $names; do filter+="${filter:+ | }package(=$name)"; done
            # A selection can hold nothing testable, and nextest exits 4 on
            # that; the whole workspace finding none really is wrong.
            run=(--no-tests=pass -E "$filter")
        fi
        just rs test "${build[@]}" ${run[@]+"${run[@]}"} ${timings[@]+"${timings[@]}"}
        # kuic's suite again on the many-path route, from the same build.
        if [[ "$packages" == ALL || " $names" == *" kuic "* ]]; then
            KUIC_TEST_MAX_PATHS=4 just rs test "${build[@]}" -E 'package(=kuic) & kind(lib)'
        fi
        ;;
    send-depth)
        # The crates sh/rs/send-depth.sh proves; select.test.py keeps the two lists equal.
        crates=()
        for crate in moq-net moq-tokio moq-relay moq-hls moq-watch moq-ffi moq-audio; do
            if wants "$crate"; then crates+=("$crate"); fi
        done
        if ((${#crates[@]} == 0)); then
            echo "rs: no spawned futures affected; skipping."
            exit 0
        fi
        just rs send-depth "${crates[@]}"
        ;;
    platform | cross)
        # The cross lint covers only the selected crates that name a platform,
        # where a macOS- or Windows-only error can hide, and compiles the
        # libraries they depend on. The nightly native lanes build the rest.
        if [[ "$action" == cross ]]; then
            if [[ "$packages" == ALL ]]; then
                packages=$(cargo metadata --locked --format-version 1 --no-deps | jq --binary -r '.packages[] | "--package \(.id)"' | tr '\n' ' ')
            fi
            platform=" $(
                set -e
                platform_crates | tr '\n' ' '
            ) "
            kept=()
            # platform_crates names directories under rs/, so a nested crate such
            # as kio-macros goes with its parent's.
            for id in $packages; do
                dir=${id%%#*}
                dir=${dir##*/rs/}
                [[ "$id" == --package || "$platform" != *" ${dir%%/*} "* ]] || kept+=(--package "$id")
            done
            packages=${kept[*]-}
            names=$(id_names <<<"$packages")
            echo "rs: cross-linting the crates that name a platform: ${names:-none}"
        fi
        # moq-gst links GStreamer via pkg-config, which neither the runners nor
        # a cross build have.
        if [[ "$packages" == ALL ]]; then
            flags+=(--exclude moq-gst)
        else
            flags=()
            for id in $packages; do
                [[ "$id" == --package || "$id" == */moq-gst#* ]] || flags+=(--package "$id")
            done
            if ((${#flags[@]} == 0)); then
                echo "rs: no crates affected; skipping."
                exit 0
            fi
        fi
        # `play` and `capture` are off by default and turn on the device and
        # render code in moq-video, moq-audio, and the cli. The Linux sound
        # server flags ride along to prove they compile away elsewhere. Only
        # when moq-cli is selected, since cargo rejects a feature of a package
        # outside the selection; a change to anything they reach selects
        # moq-cli anyway.
        features=()
        if wants moq-cli; then features+=(moq-cli/play moq-cli/capture moq-cli/pipewire moq-cli/pulseaudio); fi
        # Cargo skips a target whose required features are off, such as moq-boy's
        # binary without `openh264`, so turn those on for the selected crates,
        # as the test build does. cross-lint.sh builds no test or bench, so it
        # leaves off the features only those need. moq-gst is never built here.
        if [[ "$action" == cross ]]; then built=bins-examples; else built=all; fi
        building=$(tr ' ' '\n' <<<"$names" | grep -vx moq-gst | tr '\n' ' ' || true)
        required=$(
            set -e
            required_features "$building" "$built"
        )
        for feature in $required; do
            [[ "$feature" == moq-gst/* || " ${features[*]-} " == *" $feature "* ]] || features+=("$feature")
        done
        if ((${#features[@]})); then flags+=(--features "${features[*]}"); fi
        if [[ "$action" == cross ]]; then
            # cross-lint.sh adds the bin and example targets.
            has_lib=$(
                set -e
                has_lib "$building"
            )
            if [[ "$has_lib" == true ]]; then flags+=(--lib); fi
            sh/rs/cross-lint.sh "${flags[@]}"
        else
            cargo check --locked "${flags[@]}" --all-targets
        fi
        ;;
    *)
        echo "$usage" >&2
        exit 2
        ;;
esac
