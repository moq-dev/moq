# shellcheck shell=bash disable=SC2154
# The Rattle crates, whose proofs `snek` checks.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# A port pins the Rust it came from. Either side of a pin change checks the whole translation.
rattle_full='^(snek\.toml$|sh/rattle(-rust)?\.sh$|rattle/Cargo\.(toml|lock)$|rattle/harness-build/|rattle/[^/]+/ported\.txt$'
for ported in rattle/*/ported.txt; do
    [[ -f "$ported" ]] || continue
    while read -r _ path; do rattle_full+="|${path//./\\.}\$"; done <"$ported"
done
module rattle '^rattle/' full="$rattle_full)" \
    tools='snek jq cargo python3' flake=rattle2 memo

# Both runners use the same snek.toml graph. A deleted crate's former users changed with it.
rattle_crates() {
    local crate manifest
    while read -r crate; do
        [[ ! -f "rattle/$crate/snek.toml" ]] || crates+=("$crate")
    done < <(sed -nE 's#^rattle/([^/]+)/.*#\1#p' "$selecting" | sort -u)
    # The harnesses also share Rust test code outside the Snek graph.
    if grep -q '^rattle/test-support/' "$selecting"; then
        for manifest in rattle/*/Cargo.toml; do
            if [[ -f "${manifest%/*}/snek.toml" ]] && grep -q 'rattle-test-support' "$manifest"; then
                crate=${manifest#rattle/}
                crates+=("${crate%/*}")
            fi
        done
    fi
}

# Rust dependencies, fixtures and toolchain inputs outside the Snek graph.
rattle_inputs='^(rs/|vectors/|\.cargo/|\.config/|Cargo\.(toml|lock)$|rust-toolchain\.toml$|flake\.(nix|lock)$)'

check_rattle() {
    local crates=()
    # A mixed diff can change path dependencies or fixtures outside the Snek graph.
    # Widen an already selected run, without selecting Rattle for every Rust edit.
    if ! whole rattle && ! reads_moved_input rattle &&
        ! grep -qE "$rattle_inputs" "$selecting"; then
        rattle_crates
        if ((${#crates[@]} == 0)); then
            run bash sh/local.sh just rattle
            return
        fi
    fi
    # The task records a pass for every harness. Scoped runs bypass that cache entirely.
    if cached && ((${#crates[@]} == 0)); then
        task --only rattle
    else
        run bash sh/local.sh just rattle
        run bash sh/local.sh just rattle-rust "${crates[@]}"
    fi
}

# Linux only. Locally each harness is a task of quest.toml's, since a cached pass must not cover one that did not run,
# and `memo` holds while quest caches no Cargo task here (it refuses .cargo/config.toml's `include`).
# Keep this out of full=, which would run one aggregate task instead of the per-harness tasks.
rattle_miri_full="$rattle_inputs"'|^((snek\.toml|sh/rattle-rust\.sh|rattle/Cargo\.(toml|lock))$|rattle/harness-build/)'
module rattle_miri "^rattle/|$rattle_miri_full" \
    tools='snek cargo nix python3' flake=rattle2 compiles=check strict pr=false memo

check_rattle_miri() {
    if [[ "$OSTYPE" != linux* ]]; then
        say "rattle_miri: skipping; Miri gates on Linux"
        return
    fi
    local crates=() crate harnesses only=()
    if [[ -z "$all" ]] && ! reads_moved_input rattle_miri && ! edited rattle_miri &&
        ! grep -qE "$rattle_miri_full" "$selecting"; then
        rattle_crates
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
