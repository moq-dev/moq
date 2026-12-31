# [M] Split moq-relay web.rs monolith and unify Lease/Refresh auth state machine

## Goal

Decompose two high-churn, bug-prone surfaces in `rs/moq-relay` without changing public APIs or HTTP endpoints (`just api-diff --deny`):

1. **Split `rs/moq-relay/src/web.rs` (3,880 LOC) into focused submodules** (`web/{config,tls,accept,cors,announced,fetch}.rs` and `web/test.rs`), separating CLI/TOML config, HTTPS/ACME TLS setup, protocol demuxing (`WebAcceptor` / `SetConnectionExtensions`), route-scoped CORS, `/announced`, and `/fetch` + shared `source::Limit` gating.
2. **Unify `Lease` (`rs/moq-relay/src/auth.rs`) and `Refresh` (`rs/moq-relay/src/auth/refresh.rs`) revalidation state transitions** behind one small shared state machine so revalidation updates (`admitted.tier`, `admitted.label`, `admitted.publisher`, `LiveTier`, and ended-credential verdicts on reissue) happen in one place and cannot diverge.

Non-goals: changing relay HTTP routes, CORS behavior, or CLI/TOML config keys; migrating peer limits onto `origin::Scope` (tracked in [origin-scope/session.md](/quest/0.23/origin-scope/session.md)); graduating `moq-auth` itself to Rattle (tracked in [moq-auth-rattle](/quest/0.24/moq-auth-rattle/README.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ split `rs/moq-relay/src/web.rs` and unify `Lease`/`Refresh` state transitions in `0.23.x` to eliminate the structural causes behind CORS/fetch/reissue/stale-tier drift (rejected: leaving `web.rs` as a 3.9k-LOC monolith and keeping duplicated `Lease`/`Refresh` transition code).

### Steps

1. **Modularize `rs/moq-relay/src/web.rs`:**
   - Extract `web/config.rs`, `web/tls.rs`, `web/accept.rs`, `web/cors.rs`, `web/announced.rs`, `web/fetch.rs`, and move the 2,310 lines of inline tests into `web/test.rs` (or per-submodule test files), keeping `web/mod.rs` as a clean facade.
   - Ensure `/announced` and `/fetch` share one `source::Limit` helper and public GET routes explicitly own their CORS layer.
2. **Unify `Lease` and `Refresh` revalidation transitions:**
   - Extract a small pure transition struct shared by `rs/moq-relay/src/auth.rs` and `rs/moq-relay/src/auth/refresh.rs` that owns `Admitted` metadata (`tier`, `label`, `publisher`), `LiveTier` updates, and connection-credential end/reissue verdicts.
   - Add unit/model tests driving single-lease and multi-credential revalidation, expiry, and reissue races through the shared state machine.
3. **Verify:** Run `just rs fast moq-relay`, `just api-diff --deny`, and `just check`.

Public API: none. Wire: none.

## Related

- [Bound relay /fetch and cluster HTTP client, fix HTTP/1.1 shutdown hang, and fix CORS/refresh edge cases](/quest/0.22.0/relay-fetch-bounds-and-shutdown.md) - immediate `0.22.0` bug fixes ahead of this split
- [Dynamic origin scoping and broadcast ownership](/quest/0.23/origin-scope/README.md) - migrates peer limits onto `origin::Scope` in `0.23`
