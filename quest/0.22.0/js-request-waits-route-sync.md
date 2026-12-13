# [M] Hold js/net request and follow until covering routes sync before asking a local claim

## Goal

`Origin.request` and `Origin.follow` in `js/net/src/origin.ts` wait until no session still owes an initial announcement set covering the path before resolving through a local claim or broadcast, then rank local and peer routes together, matching Rust's `origin::Consumer::request` since [moq-dev/moq#11600](https://github.com/moq-dev/moq/pull/11600).

Non-goals: wall-clock timers, delaying requests on origins with nothing syncing, or changing when `synced(path)` reports absence.

## Plan

- `#resolve` seeds a new slot's route with `this.#state.route(path, {})` at creation, and `route` calls `entry.server.enqueue(path)` on the winning local claim at once, even while `snapshots` still holds a covering prefix. Defer that seed (and any enqueue) while `#state.snapshots` covers the path, re-resolving from `addSnapshot`'s landing (`settle`), so a costly or full local claim is never asked before a cheaper peer route lands.
- Keep the immediate seed whenever nothing covering the path is syncing.
- Tests in `js/net` mirroring Rust's `rs/moq-net/tests/integration/request_sync.rs` and the `peers_sync` unit tests in `rs/moq-net/src/model/origin/tests.rs`: a refusing and an accepting costly local claim against a cheaper peer claim arriving before sync, a local-only request resolving once sync lands, and a local broadcast resolving at the moment its session syncs.

## Related

- [Rust follow waits for route sync](/quest/0.22.0/follow-waits-route-sync.md) - the Rust `follow` counterpart
