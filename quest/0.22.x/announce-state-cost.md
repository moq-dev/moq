# [M] Bound what a lite-07 grant change and a stacked path's readers cost

## Goal

In `rs/moq-net`, a grant change (each `AuthOk` a peer sends replaces a token's grant) costs work in what it changes rather than in every claim, prefix, and mount the session holds, and a reader resolving a path where a lite-07 peer stacked claims costs work independent of how many it stacked, up to `Limits::announces`. Measured before and after at the cap with `benches/claims.rs`.

## Plan

What an ANNOUNCE_START, ANNOUNCE_END, or ANNOUNCE_REQUEST edit costs no longer grows with the claims or prefixes held (cursor ranking, the route table's per-prefix index, the route node's edit check, and the path-byte budget, [moq-dev/moq#10998](https://github.com/moq-dev/moq/pull/10998)). What is left:

- Grant changes. A server can stream `AuthOk` replies on one auth stream, each a few bytes, and each recomputes the session's permits.
  - Subscriber side (`src/lite/subscriber/routed.rs`): `Routed::limit` re-files every claim when the limit changes, and the `permit.beyond()` loop scans the grant against every want. Index claims by path and re-file only those inside regions the old and new limits disagree on.
  - Publisher side (`src/lite/publisher/routed.rs`): `Answer::regranted` narrows every prefix, and `settle` walks every told and live claim. Visit only the prefixes and claims inside regions the change adds or drops.
- Readers at a stacked path. `RouteTable::best_route` and `ranked` (`src/model/origin.rs`), which fronts re-select through on every wake and `Selection` watches call on every change beneath them, rank every claim covering the path. `route_order` ranks by a rendezvous hash of the requested path, not the claim's own prefix, so the per-prefix ranking `Entries` keeps serves only a request for exactly that prefix. Extend `benches/claims.rs` with a reader on the stacked path, then index for it. `RouteTable::best_at_root` already ranks a cursor's root this way (the root's node index for routes filed there, and a per-root `Rooted` index, kept by the cursors rooted there, for those filed above it, judging each candidate's identity across filings; [moq-dev/moq#11581](https://github.com/moq-dev/moq/pull/11581)), so fold `best_route` into it (and `sync_cursor`'s lookup arm with it) rather than adding a third ranker; first reconcile that `best_route` judges `Closest` among serving routes only, while `best_at_root` judges it among all eligible ones ([moq-dev/moq#11322](https://github.com/moq-dev/moq/pull/11322)).

Public API: none expected. Wire: none.
