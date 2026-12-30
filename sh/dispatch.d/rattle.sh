# shellcheck shell=bash disable=SC2154
# The Rattle crates, whose proofs `snek` checks.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# An edit to the Rust that a crate's ported.txt pins selects it too, since sh/rattle.sh then fails.
rattle_scope='^(snek\.toml$|rattle/'
for ported in rattle/*/ported.txt; do
    [[ -f "$ported" ]] || continue
    while read -r _ path; do rattle_scope+="|${path//./\\.}\$"; done <"$ported"
done
module rattle "$rattle_scope)" \
    tools='snek jq cargo' flake=rattle2

check_rattle() {
    if cached; then
        task --only rattle
    else
        run bash sh/local.sh just rattle
        run bash sh/local.sh just rattle-rust
    fi
}

# The harnesses that a changed crate reaches, under Miri, or all of them once their runner or a pin changes: the flake pins
# the nightly. Linux only. Locally each is a task of quest.toml's, since a cached pass must not cover one that did not run,
# and `memo` holds while quest caches no Cargo task here (it refuses .cargo/config.toml's `include`).
module rattle_miri '^(snek\.toml$|rattle/|sh/rattle-rust\.sh$|flake\.(nix|lock)$)' \
    tools='snek cargo nix python3' flake=rattle2 compiles=check strict memo

check_rattle_miri() {
    if [[ "$OSTYPE" != linux* ]]; then
        say "rattle_miri: skipping; Miri gates on Linux"
        return
    fi
    local crates=() crate harnesses only=()
    if [[ -z "$all" ]] && ! reads_moved_input rattle_miri &&
        ! grep -qE '^(snek\.toml|sh/rattle-rust\.sh|flake\.(nix|lock))$' "$selecting"; then
        # A deleted crate has no harness left, and its former users changed with it.
        while read -r crate; do
            [[ ! -f "rattle/$crate/snek.toml" ]] || crates+=("$crate")
        done < <(sed -nE 's#^rattle/([^/]+)/.*#\1#p' "$selecting" | sort -u)
        if ((${#crates[@]} == 0)); then
            say "rattle_miri: no crate changed; skipping"
            return
        fi
    fi
    if ! cached; then
        run bash sh/local.sh just rattle-rust miri "${crates[@]}"
        return
    fi
    harnesses=$(bash sh/rattle-rust.sh miri --list "${crates[@]}")
    for crate in $harnesses; do only+=(--only "rattle_miri_$crate"); done
    if ((${#only[@]} == 0)); then
        say "rattle_miri: no harness reaches ${crates[*]}; skipping"
        return
    fi
    task "${only[@]}"
}
