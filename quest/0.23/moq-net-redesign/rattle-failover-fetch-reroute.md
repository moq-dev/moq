# [S] Reroute moq_host fetches on parts.ticket wakeups and formalize Feed Start::Position end contract

## Goal

Fix the verified `rattle/moq_host` fetch-reroute bypass and `rattle/moq_wire_lite` `Feed` edge case introduced in [#15207](https://github.com/moq-dev/moq/pull/15207) ahead of [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md): call `parts.reroute_fetches(origin)` on `parts.ticket` wakeups in `Track::routed` (unifying fetch-cancel teardown), move `monitor: Option<&mut Monitor>` into `Desk<'_>` to remove 10+ manual parameter-threading sites, and formalize/bound the `Start::Position` + `Response::Start { start: None }` contract in `moq_wire_lite::feed::Feed`.

Non-goals: changing wire formats or `moq-lite-07`/`08` semantics; overlapping with open PR [#15208](https://github.com/moq-dev/moq/pull/15208)'s changes to `rattle-protocol-bounds-and-liveness.md`.

## Plan

Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ land this `[S]` Rattle fix in `quest/0.23/moq-net-redesign/` ahead of `cutover-rs.md` (kept separate from `rattle-protocol-bounds-and-liveness.md` while `#15208` is open).

### Verified baseline on `main`

- **`rattle/moq_host/src/track.rt:1790-1814, 3047-3057` (`Parts::fetch` & `Track::routed`):** For a finite historical/backfill request with a known upstream and no live `TrackBridge`, `:1790-1814` enqueues `Errand::Fetch` without registering a route watch (`parts.ticket` is only installed for `Answer::Waiting`, and `sync` only copies bridge tickets). Moreover, even when `parts.ticket` *is* registered and fires in `Track::routed` (`:3047-3057`), `Track::routed` calls `parts.look_again(origin)` and returns early, never calling `parts.reroute_fetches(origin)`. If Track A (live) on a broadcast stalls and penalizes `peer` while Track B on the same broadcast holds an in-flight historical/backfill fetch on `peer` with no live `TrackBridge`, Track B either receives no `Track::routed` wakeup at all or bypasses `reroute_fetches`, leaving its fetch stranded on the penalized peer.
- **`rattle/moq_host/src/track.rt:1064-1077` vs `:1738-1740`:** `reroute_fetches` and `Call::Reset` duplicate fetch-cancellation cleanup (`fetching`, `cut`, `ties`, `paths`, `Errand::Unsubscribe`) inconsistently.
- **`rattle/track_bridge/src/bridge.rt` & `rattle/moq_wire_lite/src/feed.rt`:** `monitor: Option<&mut Monitor>` is manually threaded through 10+ methods instead of living inside `Desk<'_>`.
- **`rattle/moq_wire_lite/src/feed.rt:212`:** Setting `live_key = Some(self.requested_from.unwrap_or(group))` when `(Edge::Largest { group, .. }, None)` assumes peers never answer `Start::Position { group: 50 }` on a live track at `Largest(100)` with `Response::Start { start: None }` without explicitly covering `[50, 100)` via `Drop`/`Skip`; otherwise `[50, 100)` remains permanently missing in `self.told` and `feed.finish()` never fires when the track ends.

### Steps

1. **Register route watch for in-flight fetches, fix `Track::routed`, and unify fetch-cancel teardown (`rattle/moq_host/src/track.rt`):**
   - Ensure `Parts` maintains a route watch (`parts.ticket`) whenever any upstream fetch is outstanding without a live `TrackBridge` (including known-upstream `Errand::Fetch` at `:1790-1814`), rearming it after route wakeups while fetches remain in flight and releasing it cleanly on completion/teardown (preserving linear ticket obligations).
   - Call `parts.reroute_fetches(origin)` (and `parts.sync(number, origin)`) on `parts.ticket` wakeups too, and unify fetch-cancel teardown between `reroute_fetches` and `Call::Reset` into one helper so `fetching`/`cut`/`ties`/`paths`/`Errand::Unsubscribe` stay consistent.
   - Add a deterministic `rattle/lite07_cases` / `rattle/moq_host` regression test (failing without the fix) where Track A (live) stalls and penalizes `peer` while Track B has only a single known-upstream in-flight historical/backfill fetch on `peer` (no live `TrackBridge` and no other waiting request), proving Track B's fetch receives the route wakeup and reroutes onto the healthy fallback peer.
2. **Move `monitor` into `Desk<'_>` (`rattle/track_bridge`, `rattle/moq_wire_lite`):**
   - Carry `monitor: Option<&mut Monitor>` inside `Desk<'_>` so `TrackBridge` and `Feed` cannot silently drop health-monitor updates on future state transitions, removing the 10-site manual parameter threading.
3. **Formalize `Start::Position` + `Response::Start { start: None }` in `rattle/moq_wire_lite/src/feed.rt:212`:**
   - Audit every wire adapter (`moq_wire_lite07`, `moq_wire_lite06`, `moq_wire_ietf`, `moq_lite08`) for what `Response::Start { start: None, edge: Edge::Largest { group } }` promises when `Start::Position { group: floor }` has `floor < group`. Either prove/enforce that `[floor, group)` is always covered by `Drop`/`Skip` or handle the live-edge-only response without stranding `self.told` when `Response::End` arrives, and lock it in with a regression test (and negative control for `floor < end` with genuine missing groups).
4. **Prove and verify:**
   - Run `snek prove --write`, `snek prove --check`, `just rattle`, `just rattle-rust`, `just rattle-rust miri moq_host`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - Rattle `moq_host`/`moq_wire_lite` state machines and 64-bit MIR proofs

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - consumes `rattle/moq_host`
- [#15207](https://github.com/moq-dev/moq/pull/15207) - source PR audited

## Hosts

- linux - `snek prove --check` and Miri harnesses run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
