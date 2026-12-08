# [M] Prove moq-auth grant narrowing, prefix-boundary, and revocation invariants with Verus

## Goal

Verus proofs (in a verify-only package wired into Nightly `just rs verify`, with zero Verus build cost on plain builds) prove three core security invariants in `rs/moq-auth` (`grant.rs`, `access.rs`, `path.rs`, `lease.rs`, `set.rs`): grant narrowing/intersection monotonicity, canonical prefix-boundary soundness (no prefix confusion, separator escape, or hidden `.` segment leaks), and irreversible expiry/revocation.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `rs/moq-auth` Verus security proofs out of monolithic `relay-and-auth.md` with named properties.

Scope:
- Prove in Verus (`nix develop .#verus --command just rs verify`):
  1. **Narrowing monotonicity:** intersecting or delegating a grant never widens publish/subscribe prefixes, request kinds, or lease lifetimes beyond its parent.
  2. **Path boundary soundness:** canonical prefix matching never matches `foo` against `foobar`, never bypasses separators, and enforces hidden leading-`.` segment exclusions.
  3. **Expiry and revocation irreversibility:** once expired or revoked, a lease/token never transitions back to authorized on clock advance or refresh races.
- Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.
