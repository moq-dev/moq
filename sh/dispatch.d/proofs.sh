# shellcheck shell=bash disable=SC2154
# The formal proofs: Verus and Kani per crate, and the Agda route algebra.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# Each proof runs in its own pinned shell, which exists only on Linux.
proof_tools=
[[ "$OSTYPE" != linux* ]] || proof_tools=nix

check_proof() {
    local task=$1
    shift
    if [[ "$OSTYPE" != linux* ]]; then
        say "$action: skipping $task; its proof shell is Linux only"
    elif cached; then
        task --only "$task"
    else
        run bash sh/local.sh "$@"
    fi
}

# Proof files can live anywhere in the crate. Read both sides so deleting
# a harness or removing its last marker still runs the proof. Only a grep
# miss (status 1) may skip it, and new files count before they are staged.
kani_changed() {
    local crate=${1#kani_} path
    crate=${crate//_/-}
    # Match kani as a cfg argument, including cfg(all(kani, target_os = "linux")).
    local paths=() markers=(-E -e 'kani::proof' -e 'cfg(_attr)?\((.*[(,])?[[:space:]]*kani[[:space:]]*[,)]')
    while IFS= read -r path; do
        case "$path" in
            rs/manual.just | nix/kani.nix | rs/"$crate"/verify*/*) return 0 ;;
            rs/"$crate"/*) paths+=("$path") ;;
        esac
    done <"$changed"
    ((${#paths[@]})) || return 1
    if git --literal-pathspecs grep -q --untracked "${markers[@]}" -- "${paths[@]}"; then
        return 0
    elif [[ $? != 1 ]]; then
        return 2
    fi
    git --literal-pathspecs grep -q "${markers[@]}" "$CHANGED_BASE" -- "${paths[@]}"
}

# Verus follows the sources it compiles, including its workspace dependencies.
# Kani runs on proof or setup edits. Its cached result still depends on the
# entire build closure in quest.toml, checked by sh/quest-tasks.test.py.
proof() {
    local kind=$1 crate=$2 name=$1_${2//-/_} recipe=kani dir pattern
    if [[ "$kind" == kani ]]; then
        module "$name" "^(rs/$crate/|nix/kani\.nix\$|rs/manual\.just\$)" tools="$proof_tools" lane=kani strict pr=kani_changed
    else
        recipe=verify
        pattern="^(rs/$crate/verify[^/]*/"
        for dir in "$crate" $3; do pattern+="|rs/$dir/(src/|build\.rs\$|Cargo\.toml\$)"; done
        pattern+='|Cargo\.(toml|lock)$|rust-toolchain\.toml$|\.cargo/|flake\.(nix|lock)$|nix/verus\.nix$|rs/manual\.just$)'
        module "$name" "$pattern" tools="$proof_tools" lane=verus strict
    fi
    eval "check_$name() { check_proof $name nix develop .#$kind --command just rs $recipe $crate; }"
}

# Slowest first. Each kind shares a lane, as its crates share a target directory.
proof kani kuic
proof kani kixel-net
proof kani moq-net
proof kani kuic-sock
proof kani moq-uring
proof kani kongest
proof kani moq-auth
proof verus moq-net 'kio kio/macros kixel-net'
proof verus kio 'kio/macros'
proof verus kongest ''
proof verus moq-relay ''

# Its recipe is one Nix build, so an unchanged proof is already in the store.
module agda '^(rs/kixel-net/(verify/route-algebra|src/route)/|flake\.(nix|lock)$|nix/route-proof\.nix$|test/justfile$)' \
    tools="$proof_tools" strict
check_agda() { check_proof agda just test route-proof; }
