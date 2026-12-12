#!/usr/bin/env bash
# Diff every published package's public API against its last release: Rust
# crates through cargo-semver-checks against crates.io, `@moq/*` packages
# through their committed API reports against ones rendered from the source of
# `release` (or API_DIFF_BASE), and the FFI interfaces (`moq.h` and moq-ffi's UniFFI
# surface) as headers against the released archives. Writes
# target/api-diff/report.md and prints it.
#
# usage: sh/api-diff/run.sh [--deny] [--changed=BASE] [rust|js|ffi]...
#
# --changed=BASE diffs only the surfaces the branch's diff since BASE can change
# (sh/api-diff/scope.py), as main's merge queue does while the cycle is additive.
#
# --deny exits 1 on any break, for backports into `release`. Without it the run
# only reports, as the cut PR does: release-plz bumps Rust versions after the cut
# lands, so a break there is expected. Feature PRs record migration in their
# Impact section; the breaking cut writes the MIGRATE.md version sections.
# For JS and FFI, sh/api-diff/breaks.awk tells a break from additions.
# JS reports sort each union's members, since TypeScript orders them by program
# and the committed reports and the baseline come from different programs. Object
# variants sort by their shared literal tag, so adding a field to one with a unique
# tag leaves it in place. Object variants with no shared tag or a shared tag value,
# and references (sorted by export location), can still move on a compatible change, which then reads as a break and fails --deny
# until rendered; that fails closed. See sortUnion in js/common/api.ts.
set -euo pipefail

usage="usage: sh/api-diff/run.sh [--deny] [--changed=BASE] [rust|js|ffi]..."
deny=
changed=
backends=()
for arg in "$@"; do
    case "$arg" in
        --deny) deny=1 ;;
        --changed=?*) changed=${arg#--changed=} ;;
        rust | js | ffi) backends+=("$arg") ;;
        *)
            echo "$usage" >&2
            exit 2
            ;;
    esac
done
((${#backends[@]})) || backends=(rust js ffi)

cd "$(git rev-parse --show-toplevel)"
root=$PWD
out=$root/target/api-diff
base=${API_DIFF_BASE:-origin/release}
rm -rf "$out"
mkdir -p "$out"

# `<backend> [name]` lines; a backend with none is skipped.
declare -A scoped=()
if [[ -n "$changed" ]]; then
    selection=$(python3 sh/api-diff/scope.py "$changed")
    while read -r backend name; do
        [[ -n "$backend" ]] || continue
        scoped[$backend]=1
        [[ -z "$name" ]] || scoped["$backend $name"]=1
    done <<<"$selection"
    picked=()
    for backend in "${backends[@]}"; do
        [[ ! -v "scoped[$backend]" ]] || picked+=("$backend")
    done
    backends=("${picked[@]}")
fi

# Whether a scoped run covers this backend's surface `name`.
wanted() {
    [[ -z "$changed" || -v "scoped[$1 $2]" ]]
}

summary=$out/summary.md
details=$out/details.md
printf '| Surface | Baseline | Result |\n| --- | --- | --- |\n' >"$summary"
: >"$details"

# Record one surface's row, and its diff when it changed.
row() {
    local surface=$1 baseline=$2 result=$3 body=${4:-} lang=${5:-diff}
    printf '| %s | %s | %s |\n' "$surface" "$baseline" "$result" >>"$summary"
    [[ -n "$body" ]] || return 0
    printf '\n### %s\n\n%s%s\n%s\n%s\n' "$surface" '````' "$lang" "$body" '````' >>"$details"
}

# Diff a baseline file against its current one, as a break, additions, or unchanged,
# by `lang`'s rule in breaks.awk.
compare() {
    local lang=$1 surface=$2 baseline=$3 old=$4 new=$5 body full
    if [[ ! -f "$new" ]]; then
        row "$surface" "$baseline" break "(removed)"
        return
    fi
    if [[ ! -f "$old" ]]; then
        row "$surface" "$baseline" new
        return
    fi
    # Exit 1 means the files differ; anything above that is an error.
    body=$(git diff --no-index --no-color --no-prefix -U3 "$old" "$new" | tail -n +5) || [[ $? == 1 ]]
    # The whole file as context, so every added line has its declaration above it.
    full=$(git diff --no-index --no-color -U"$(($(wc -l <"$old") + $(wc -l <"$new")))" "$old" "$new" | tail -n +5) || [[ $? == 1 ]]
    if [[ -z "$body" ]]; then
        row "$surface" "$baseline" unchanged
    elif awk -v lang="$lang" -f sh/api-diff/breaks.awk <<<"$full"; then
        row "$surface" "$baseline" break "$body"
    else
        row "$surface" "$baseline" additions "$body"
    fi
}

# cargo-semver-checks over every published library crate, against its newest
# crates.io release, with every public feature on. `--release-type minor` holds every
# crate to "no breaking change" whatever its version says, since the versions
# are bumped only after a cut.
#
# Both sides are documented as rustdoc JSON in one build each, sharing their
# dependencies: cargo-semver-checks would otherwise build each crate, baseline
# and current, in a workspace of its own and compile the dependencies again.
#
# A feature whose name starts with `_` is private, as cargo-semver-checks' own
# feature heuristic has it, so a crate whose current or released version defines
# one is documented again alone on both sides without it: in the shared builds, a
# dependent that enables it would unify it in. A released feature `X` that the current
# crate has made private as `_X`, and no longer defines publicly, is left off the baseline
# too, so the hooks it gated don't read as removed.
rust() {
    local name kinds lib id path index version features status log target private public dir result other
    local crates=() libs=() versions=() ids=() current=() baseline=()
    local -A released=() isolated=() isolated_released=()
    local manifest=$out/rust/baseline/Cargo.toml
    mkdir -p "$out/rust/baseline/src"
    : >"$out/rust/baseline/src/lib.rs"
    # Its own workspace, so the repository's does not claim it.
    printf '[package]\nname = "api-diff-baseline"\nversion = "0.0.0"\nedition = "2024"\npublish = false\n\n[workspace]\n\n[dependencies]\n' >"$manifest"

    # Each metadata query is captured before it is read, since a process
    # substitution's failure would not stop the run and would leave crates unchecked.
    local packages
    packages=$(cargo metadata --locked --no-deps --format-version 1 |
        jq -r '.packages[] | select(.publish != []) |
            "\(.name) \([.targets[].kind[]] | unique | join(",")) \([.targets[] | select(.kind | index("lib") or index("rlib")) | .name][0] // "-") \([.features | keys[] | select(startswith("_"))] | tojson) \([.features | keys[] | select(startswith("_") | not)] | tojson) \(.id)"')
    while read -r name kinds lib private public id; do
        # A binary or a C library has no Rust API; libmoq and moq-ffi are diffed as FFI.
        [[ ",$kinds," == *,lib,* || ",$kinds," == *,rlib,* ]] || continue
        wanted rust "$name" || continue
        # The sparse index shards names by length: 3/k/kio, ha/ng/hang.
        case ${#name} in
            1 | 2) path=${#name}/$name ;;
            3) path=3/${name:0:1}/$name ;;
            *) path=${name:0:2}/${name:2:2}/$name ;;
        esac
        index=$out/rust/$name.index
        # Retries a timeout, a refused connection, or a 408, 429, or 5xx; anything else still fails.
        status=$(curl -sS --retry 4 --retry-connrefused -o "$index" -w '%{http_code}' "https://index.crates.io/$path")
        case "$status" in
            200) ;;
            404)
                row "$name" unpublished new
                continue
                ;;
            *)
                echo "crates.io index returned $status for $name" >&2
                exit 1
                ;;
        esac
        # The highest release that is neither yanked nor a pre-release, and its features.
        version=$(jq -rs '[.[] | select((.yanked | not) and (.vers | contains("-") | not))]
            | max_by(.vers | split(".") | map(tonumber)) | .vers' "$index")
        features=$(jq -cs --arg v "$version" --argjson private "$private" --argjson public "$public" '.[] | select(.vers == $v)
            | (.features // {}) + (.features2 // {}) | keys
            | map(select(. as $f | ($private | index(["_" + $f]) | not) or ($public | index([$f]))))' "$index")
        printf '%s = { version = "=%s", features = %s }\n' "$name" "$version" "$features" >>"$manifest"
        # Either side's, so deleting a crate's last private feature still diffs it alone.
        # It stays out of the shared builds, which would document it only to be overwritten.
        if [[ $private != "[]" || $(jq 'any(.[]; startswith("_"))' <<<"$features") == true ]]; then
            isolated[${#crates[@]}]=$(jq -r 'join(",")' <<<"$public")
            isolated_released[${#crates[@]}]=$(jq -c 'map(select(startswith("_") | not))' <<<"$features")
        else
            current+=(-p "$id")
        fi
        crates+=("$name")
        libs+=("$lib")
        versions+=("$version")
        ids+=("$id")
    done <<<"$packages"

    # The baseline resolves its own lockfile, as a consumer of those releases
    # would. A release without a library, or with another name for it, shows here.
    local metadata
    metadata=$(cargo metadata --manifest-path "$manifest" --format-version 1)
    packages=$(jq -r '.packages[] | select(.source != null) |
        "\(.name) \(.version) \([.targets[] | select(.kind | index("lib") or index("rlib")) | .name][0] // "-")"' <<<"$metadata")
    while read -r name version lib; do
        released["$name $version"]=$lib
    done <<<"$packages"
    for i in "${!crates[@]}"; do
        if [[ "${released["${crates[$i]} ${versions[$i]}"]:--}" == - ]]; then
            row "${crates[$i]}" "${versions[$i]} (no library)" new
            unset "crates[$i]"
        elif [[ ! -v "isolated[$i]" ]]; then
            baseline+=(-p "${crates[$i]}@${versions[$i]}")
        fi
    done

    export RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS="-Z unstable-options --output-format json"
    target=$(cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
    # Without a `-p`, Cargo would document every default member.
    if ((${#current[@]})); then
        cargo doc --locked --no-deps --all-features "${current[@]}"
    fi
    if ((${#baseline[@]})); then
        CARGO_TARGET_DIR=$target/api-diff-baseline cargo doc --manifest-path "$manifest" --no-deps "${baseline[@]}"
    fi
    for i in "${!isolated[@]}"; do
        # Unset above when the release has no library.
        [[ -n ${crates[$i]:-} ]] || continue
        cargo doc --locked --no-deps --features "${isolated[$i]}" -p "${ids[$i]}"
        dir=$out/rust/baseline-${crates[$i]}
        mkdir -p "$dir/src"
        : >"$dir/src/lib.rs"
        printf '[package]\nname = "api-diff-baseline"\nversion = "0.0.0"\nedition = "2024"\npublish = false\n\n[workspace]\n\n[dependencies]\n%s = { version = "=%s", features = %s }\n' \
            "${crates[$i]}" "${versions[$i]}" "${isolated_released[$i]}" >"$dir/Cargo.toml"
        CARGO_TARGET_DIR=$target/api-diff-baseline cargo doc --manifest-path "$dir/Cargo.toml" --no-deps \
            -p "${crates[$i]}@${versions[$i]}"
    done
    unset RUSTC_BOOTSTRAP RUSTDOCFLAGS

    for i in "${!crates[@]}"; do
        name=${crates[$i]}
        lib=${released["$name ${versions[$i]}"]}
        log=$out/rust/$name.log
        status=0
        cargo semver-checks check-release --color never --release-type minor -p "$name" \
            --baseline-rustdoc "$target/api-diff-baseline/doc/${lib//-/_}.json" \
            --current-rustdoc "$target/doc/${libs[$i]//-/_}.json" >"$log" 2>&1 || status=$?
        case "$status" in
            0) row "$name" "${versions[$i]}" unchanged ;;
            # Keep each failed lint's title and the items it failed on, with
            # paths relative to the checkout or the crates.io source.
            100)
                result="break"
                # Temporary: moq-net re-exports what moved to kixel-net, which rustdoc JSON
                # shows cargo-semver-checks as missing items (moq-dev/moq#11083). Delete once
                # a moq-net release with the move is published: 0.22.2 shipped from `release`
                # without it.
                # Only item-level lints fire on a crate move; member-level ones (methods,
                # variants, fields) still read as a break. Test empty output, not `grep -q`,
                # which exits early and lets SIGPIPE under pipefail fake a match.
                other=$(grep -E '^--- failure ' "$log" |
                    grep -vE '^--- failure (struct|enum|trait|function|module|union|pub_module_level_const|pub_static|declarative_macro)_missing: ' || true)
                if [[ $name == moq-net && -z $other ]] &&
                    jq -e --arg v "${versions[$i]}" 'any(.packages[]; .name == "moq-net" and .version == $v
                        and .source != null and all(.dependencies[]; .name != "kixel-net"))' <<<"$metadata" >/dev/null &&
                    only_moved "$target/doc/moq_net.json" "$log"; then
                    result=re-exported
                fi
                row "$name" "${versions[$i]}" "$result" "$(grep -vE '^ *(Parsing|Parsed|Checked|Finished) ' "$log" |
                    sed -E "/^Description:$/,/^ +impl: /d; s|$root/||g; s|[^ ]*/registry/src/[^/]+/||g")" text
                ;;
            *)
                cat "$log" >&2
                echo "cargo semver-checks failed on $name with exit code $status" >&2
                exit 1
                ;;
        esac
    done
}

# Whether every item a semver-checks `log` reports missing is one the current crate's
# rustdoc `json` re-exports from kixel-net, by kind and name, or sits under a module it
# re-exports, so an item removed rather than moved still breaks (see moq-net in rust()).
# A log it finds no item in fails, so a change in its format can't pass a removal.
only_moved() {
    local reexported
    reexported=$(jq -r '.paths as $paths | .index[]
        | select(.inner.use? and (.inner.use.source | startswith("kixel_net::")))
        | "\($paths[.inner.use.id | tostring].kind) \(.inner.use.name)"' "$1")
    awk -v reexported="$reexported" '
        BEGIN {
            split("struct enum trait function module union pub_module_level_const pub_static declarative_macro", lints, " ")
            split("struct enum trait function module union constant static macro", kinds, " ")
            for (i in lints) kind[lints[i] "_missing"] = kinds[i]
            n = split(reexported, lines, "\n")
            for (i = 1; i <= n; i++) {
                split(lines[i], f, " ")
                moved[f[1] " " f[2]] = 1
                if (f[1] == "module") modules[f[2]] = 1
            }
        }
        /^--- failure / { lint = $3; sub(/:$/, "", lint); failed = 0; next }
        /^Failed in:$/ { failed = 1; next }
        failed && /^  / {
            item = $0
            sub(/(, previously)? in file .*/, "", item)
            words = split(item, word, " ")
            segments = split(word[words], segment, "::")
            ok = (kind[lint] " " segment[segments]) in moved
            for (i = 1; i < segments && !ok; i++) ok = segment[i] in modules
            items++
            if (!ok) {
                print "api-diff: " lint " " word[words] " is not re-exported from kixel-net" > "/dev/stderr"
                bad = 1
            }
            next
        }
        { failed = 0 }
        END { exit bad || !items }
    ' "$2"
}

# Each published `@moq/*` package's committed API reports against reports this
# checkout's renderer (js/common/api.ts) draws from the base branch's source, so
# a change to the renderer never reads as a change to the API. `just check`
# checks the committed reports against the code on every PR.
js() {
    git rev-parse --verify --quiet "$base^{commit}" >/dev/null || {
        echo "api-diff: $base does not exist; fetch it or set API_DIFF_BASE" >&2
        exit 1
    }
    local manifest dir name file entry surface key cache staged
    # The baseline depends only on the base's source and this checkout's renderer and its
    # install, so a persistent runner keeps one per pair and renders again only when either
    # moves. Entries unused for 30 days go.
    # patches/ holds the patches Bun applies, which bun.lock names only by path; it may be empty.
    key=$(git rev-parse "$base^{commit}")-$(
        shopt -s nullglob
        cat js/common/*.ts js/common/package.json package.json bun.lock patches/* sh/api-diff/run.sh | git hash-object --stdin
    )
    cache=${XDG_CACHE_HOME:-$HOME/.cache}/moq-api-diff/js
    mkdir -p "$cache" "$out/js"
    find "$cache" -mindepth 1 -maxdepth 1 -mtime +30 -exec rm -rf {} +
    if [[ -d "$cache/$key" ]]; then
        echo "api-diff: reusing the JS baseline rendered from $base" >&2
        touch "$cache/$key"
        cp -R "$cache/$key" "$out/js/baseline"
    else
        # The renderer imports TypeDoc from this checkout's install, which a fresh runner lacks. The
        # current checkout uses the coordinated full install shared with other readers.
        uv run --no-project python sh/js/install.py frozen >&2
        # Not local: the trap runs after a failure has unwound this function's locals.
        checkout=$out/js/checkout
        # A run killed before its trap leaves the worktree registered, as on a
        # persistent runner, which would refuse this add.
        git worktree prune
        git worktree add --detach "$checkout" "$base" >&2
        trap 'git worktree remove --force "$checkout"' EXIT
        (cd "$checkout" && bun install --frozen-lockfile --ignore-scripts) >&2
        bun js/common/api.ts baseline "$checkout" "$out/js/baseline"
        git worktree remove --force "$checkout"
        trap - EXIT
        # Staged beside the entry and renamed into place, so a concurrent run on the same
        # host never reads a partial one; when another run got there first, its copy stays.
        staged=$(mktemp -d "$cache/.staged.XXXXXX")
        cp -R "$out/js/baseline/." "$staged"
        mv -T "$staged" "$cache/$key" 2>/dev/null || rm -rf "$staged"
    fi
    # A package published at either end is compared, so one deleted or made private since the
    # baseline reads as removed instead of dropping out of the loop.
    local -A js_dirs=() js_versions=()
    local published='.scripts.release and (.private | not)' manifests
    for manifest in js/*/package.json; do
        jq -e "$published" "$manifest" >/dev/null || continue
        name=$(jq -r .name "$manifest")
        js_dirs[$name]=${manifest%/package.json}
        js_versions[$name]=-
    done
    # Packages moved to another repository, which owns their API from then on.
    # Temporary: delete each entry once the baseline no longer has the package.
    local -A moved=(["@moq/obs"]=moq-dev/obs)
    # Captured first, since a process substitution's failure would not stop the run.
    manifests=$(git ls-tree -r --name-only "$base" -- js | grep -E '^js/[^/]+/package\.json$' || true)
    while read -r manifest; do
        [[ -n "$manifest" ]] || continue
        entry=$(git show "$base:$manifest")
        jq -e "$published" <<<"$entry" >/dev/null || continue
        name=$(jq -r .name <<<"$entry")
        if [[ -n "${moved[$name]:-}" ]]; then
            echo "api-diff: $name moved to ${moved[$name]}; skipped" >&2
            continue
        fi
        js_versions[$name]=$(jq -r .version <<<"$entry")
    done <<<"$manifests"
    # Sorted, since an associative array iterates in hash order and the report's rows should not shuffle.
    while read -r name; do
        wanted js "$name" || continue
        dir=${js_dirs[$name]:-/nonexistent}
        while read -r file; do
            entry=${file%.api.md}
            surface=$name/$entry
            [[ "$entry" != index ]] || surface=$name
            compare js "$surface" "${js_versions[$name]}" "$out/js/baseline/$name/$file" "$dir/api/$file"
        done < <(find "$out/js/baseline/$name" "$dir/api" -name '*.api.md' -printf '%f\n' 2>/dev/null | sort -u)
    done < <(printf '%s\n' "${!js_versions[@]}" | LC_ALL=C sort)
}

ffi() {
    sh/api-diff/ffi.sh "$out/ffi"
    local surface baseline file
    while IFS=$'\t' read -r surface baseline file; do
        compare ffi "$surface" "$baseline" "$out/ffi/baseline/$file" "$out/ffi/current/$file"
    done <"$out/ffi/surfaces.tsv"
}

for backend in "${backends[@]}"; do
    echo "api-diff: $backend" >&2
    "$backend"
done

{
    echo "# Public API diff"
    echo
    echo "Each surface against its last published release. Feature PRs mark breaks with ! and describe migration in Impact; the breaking cut writes MIGRATE.md sections. A backport must have no API breaks."
    if [[ -n "$changed" ]]; then
        echo
        echo "Only the surfaces the diff since $changed can change: ${backends[*]:-none}."
    fi
    echo
    cat "$summary"
    if [[ -s "$details" ]]; then
        echo
        echo "## Changes"
        cat "$details"
    fi
} >"$out/report.md"
cat "$out/report.md"

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    # The job summary holds 1 MiB; a cut's full report can exceed it.
    if (($(wc -c <"$out/report.md") < 1000000)); then
        cat "$out/report.md" >>"$GITHUB_STEP_SUMMARY"
    else
        { cat "$summary" && echo && echo "The full report is in the api-diff artifact."; } >>"$GITHUB_STEP_SUMMARY"
    fi
fi

if [[ -n "$deny" ]] && grep -q '| break |$' "$summary"; then
    echo "api-diff: a published API changed; backports must keep it" >&2
    exit 1
fi
