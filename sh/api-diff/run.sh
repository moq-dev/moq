#!/usr/bin/env bash
# Diff every published package's public API against its last release: Rust
# crates through cargo-semver-checks against crates.io, `@moq/*` packages
# through their committed API reports against ones rendered from the source of
# `release` (or API_DIFF_BASE), and the FFI interfaces (`moq.h` and moq-ffi's UniFFI
# surface) as headers against the released archives. `floors` holds each package's
# minimum Python, Rust, or JS engine to that same base (sh/api-diff/floors.py), where
# a raised one is a break. Writes target/api-diff/report.md and prints it.
#
# usage: sh/api-diff/run.sh [--since-minor | [--deny] [--changed=BASE]] [rust|js|ffi|floors]...
#
# --since-minor includes additions since the last breaking cut, including new surfaces.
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
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"
# shellcheck source-path=SCRIPTDIR source=../workers.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../workers.sh"

usage="usage: sh/api-diff/run.sh [--since-minor | [--deny] [--changed=BASE]] [rust|js|ffi|floors]..."
minor=
cut=
deny=
changed=
backends=()
for arg in "$@"; do
    case "$arg" in
        --since-minor) cut=1 ;;
        --deny) deny=1 ;;
        --changed=?*) changed=${arg#--changed=} ;;
        rust | js | ffi | floors) backends+=("$arg") ;;
        *)
            echo "$usage" >&2
            exit 2
            ;;
    esac
done
((${#backends[@]})) || backends=(rust js ffi floors)

cd "$(git rev-parse --show-toplevel)"
root=$PWD
out=$root/target/api-diff
if [[ -n "$cut" ]]; then
    if [[ -n "$deny$changed" ]]; then
        echo "$usage" >&2
        exit 2
    fi
    minor=$(jq --binary -er '.minor // error("api-diff: version.json has no minor")' version.json)
    cut=moq-net-v$minor.0
fi
base=${API_DIFF_BASE:-${cut:-origin/release}}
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

# The backends that read the baseline's source need its commit.
require_base() {
    git rev-parse --verify --quiet "$base^{commit}" >/dev/null || {
        echo "api-diff: $base does not exist; fetch it or set API_DIFF_BASE" >&2
        exit 1
    }
}

summary=$out/summary.md
# Record one surface's row, and its diff when it changed, in the running backend's `$rows` and `$details`.
row() {
    local surface=$1 baseline=$2 result=$3 body=${4:-} lang=${5:-diff}
    printf '| %s | %s | %s |\n' "$surface" "$baseline" "$result" >>"$rows"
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
        if [[ -n "$cut" && "$lang" == js ]]; then
            # Two regular files keep the diff header at four lines, even for a new entrypoint.
            old=$out/empty
            : >"$old"
            body=$(git diff --no-index --no-color "$old" "$new" | tail -n +5) || [[ $? == 1 ]]
        fi
        row "$surface" "$baseline" new "${body:-}"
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
# Both sides are documented as rustdoc JSON in one command each, sharing their
# dependencies: cargo-semver-checks would otherwise build each crate, baseline
# and current, in a workspace of its own and compile the dependencies again.
# sh/api-diff/isolated.py runs every command in a target directory of its own, so none waits
# on another or on the FFI backend's builds in `target/`.
#
# Both sides resolve third-party packages to the versions in Cargo.lock wherever the release
# allows them, so a dependency's own release never reads as a change to a crate built on it.
#
# A feature whose name starts with `_` is private, as cargo-semver-checks' own
# feature heuristic has it, so a crate whose current or released version defines
# one is documented alone on both sides without it (sh/api-diff/isolated.py): in the shared
# builds, a dependent that enables it would unify it in. A released feature `X` that the current
# crate has made private as `_X`, and no longer defines publicly, is left off the baseline
# too, so the hooks it gated don't read as removed.
#
# A crate whose private features a published sibling's release turns on (sh/api-diff/siblings.py)
# is diffed a second time with those on, since Cargo pairs that release with the crate's next one,
# and dropping one is a break. Its first diff keeps them off, so a public item moved behind one
# still reads as removed.
rust() {
    local name lib id path version features status log private public dir result source view body
    local feature siblings enabled held tag label
    local crates=() libs=() versions=() ids=() current=() baseline=() relocated=() logs=()
    local current_libs=() baseline_libs=()
    local labels=() tags=()
    local -A statuses=() releases=() sibling_features=() missing=()
    local -A released=() isolated=() isolated_released=() sources=() source_ids=() source_features=() documented=()
    # The rustdoc JSON of each side, and the lanes that write it.
    local docs=$root/target/api-diff-docs lanes=${local_lanes:-$root/target/api-diff-lanes}
    local manifest=$root/target/api-diff-baseline/shared/Cargo.toml dependencies=
    mkdir -p "$out/rust"
    rm -rf "$docs"
    mkdir -p "$docs/cached"

    # Each metadata query is captured before it is read, since a process
    # substitution's failure would not stop the run and would leave crates unchecked.
    local packages snapshot old new
    local -A at_cut=() locked=()
    if [[ -n "$cut" ]]; then
        snapshot=$(git show "$cut:Cargo.lock" | python3 -c '
import sys, tomllib
for package in tomllib.load(sys.stdin.buffer)["package"]:
    if "source" not in package:
        print(package["name"], package["version"])')
        while read -r name version; do
            at_cut[$name]=$version
        done <<<"$snapshot"
    fi
    local workspace flags rustdoc_version script_hash cache key copy staged
    local i keys=() baseline_json=() hits=0 misses=0
    workspace=$(cargo metadata --locked --no-deps --format-version 1)
    printf '%s\n' "$workspace" >"$out/rust/workspace.json"
    flags="-Z unstable-options --output-format json"
    rustdoc_version=$(rustdoc -Vv)
    script_hash=$(git hash-object sh/api-diff/run.sh sh/api-diff/isolated.py sh/api-diff/siblings.py)
    cache=${XDG_CACHE_HOME:-$HOME/.cache}/moq-api-diff/rust
    mkdir -p "$cache"
    find "$cache" -maxdepth 1 -type f -mtime +30 -delete

    snapshot=$(python3 sh/api-diff/locked.py)
    while read -r name key; do
        locked[$name]=$key
    done <<<"$snapshot"

    packages=$(jq --binary -r --arg cut "$cut" '.packages[] | select(.publish != []) |
            "\(.name) \([.targets[] | select(.kind | index("lib") or index("rlib") or ($cut != "" and index("proc-macro"))) | .name][0] // "-") \([.features | keys[] | select(startswith("_"))] | tojson) \([.features | keys[] | select(startswith("_") | not)] | tojson) \(.id)"' <<<"$workspace")

    # Every published crate's releases, whatever the scope: any of them, a binary included, may
    # turn on a private feature of one in it.
    local fetches=()
    while read -r name _; do
        # The sparse index shards names by length: 3/k/kio, ha/ng/hang.
        case ${#name} in
            1 | 2) path=${#name}/$name ;;
            3) path=3/${name:0:1}/$name ;;
            *) path=${name:0:2}/${name:2:2}/$name ;;
        esac
        fetches+=(-o "$out/rust/$name.index" "https://index.crates.io/$path")
    done <<<"$packages"
    # Retries a timeout, a refused connection, or a 408, 429, or 5xx; anything else still fails.
    snapshot=$(curl -sS --parallel --retry 4 --retry-connrefused -w '%{http_code} %{filename_effective}\n' "${fetches[@]}")
    while read -r status path; do
        name=${path##*/}
        statuses[${name%.index}]=$status
    done <<<"$snapshot"
    while read -r name _; do
        case "${statuses[$name]:-}" in
            200) ;;
            404) continue ;;
            *)
                echo "crates.io index returned ${statuses[$name]:-nothing} for $name" >&2
                exit 1
                ;;
        esac
        if [[ -n "$cut" ]]; then
            # A workspace crate may have been private at the cut and published since.
            version=$(jq --binary -rs --arg v "${at_cut[$name]:-}" 'map(.vers | select(. == $v))[0] // ""' "$out/rust/$name.index")
        else
            # The highest release that is neither yanked nor a pre-release.
            version=$(jq --binary -rs '[.[] | select((.yanked | not) and (.vers | contains("-") | not))]
                | max_by(.vers | split(".") | map(tonumber)) | .vers // ""' "$out/rust/$name.index")
        fi
        [[ -z "$version" ]] || releases[$name]=$version
    done <<<"$packages"
    snapshot=
    # The cut's audit covers the public API alone.
    if [[ -z "$cut" ]]; then
        snapshot=$(for name in "${!releases[@]}"; do
            printf '%s %s\n' "$name" "${releases[$name]}"
        done | python3 sh/api-diff/siblings.py "$out/rust")
    fi
    while read -r name feature siblings; do
        [[ -n "$name" ]] || continue
        sibling_features[$name]+="${sibling_features[$name]:+ }$feature"
        sibling_features["$name $feature"]=$siblings
    done <<<"$snapshot"

    while read -r name lib private public id; do
        # A binary or a C library has no Rust API; libmoq and moq-ffi are diffed as FFI.
        [[ "$lib" != - ]] || continue
        enabled=$(jq --binary -cn --arg f "${sibling_features[$name]:-}" '$f | split(" ")')
        # The ones the first diff leaves off, whether private or gone.
        enabled=$(jq --binary -cn --argjson enabled "$enabled" --argjson public "$public" '$enabled - $public')
        held=$(jq --binary -cn --argjson enabled "$enabled" --argjson private "$private" '$private - ($private - $enabled)')
        label="$name (sibling features)"
        for feature in $(jq --binary -r --argjson held "$held" '. - $held | .[]' <<<"$enabled"); do
            missing[$label]+="feature $feature removed, which the released ${sibling_features["$name $feature"]} enables"$'\n'
        done
        # Any published library may be where another crate's items moved to (see reexports.py).
        source_ids[$lib]=$id
        if [[ $private == "[]" ]]; then
            source_features[$lib]=--all-features
            source_features["$lib.siblings"]=--all-features
        else
            source_features[$lib]=--features=$(jq --binary -r 'join(",")' <<<"$public")
            source_features["$lib.siblings"]=--features=$(jq --binary -r --argjson held "$held" '. + $held | join(",")' <<<"$public")
        fi
        wanted rust "$name" || continue
        version=${releases[$name]:-}
        if [[ -n "$version" ]]; then
            features=$(jq --binary -cs --arg v "$version" --argjson private "$private" --argjson public "$public" '.[] | select(.vers == $v)
                | (.features // {}) + (.features2 // {}) | keys
                | map(select(. as $f | ($private | index(["_" + $f]) | not) or ($public | index([$f]))))' "$out/rust/$name.index")
            dependencies+="$name = { version = \"=$version\", features = $features }"$'\n'
        elif [[ -n "$cut" ]]; then
            features='[]'
        else
            row "$name" unpublished new
            continue
        fi
        for tag in "" .siblings; do
            i=${#crates[@]}
            if [[ -n "$tag" ]]; then
                [[ "$enabled" != "[]" ]] || continue
                isolated[$i]=$(jq --binary -r --argjson held "$held" '. + $held | join(",")' <<<"$public")
                isolated_released[$i]=$(jq --binary -c --argjson enabled "$enabled" \
                    'map(select(startswith("_") | not)) + $enabled | unique' <<<"$features")
                labels+=("$label")
            else
                # Either side's, so deleting a crate's last private feature still diffs it alone.
                # It stays out of the shared builds, which would document it only to be overwritten.
                if [[ $private != "[]" || $(jq --binary 'any(.[]; startswith("_"))' <<<"$features") == true ]]; then
                    isolated[$i]=$(jq --binary -r 'join(",")' <<<"$public")
                    isolated_released[$i]=$(jq --binary -c 'map(select(startswith("_") | not))' <<<"$features")
                else
                    current+=(-p "$id")
                    current_libs+=("${lib//-/_}")
                fi
                labels+=("$name")
            fi
            # Keep hits in the manifest so partial hits resolve the same dependencies
            # as cold builds. The cut also changes which targets count as libraries.
            if [[ -n "$version" ]]; then
                key=$(printf '%s\n' "$rustdoc_version" "$flags" "$script_hash" "$cut" "$name" "$version" \
                    "$features" "${isolated_released[$i]:-}" "${locked[$name]}" | git hash-object --stdin)
                keys[i]=$cache/$key.json
                copy=$docs/cached/$name$tag.json
                if cp "${keys[i]}" "$copy" 2>/dev/null; then
                    touch -c "${keys[i]}"
                    baseline_json[i]=$copy
                    hits=$((hits + 1))
                else
                    misses=$((misses + 1))
                fi
            fi
            crates+=("$name")
            tags+=("$tag")
            libs+=("$lib")
            versions+=("$version")
            ids+=("$id")
        done
    done <<<"$packages"

    # A release without a library, or with another name for it, shows here.
    if ((hits)); then
        echo "api-diff: reusing $hits cached Rust baseline(s)" >&2
    fi
    if ((misses)); then
        local metadata
        baseline_package "${manifest%/*}" Cargo.lock "$dependencies"
        metadata=$(cargo metadata --manifest-path "$manifest" --format-version 1)
        packages=$(jq --binary -r --arg cut "$cut" '.packages[] | select(.source != null) |
            "\(.name) \(.version) \([.targets[] | select(.kind | index("lib") or index("rlib") or ($cut != "" and index("proc-macro"))) | .name][0] // "-")"' <<<"$metadata")
        while read -r name version lib; do
            released["$name $version"]=$lib
        done <<<"$packages"
    fi
    for i in "${!crates[@]}"; do
        [[ -n "${versions[i]}" ]] || continue
        if [[ -v "baseline_json[i]" ]]; then
            # A zero-byte entry records a release without a Rust library.
            [[ ! -s "${baseline_json[i]}" ]] || continue
        elif [[ "${released["${crates[$i]} ${versions[$i]}"]:--}" == - ]]; then
            staged=$(mktemp "$cache/.staged.XXXXXX")
            mv "$staged" "${keys[i]}"
        else
            if [[ ! -v "isolated[$i]" ]]; then
                baseline+=(-p "${crates[$i]}@${versions[$i]}")
                lib=${released["${crates[$i]} ${versions[$i]}"]}
                baseline_libs+=("${lib//-/_}")
            fi
            continue
        fi
        if [[ -n "$cut" ]]; then
            versions[i]=
        else
            row "${labels[$i]}" "${versions[$i]} (no library)" new
            unset "crates[$i]"
        fi
    done

    # Each job line is the libraries, the directory for their JSON, and the arguments (isolated.py).
    local jobs=()
    # Without a `-p`, Cargo would document every default member.
    if ((${#current[@]})); then
        jobs+=("${current_libs[*]}"$'\t'"$docs/current"$'\t'"$(tabbed --locked --no-deps --all-features "${current[@]}")")
    fi
    if ((${#baseline[@]})); then
        jobs+=("${baseline_libs[*]}"$'\t'"$docs/baseline"$'\t'"$(tabbed --manifest-path "$manifest" --no-deps "${baseline[@]}")")
    fi
    for i in "${!isolated[@]}"; do
        tag=${tags[$i]}
        # Unset above when the release has no library.
        [[ -n ${crates[$i]:-} ]] || continue
        jobs+=("${libs[$i]//-/_}"$'\t'"$docs/current$tag"$'\t'"$(tabbed --locked --no-deps "--features=${isolated[$i]}" -p "${ids[$i]}")")
        [[ -n "${versions[$i]}" && ! -v "baseline_json[i]" ]] || continue
        dir=$root/target/api-diff-baseline/crate-${crates[$i]}$tag
        # The versions the shared baseline resolved, without unifying private features from dependents.
        baseline_package "$dir" "${manifest%/*}/Cargo.lock" \
            "${crates[$i]} = { version = \"=${versions[$i]}\", features = ${isolated_released[$i]} }"
        lib=${released["${crates[$i]} ${versions[$i]}"]}
        jobs+=("${lib//-/_}"$'\t'"$docs/baseline$tag"$'\t'"$(tabbed --manifest-path "$dir/Cargo.toml" --no-deps -p "${crates[$i]}@${versions[$i]}")")
    done
    if ((${#jobs[@]})); then
        printf '%s\n' "${jobs[@]}" |
            RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS="$flags" python3 sh/api-diff/isolated.py "$lanes" "$out/rust/workspace.json"
    fi

    # Every check at once, up to the CPUs; the rows below keep the crates' order.
    local cpus
    cpus=$(moq_workers)
    for i in "${!crates[@]}"; do
        [[ -n "${versions[$i]}" ]] || continue
        name=${crates[$i]}
        tag=${tags[$i]}
        if [[ ! -v "baseline_json[i]" ]]; then
            lib=${released["$name ${versions[$i]}"]}
            baseline_json[i]=$docs/baseline$tag/${lib//-/_}.json
            staged=$(mktemp "$cache/.staged.XXXXXX")
            cp "${baseline_json[i]}" "$staged"
            mv "$staged" "${keys[i]}"
        fi
        while (($(jobs -rp | wc -l) >= cpus)); do
            wait -n || true
        done
        semver_check "$name" "${baseline_json[i]}" "$docs/current$tag/${libs[$i]//-/_}.json" "$out/rust/$name$tag" &
    done
    wait

    for i in "${!crates[@]}"; do
        name=${crates[$i]}
        tag=${tags[$i]}
        new=$docs/current$tag/${libs[$i]//-/_}.json
        if [[ -z "${versions[$i]}" ]]; then
            rust_row "${labels[$i]}" "absent at $cut" new "$new" ""
            continue
        fi
        old=${baseline_json[i]}
        log=$out/rust/$name$tag.log
        status=$(<"$out/rust/$name$tag.status")
        case "$status" in
            0) rust_row "${labels[$i]}" "${versions[$i]}" unchanged "$new" "$old" ;;
            100)
                # cargo-semver-checks sees one crate's rustdoc JSON, where an item moved to another
                # crate and re-exported at its old path reads as removed: settled below.
                if sources[$i]=$(python3 sh/api-diff/reexports.py sources "$new" "$log"); then
                    relocated+=("$i")
                else
                    rust_row "${labels[$i]}" "${versions[$i]}" break "$new" "$old" "$(semver_body "$log")"
                fi
                ;;
            *)
                cat "$log" >&2
                echo "cargo semver-checks failed on ${labels[$i]} with exit code $status" >&2
                exit 1
                ;;
        esac
    done

    # Each moved item against its released definition, through a view of the crate it moved to
    # that re-exports it at its old path.
    for i in "${relocated[@]}"; do
        name=${crates[$i]}
        tag=${tags[$i]}
        old=${baseline_json[i]}
        new=$docs/current$tag/${libs[$i]//-/_}.json
        result=re-exported
        logs=("$out/rust/$name$tag.log")
        for source in ${sources[$i]}; do
            if [[ ! -v "source_ids[$source]" ]]; then
                echo "api-diff: $name re-exports $source, which is no published library of this workspace" >&2
                result="break"
                continue
            fi
            if [[ ! -v "documented[$source$tag]" ]]; then
                # In a lane, whose documentation has been copied out by now.
                CARGO_TARGET_DIR=$lanes/0 RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS="$flags" \
                    cargo doc --locked --no-deps "${source_features[$source$tag]}" -p "${source_ids[$source]}"
                cp "$lanes/0/doc/$source.json" "$out/rust/source-$source$tag.json"
                documented[$source$tag]=1
            fi
            view=$out/rust/$name$tag-in-$source
            if ! python3 sh/api-diff/reexports.py view "$new" \
                "$out/rust/source-$source$tag.json" >"$view.json"; then
                result="break"
                continue
            fi
            semver_check "$name" "$old" "$view.json" "$view"
            status=$(<"$view.status")
            case "$status" in
                0) ;;
                100)
                    python3 sh/api-diff/reexports.py verify "$new" \
                        "$out/rust/source-$source$tag.json" "$view.log" || { result="break" && logs+=("$view.log"); }
                    ;;
                *)
                    cat "$view.log" >&2
                    echo "cargo semver-checks failed on ${labels[$i]}'s items in $source with exit code $status" >&2
                    exit 1
                    ;;
            esac
        done
        # The logs fail the items a verified move settled, so only a break shows them.
        body=
        [[ "$result" != break ]] || body=$(semver_body "${logs[@]}")
        rust_row "${labels[$i]}" "${versions[$i]}" "$result" "$new" "$old" "$body"
    done
}

# The arguments as the tab-separated fields of an isolated.py job.
tabbed() {
    local IFS=$'\t'
    printf '%s' "$*"
}

# Write the package in $1 that depends on the releases in $3, resolved from the lockfile $2. One
# written from the same inputs stays as Cargo left it, so the next run resolves and rebuilds nothing.
baseline_package() {
    local dir=$1 lock=$2 manifest
    # Its own workspace, so the repository's does not claim it.
    manifest=$'[package]\nname = "api-diff-baseline"\nversion = "0.0.0"\nedition = "2024"\npublish = false\n\n[workspace]\n\n[dependencies]\n'$3
    # Cargo rewrites Cargo.lock, so seed.lock keeps what it started from. Written last, it also
    # marks the package whole.
    if cmp -s "$lock" "$dir/seed.lock" && cmp -s "$dir/Cargo.toml" <(printf '%s\n' "$manifest"); then
        return
    fi
    rm -f "$dir/seed.lock"
    mkdir -p "$dir/src"
    : >"$dir/src/lib.rs"
    printf '%s\n' "$manifest" >"$dir/Cargo.toml"
    # Cargo keeps a lockfile's versions where they satisfy the manifest and drops the rest.
    cp "$lock" "$dir/Cargo.lock"
    cp "$lock" "$dir/seed.lock"
}

# Check a crate's current JSON ($3) against its baseline's ($2), into $4.log and $4.status.
semver_check() {
    local status=0
    cargo semver-checks check-release --color never --release-type minor -p "$1" \
        --baseline-rustdoc "$2" --current-rustdoc "$3" >"$4.log" 2>&1 || status=$?
    echo "$status" >"$4.status"
}

# Keep semver-checks authoritative for breaks, even when a crate also gained items.
rust_row() {
    local name=$1 version=$2 result=$3 new=$4 old=$5 body=${6:-} diff
    # Set by rust(): what a sibling's release turns on and this crate no longer has.
    if [[ -n "${missing[$name]:-}" ]]; then
        result="break"
        body=${missing[$name]%$'\n'}${body:+$'\n\n'$body}
    fi
    if [[ -n "$cut" ]]; then
        diff=$(python3 sh/api-diff/rustdoc-additions.py "$new" ${old:+"$old"})
        if [[ -n "$diff" ]]; then
            [[ "$result" != unchanged ]] || result=additions
            body="${body:+$body$'\n\n'}$diff"
        fi
    fi
    row "$name" "$version" "$result" "$body" text
}

# Each failed lint's title and the items it failed on in the semver-checks logs, with
# paths relative to the checkout or the crates.io source.
semver_body() {
    grep -hvE '^ *(Parsing|Parsed|Checked|Finished) ' "$@" |
        sed -E "/^Description:$/,/^ +impl: /d; s|$root/||g; s|[^ ]*/registry/src/[^/]+/||g"
}

# Each published `@moq/*` package's committed API reports against reports this
# checkout's renderer (js/common/api.ts) draws from the base branch's source, so
# a change to the renderer never reads as a change to the API. `just check`
# checks the committed reports against the code on every PR.
js() {
    require_base
    local manifest dir name file entry namespace surface key cache staged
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
        jq --binary -e "$published" "$manifest" >/dev/null || continue
        name=$(jq --binary -r .name "$manifest")
        js_dirs[$name]=${manifest%/package.json}
        js_versions[$name]=-
    done
    # Captured first, since a process substitution's failure would not stop the run.
    manifests=$(git ls-tree -r --name-only "$base" -- js | grep -E '^js/[^/]+/package\.json$' || true)
    while read -r manifest; do
        [[ -n "$manifest" ]] || continue
        entry=$(git show "$base:$manifest")
        jq --binary -e "$published" <<<"$entry" >/dev/null || continue
        name=$(jq --binary -r .name <<<"$entry")
        js_versions[$name]=$(jq --binary -r .version <<<"$entry")
    done <<<"$manifests"
    # Sorted, since an associative array iterates in hash order and the report's rows should not shuffle.
    while read -r name; do
        wanted js "$name" || continue
        dir=${js_dirs[$name]:-/nonexistent}
        while read -r file; do
            # `<entrypoint>.api.md`, or `<entrypoint>.<Namespace>.api.md` for a namespace it declares.
            entry=${file%.api.md}
            namespace=
            if [[ "$entry" == *.* ]]; then
                namespace=${entry##*.}
                entry=${entry%.*}
            fi
            surface=$name/$entry
            [[ "$entry" != index ]] || surface=$name
            surface+=${namespace:+ $namespace}
            compare js "$surface" "${js_versions[$name]}" "$out/js/baseline/$name/$file" "$dir/api/$file"
        done < <(find "$out/js/baseline/$name" "$dir/api" -name '*.api.md' -printf '%f\n' 2>/dev/null | sort -u)
    done < <(printf '%s\n' "${!js_versions[@]}" | LC_ALL=C sort)
}

ffi() {
    sh/api-diff/ffi.sh "$out/ffi" ${minor:+--since-minor "$minor"}
    local surface baseline file
    while IFS=$'\t' read -r surface baseline file; do
        compare ffi "$surface" "$baseline" "$out/ffi/baseline/$file" "$out/ffi/current/$file"
    done <"$out/ffi/surfaces.tsv"
}

# Each published package's minimum runtime or toolchain; one row when none moved.
floors() {
    require_base
    # Captured first, since a process substitution's failure would not stop the run.
    local moved surface baseline result
    moved=$(python3 sh/api-diff/floors.py "$base")
    if [[ -z "$moved" ]]; then
        row "runtime floors" "$base" unchanged
        return
    fi
    while IFS=$'\t' read -r surface baseline result; do
        row "$surface" "$baseline" "$result"
    done <<<"$moved"
}

# The backends share no output, so they run at once, each in a process group of its own: one that
# fails, or an interrupt, stops the others with everything they started.
declare -A running=()
local_lanes=
stop() {
    local pid
    for pid in "${!running[@]}"; do
        kill -- "-$pid" 2>/dev/null || true
    done
    wait
    if [[ -n "$local_lanes" ]]; then rm -rf "$local_lanes"; fi
}
trap stop EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
set -m
for backend in "${backends[@]}"; do
    # The supervisor outlives both rustdoc passes, even if a sibling backend
    # fails and we terminate the entire Rust process group. Keep CI lanes warm.
    if [[ "$backend" == rust && "${GITHUB_ACTIONS:-}" != true && -z "$local_lanes" ]]; then
        mkdir -p "$root/target/api-diff-lanes"
        local_lanes=$(mktemp -d "$root/target/api-diff-lanes/run.XXXXXX")
    fi
    rows=$out/$backend.rows.md
    details=$out/$backend.details.md
    : >"$rows"
    : >"$details"
    ("$backend" 2>&1 | sed -u "s/^/$backend: /" >&2) &
    running[$!]=$backend
done
set +m
while ((${#running[@]})); do
    status=0
    wait -n -p finished "${!running[@]}" || status=$?
    backend=${running[$finished]}
    unset "running[$finished]"
    if ((status)); then
        echo "api-diff: $backend failed" >&2
        exit "$status"
    fi
done

# In the backends' order, whichever finished first.
printf '| Surface | Baseline | Result |\n| --- | --- | --- |\n' >"$summary"
for backend in "${backends[@]}"; do
    cat "$out/$backend.rows.md" >>"$summary"
done

{
    echo "# Public API diff"
    echo
    if [[ -n "$cut" ]]; then
        echo "Public API changes since $cut (JS baseline: $base)."
    else
        echo "Each surface against its last published release. Feature PRs mark breaks with ! and describe migration in Impact; the breaking cut writes MIGRATE.md sections. A backport must have no API breaks."
    fi
    if [[ -n "$changed" ]]; then
        echo
        echo "Only the surfaces the diff since $changed can change: ${backends[*]:-none}."
    fi
    echo
    cat "$summary"
    changes=$(for backend in "${backends[@]}"; do cat "$out/$backend.details.md"; done)
    if [[ -n "$changes" ]]; then
        printf '\n## Changes\n%s\n' "$changes"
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
    echo "api-diff: a published API or runtime floor changed incompatibly; backports must keep it" >&2
    exit 1
fi
