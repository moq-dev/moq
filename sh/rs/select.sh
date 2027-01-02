#!/usr/bin/env bash
# Run `just rs check|check-test|lint|fix|test` on the crates a diff touches,
# plus their dependents. `platform` is the Windows and macOS compile on those
# hosts, `cross` lints for both from any host, and `send-depth` proves the
# selected crates that sh/rs/send-depth.sh covers. `minimal` checks each library
# crate alone without its default features.
#
# Usage: sh/rs/select.sh check|check-test|lint|lint-targets|doc|fix|test|sweep|platform|cross|send-depth|minimal|nvidia|test-strict LISTFILE|--all
#
# LISTFILE holds the changed paths, one per line. `--all` is the whole
# workspace, as is a change to anything every crate is built or tested by, such
# as rs/justfile but not rs/manual.just, whose recipes the gate never runs. A
# root Cargo.toml or Cargo.lock change selects the crates it reaches when
# CHANGED_BASE names the commit the list is diffed from, else everything.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"

usage="usage: sh/rs/select.sh check|check-test|lint|lint-targets|doc|fix|test|sweep|platform|cross|send-depth|minimal|nvidia|test-strict LISTFILE|--all"
action=${1:?$usage}
list=${2:?$usage}

cd "$(git rev-parse --show-toplevel)"

# Direct invocations enter the managed shell before touching Cargo. The
# supervised invocation below then captures one metadata snapshot for all
# package, feature, target, and platform helpers.
if [[ "$action" != test-strict && "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash sh/local.sh bash sh/rs/select.sh "$@"
fi

metadata=$(cargo metadata --locked --format-version 1 --no-deps)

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
    if [[ "$list" == --all ]] || grep -qE '^(\.cargo/.*|sh/local\.(sh|ts)|clippy\.toml|\.rustfmt\.toml|rust-toolchain\.toml|rs/justfile|sh/rs/(select|platform|cross-lint|zig-(cc|c\+\+|ar)|nextest)\.sh|rs/workspace-features/.*|sh/rs/(workspace-features\.py|test-features\.txt|lock-seeds\.py)|\.config/(nextest|hakari)\.toml)$' "$list"; then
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
        lock_seeds=$(python3 sh/rs/lock-seeds.py "$CHANGED_BASE" --metadata-stdin <<<"$metadata")
        if [[ "$lock_seeds" == ALL ]]; then
            echo ALL
            return
        fi
    fi

    # `--no-deps` keeps this to workspace members and off the network.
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
        | if test("^(benches|tests|examples)/")
             or (test("^src/(.*/)?(tests?|[^/]+_tests?)(/|\\.rs$)") and (test("^src/sim_test\\.rs$") | not)) then "\($name) target"
          elif test("^(verify[^/]*/|[^/]*\\.md$)") and (test("\\.(rs|toml|lock)$") | not) then empty
          else "\($name) library" end' <<<"$metadata")
    targets=$(sed -n 's/ target$//p' <<<"$owned" | sort -u)
    # A target can also sit outside its crate, as moq-interop's clients
    # under test/interop/clients/rust/ do, so a change in the directory of a
    # target's root file, which holds that file's modules, seeds its crate.
    # Cargo leaves the manifest's `..` in `src_path`, so they are resolved here.
    # sh/dispatch.d/rust.sh's `rs` scope must match those directories too; the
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
    # The unifier is a build input, not a dependent.
    edges=$(jq --binary -r '.packages[] | select(.name != "workspace-features") | .name as $name
        | .dependencies[] | "\($name) \(.name) \(.kind // "normal")"' <<<"$metadata")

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
		| select(.name != "workspace-features")
		| select(.name as $name | $want | index($name) != null)
		| "--package \(.id)"
	' <<<"$metadata" | sort -u | tr '\n' ' ')
    if [[ -z "$pkg_flags" ]]; then
        [[ -z "$lockfile" ]] || echo ALL
        return 0
    fi
    # Sweeps run without GStreamer. Drop its package before deriving features.
    if [[ "$action" == sweep ]]; then
        pkg_flags=$(sed -E 's|--package [^ ]*/moq-gst#[^ ]* ||g' <<<"$pkg_flags")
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

# Memoize test runs against the same selection as the test command, including
# dependents and lockfile seeds. select.test.py checks this list against rs/.
if [[ "$action" == test-strict ]]; then
    if wants '(moq-mux|moq-relay|moq-srt|moq-tokio|moq-uring|moq-video|moq-webrtc|xtask)'; then echo strict; fi
    exit 0
fi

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
    # Git starts a thread per CPU, which on a large host spend more time on locks than on the search.
    files=$(git -c grep.threads=8 grep --untracked -lE \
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
    local data=${metadata:-}
    [[ -n "$data" ]] || data=$(cargo metadata --locked --format-version 1 --no-deps)
    jq --binary -r --arg names "$1" --arg all "$packages" --arg which "$2" '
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
        | "\($name)/\(.)"' <<<"$data" | LC_ALL=C sort -u | tr '\n' ' '
}

# Prints Cargo arguments (`--package <id>`, `--bench <name>`, `--example <name>`,
# and optional `--features <list>`) for every bench and example target of the
# selected crates in $1 (every crate under ALL), one argument per line,
# or nothing when no selected crate defines a bench or example. Naming targets
# explicitly avoids `--benches`'s implicit `lib --test` compile on every crate.
# Features are bare names, which Cargo enables on each selected package that has
# them, since a qualified `moq-uring/_fuzz` is refused under `--package` on macOS.
lint_target_args() {
    local data=${metadata:-}
    [[ -n "$data" ]] || data=$(cargo metadata --locked --format-version 1 --no-deps)
    jq --binary -r --arg names "$1" --arg all "$packages" '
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
        end' <<<"$data"
}

# Prints `true` when any selected crate in $1 (or any crate under ALL)
# has a library target, else `false`. `cargo clippy --lib` fails on a selection
# of bin-only crates, such as moq-cli, rather than skipping them.
has_lib() {
    local data=${metadata:-}
    [[ -n "$data" ]] || data=$(cargo metadata --locked --format-version 1 --no-deps)
    jq --binary -r --arg names "$1" --arg all "$packages" '
        ($names | split(" ") | map(select(. != ""))) as $want
        | any(
            .packages[];
            ($all == "ALL" or (.name as $n | $want | index($n) != null))
            and any(.targets[]; .kind // [] | any(. == "lib" or . == "rlib" or . == "dylib" or . == "cdylib" or . == "staticlib" or . == "proc-macro"))
        )' <<<"$data"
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
workspace=(--workspace)
if [[ "$packages" == ALL ]]; then
    flags=("${workspace[@]}")
else
    # Space-separated `--package <id>` pairs; ids contain no spaces.
    # shellcheck disable=SC2206
    flags=($packages)
fi

lint_targets() {
    local target_args target_flags
    target_args=$(lint_target_args "$names") || return
    if [[ -n "$target_args" ]]; then
        mapfile -t target_flags <<<"$target_args"
        just rs lint-targets "${target_flags[@]}"
    fi
}

case "$action" in
    lint-targets)
        lint_targets
        ;;
    doc)
        just rs doc "${flags[@]}"
        ;;
    check | check-test | lint)
        fail=0
        # The isolated feature builds stay out of the gate, `net-fuzz` and
        # `media-defaults` among them: each recompiles moq-net or the media
        # crates in a shape nothing else shares. The Features workflow
        # runs them nightly (`just rs features`), and queue-build.yml on `release`.
        just rs "$action" "${flags[@]}" || fail=1
        if [[ "$fail" -eq 0 && "$action" == check-test ]]; then lint_targets || fail=1; fi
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
        # moq-cli's media tasks are behind `play`; run their dedicated player and
        # renderer tests after the shared test build when the crate is selected.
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
        timings=()
        [[ "${GITHUB_ACTIONS:-}" != true ]] || timings=(--timings)
        build=("${flags[@]}")
        features=()
        if [[ "$packages" == ALL ]]; then
            if [[ "$action" == sweep ]]; then build+=(--exclude moq-gst); fi
        else
            # Unify features even on transitive workspace dependencies. The
            # unifier has no test target, so only selected tests are linked. Keep
            # moq-cli/play out of this shared build because just rs play enables
            # its wgpu/winit stack in a dedicated lane.
            build+=(--package workspace-features)
            for name in $names; do features+=("workspace-features/$name"); done
        fi
        # Only selected packages can be named directly. Binary-only packages
        # with required features need their own flags to make Cargo build their tests.
        read -ra extra <sh/rs/test-features.txt
        required=$(required_features "$names" tests)
        for feature in "${extra[@]}" $required; do
            if [[ "$packages" == ALL || " $names" == *" ${feature%%/*} "* ]]; then
                [[ " ${features[*]} " == *" $feature "* ]] || features+=("$feature")
            fi
        done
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
        # Run the isolated player and renderer tests after the shared build so
        # `play` coverage remains in the merge gate without enlarging it.
        if wants '(moq-cli|moq-video)'; then just rs play || exit 1; fi
        # The merge gate's default test run covers the pinned corpus under FIFO. Replay it once
        # under the schedule and seed that exposed the schedule-dependent cache-oracle bugs too.
        if wants moq-net; then
            KIO_SIM_SEED=1759502628 KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random \
                just rs test "${build[@]}" --no-fail-fast -E 'package(=moq-net) & test(/^cache_oracle::found_bugs_stay_fixed::/)'
            KIO_SIM_SEED=36 KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random \
                just rs test "${build[@]}" --no-fail-fast -E 'package(=moq-net) & test(=route_change::outage_tail_seed_36)'
        fi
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
    minimal)
        # One command per crate, since Cargo unifies the features of the packages one command selects. Every library that
        # declares features builds all its targets this way today. A crate whose tests need its default features gates them
        # with `required-features` or `#[cfg(feature)]`, as moq-hls's do. The library also builds alone, since
        # dev-dependencies can turn its features back on, as moq-mux's on itself does.
        libraries=$(jq --binary -r --arg names "$names" --arg all "$packages" '
            ($names | split(" ") | map(select(. != ""))) as $want
            | .packages[]
            | select(.name != "workspace-features" and (.features | length) > 0)
            | select($all == "ALL" or (.name as $n | $want | index($n) != null))
            | select(any(.targets[].kind[]; . == "lib" or . == "rlib" or . == "cdylib" or . == "staticlib"))
            | "\(.name) \(.id)"' <<<"$metadata")
        failed=()
        while read -r name id; do
            [[ -n "$name" ]] || continue
            echo "rs: checking $name --no-default-features"
            for targets in --lib --all-targets; do
                CARGO_BUILD_WARNINGS=deny cargo check --locked --package "$id" --no-default-features "$targets" </dev/null ||
                    failed+=("$name ($targets)")
            done
        done <<<"$libraries"
        if ((${#failed[@]})); then
            echo "error: these crates do not build with --no-default-features: ${failed[*]}" >&2
            exit 1
        fi
        ;;
    platform | cross)
        # The cross lint covers only the selected crates that name a platform,
        # where a macOS- or Windows-only error can hide, and compiles the
        # libraries they depend on. The nightly native lanes build the rest.
        if [[ "$action" == cross ]]; then
            if [[ "$packages" == ALL ]]; then
                packages=$(jq --binary -r '.packages[] | "--package \(.id)"' <<<"$metadata" | tr '\n' ' ')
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
        # Cargo skips a target whose required features are off, so turn those
        # on for the selected crates, as the test build does. cross-lint.sh
        # builds no test or bench, so it leaves off the features only those
        # need. moq-gst is never built here.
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
