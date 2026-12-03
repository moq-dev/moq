# [M] Keep a claim's routing identity stable when a job route retires

## Goal

A request routed through a claim across relays never fails `Unroutable` when a sibling job's exact route (`Request::route` / `request.route()`) retires. Each job's stream carries its own identity while the claim keeps its routing identity stable across job retirements, avoiding both the multi-hop race and mesh-wide prefix re-announces on every job end. Non-goals: changing how unrelated routes or restarts switch identities.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10443](https://github.com/moq-dev/moq/issues/10443)): ✅ stop rotating the claim's routing identity when a sibling job's exact route retires (`claim.advance()`), keeping the claim's routing identity stable and giving each job's stream its own identity (rejected: keeping `claim.advance()` and tolerating superseded claim refusals before any track answers).

Caused by [moq-dev/moq#8063](https://github.com/moq-dev/moq/pull/8063), which lent a claim's identity to a job's exact route and rotated the claim's identity (`shared.advance` in `rs/moq-net/src/model/origin.rs`, `claim.advance` in `js/net/src/origin.ts`) whenever a lent job route retracted. Across relays, a concurrent request pinned to the old claim identity (`I1`) hits `origin.lookup(path, Some(I1))` after a hop processes `endedId(I1)` and fails `Unroutable` (reproduced 4/40 times in a 3-relay integration test; roughly `1 - e^(-lambda * R)` under steady job churn), while every job end re-announces the claim's prefix across the mesh.

Placed in `m2` (gating [lite-07 finalization](/quest/m2/lite07-finalize.md) and the `0.22.0` cut) because revising `#8063`'s claim-lending semantics touches Rust, JS, FFI/wrapper expectations, `doc/concept/identity.md`, and `drafts/draft-lcurley-moq-lite.md`.

Guidance:

- Remove claim identity lending and `claim.advance()` rotation on job route retirement in both `rs/moq-net/src/model/origin.rs` and `js/net/src/origin.ts`, giving each job's exact route its own stream identity while leaving the claim's routing identity intact.
- Check how a client that first queried through the claim transitions to a job's exact route without hanging or splicing streams (see [moq-dev/moq#10008](https://github.com/moq-dev/moq/pull/10008) and [js-claim-refused-exact-route](/quest/m3/js-claim-refused-exact-route.md)).
- Update `doc/concept/identity.md`, `drafts/draft-lcurley-moq-lite.md`, and any bindings/tests that asserted `#8063`'s lending behavior.
- Add multi-hop (latency-bearing relay) regression tests in Rust and JS where one job route beneath a claim retires concurrently with a new request to a sibling path under the same claim.

Public API: check whether any claim/job identity docs or `RouteOptions` expectations change across Rust, JS, and FFI. Wire: check `drafts/draft-lcurley-moq-lite.md` claim/identity semantics before lite-07 freezes.

## Closes

- [#10443](https://github.com/moq-dev/moq/issues/10443)

## Related

- [JS front ends tracks refused by a superseded claim](/quest/m3/js-claim-refused-exact-route.md) - related claim refusal handling in `@moq/net`
