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
