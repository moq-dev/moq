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

# proof verus|kani CRATE DEPS: registers one crate's proof, selected by the
# sources it compiles: the crate and DEPS, the workspace crates its build reads
# (directories under rs/), plus the manifests and pins every build shares.
# sh/quest-tasks.test.py holds DEPS to `cargo metadata`, and the crates to
# rs/manual.just's recipes.
proof() {
    local kind=$1 crate=$2 name=$1_${2//-/_} recipe=kani dir pattern
    [[ "$kind" != verus ]] || recipe=verify
    pattern="^(rs/$crate/verify[^/]*/"
    for dir in "$crate" $3; do pattern+="|rs/$dir/(src/|build\.rs\$|Cargo\.toml\$)"; done
    pattern+="|Cargo\.(toml|lock)\$|rust-toolchain\.toml\$|\.cargo/|flake\.(nix|lock)\$|nix/$kind\.nix\$|rs/manual\.just\$)"
    module "$name" "$pattern" tools="$proof_tools" lane="$kind" strict
    eval "check_$name() { check_proof $name nix develop .#$kind --command just rs $recipe $crate; }"
}

# Slowest first. Each kind shares a lane, as its crates share a target directory.
proof kani kuic 'kio kio/macros kongest moq-crypto'
proof kani kixel-net 'kio kio/macros'
proof kani moq-net 'kio kio/macros kixel-net'
proof kani kuic-sock 'kio kio/macros'
proof kani moq-uring 'kio kio/macros kixel-net kongest kuic kuic-sock moq-crypto moq-net'
proof kani kongest 'kio kio/macros'
proof kani moq-auth 'kio kio/macros kixel-net moq-crypto moq-net'
proof verus moq-net 'kio kio/macros kixel-net'
proof verus kio 'kio/macros'
proof verus kongest ''
proof verus moq-relay ''

# Its recipe is one Nix build, so an unchanged proof is already in the store.
module agda '^(rs/kixel-net/(verify/route-algebra|src/route)/|flake\.(nix|lock)$|nix/route-proof\.nix$|test/justfile$)' \
    tools="$proof_tools" strict
check_agda() { check_proof agda just test route-proof; }
