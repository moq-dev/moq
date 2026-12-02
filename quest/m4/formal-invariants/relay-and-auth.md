# [L] Prove implicit security, isolation, and lifecycle invariants in moq-auth and moq-relay

## Goal

Every unverified implicit security, isolation, resource-bound, and lifecycle invariant in `rs/moq-auth` and `rs/moq-relay` is systematically extracted and either proved at code level (Verus and `kla`, plus Kani where bounded byte/token parsing fits) or refuted with a concrete counterexample (fixed inline when small and non-breaking, or filed as a reproducible fix quest).

Boundaries and non-goals: `moq-net` wire-level auth framing bounds are checked pre-freeze by the lite-07 wire bounds audit ([moq-dev/moq#10074](https://github.com/moq-dev/moq/pull/10074)); route-algebra convergence stays in Agda (`rs/moq-net/verify/route-algebra/`); no new TLA+ models; Rust proofs only.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- ✅ Pillar 4 (`moq-relay` + `moq-auth`) runs in `m4` using code-level proofs (`kio::model`, Verus, and Kani where bounded parsing fits), with no new TLA+ models.
- ✅ Fix small non-breaking root causes inline; file reproducible fix quests for larger counterexamples.

Decided 2026-12-01 (maintainer, /quest-import of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ these checks run on `kla` once [moq's model checks run on kla](/quest/m4/formal-invariants/kla.md) lands, liveness (auth-refresh propagation, cluster handoff, and drain termination) with `kla::live` (rejected: a liveness checker built into `kio::model`; TLC for liveness).

Scope of implicit invariants to extract and check:
1. **`rs/moq-auth` grant and path-scoping invariants** (`grant.rs`, `access.rs`, `claims.rs`, `path.rs`, `lease.rs`, `refusal.rs`, `set.rs`, `wire.rs`, `key.rs`):
   - **Monotonicity under narrowing/intersection:** intersecting or delegating a grant never widens publish/subscribe prefixes, request kinds, or lease lifetimes beyond its parent.
   - **Path boundary soundness:** canonical prefix matching never suffers prefix-confusion (e.g. `foo` matching `foobar`), escape/separator bypass, or hidden-segment (`.`) leaks.
   - **Expiry and revocation:** an expired or revoked lease/token never transitions back to authorized on clock advance or refresh races.
2. **`rs/moq-relay` isolation, limits, and lifecycle invariants** (`auth.rs`, `auth/`, `cluster/`, `handoff.rs`, `limits.rs`, `cache.rs`, `session.rs`, `shutdown.rs`, `nodes.rs`, `refusals.rs`):
   - **Auth refresh and revocation propagation:** narrowing or revoking a session's grants withdraws affected announcements, routes, and active subscriptions without leaving stale access open.
   - **Tenant isolation and peer bounds:** a single peer or tenant cannot exhaust shared session/cache/route/refusal tables or cause cross-tenant broadcast visibility leaks.
   - **Cluster handoff and graceful shutdown/drain:** cluster peer reconnect/handoff and shutdown drain terminate cleanly without stranding live sessions or leaking cluster routes (`kla::live`).

Guidance:
- Keep fast `kla` checks in `cargo nextest` (`just check`); place Verus proofs in a verify-only package wired into `rs/justfile`'s `verify` recipe (`nix develop .#verus --command just rs verify`) so Nightly checks them and plain builds compile no Verus crate.

Public API: none. Wire: none.

## Required

- [moq's model checks run on kla](/quest/m4/formal-invariants/kla.md) - checks auth-refresh propagation, cluster handoff, and drain termination liveness

## Related

- [Tenant leak checks](/quest/m4/tenant-leak-checks.md) - integration checks complementing formal isolation proofs
- [Relay handoff routes](/quest/m4/relay-handoff-routes.md) - cluster handoff routing behavior
- [A route's forwarding and advertising decide reachability in one place](/quest/m4/route-forward-states.md) - relay reachability and waiting invariants
