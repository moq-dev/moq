# [M] Split RouteKind::Lost from RouteKind::Offline across moq-net and @moq/net

## Goal

In Rust `moq-net` (and internal `RouteEvent` handling in JS `@moq/net`), split peer-reported route loss (`Wire::End { lost: true }`) into `RouteKind::Lost` (JS `"lost"`), keeping `RouteKind::Offline` (JS `"offline"`) strictly for local loss (such as the consumer's own feeding session closing, grant narrowing, or local route-layer path loss caused by local teardown), so `Routes` consumers can distinguish upstream peer-reported loss from local session teardown without racing connection state. Non-goals: wire changes (moq-lite-07 already carries `Wire::End { lost: true }`), exposing session topology on `origin::Consumer`, or changing `moq-ffi`'s `MoqAnnounceEvent` or `@moq/net`'s public `Announce.Event` (`Present` / `Absent`, which map all departure kinds to absent).

## Plan

Decided 2026-12-10 (maintainer, `/quest-import` of [moq-dev/moq#11241](https://github.com/moq-dev/moq/issues/11241)):

- ✅ Add `RouteKind::Lost` (internal JS `"lost"`) in `0.23` (`phase = "breaking"`) rather than keeping `RouteKind::Offline` for both cases (rejected: adding an additive cause field on `RouteEvent` in `0.22.x`, which creates parallel state meaningless on `Start`/`Update`/`Restart`/`End`; adding a cursor-level session-loss event on `Routes`, which leaks session topology into `origin::Consumer`).

Placed in `0.23` because moving peer-reported loss off `RouteKind::Offline` is behaviorally breaking for existing `RouteKind::End | RouteKind::Offline` matchers in Rust `moq-net` (while `js/net`'s `RouteEvent` in `js/net/src/announced.ts` is `@internal` and public JS callers still receive `"absent"`).

Guidance:

1. **Preserve loss cause through `kixel-net` and `moq-net` (`rs/kixel-net/src/route/`, `rs/moq-net/src/lite/subscriber/routed.rs`, `rs/moq-net/src/model/origin.rs`)**:
   - Currently local session disconnects, grant narrowing, and peer-reported `Wire::End { lost: true }` all produce `Change::Lost`, and `kixel-net`'s `Node` (`rs/kixel-net/src/route/node.rs`) collapses non-clean departures into `node::Gone::Lost` before `routed.rs` (`claim.retire(false)`) retires the claim. Carry the distinction between peer-reported loss (`Wire::End { lost: true }` on a healthy session) and local loss (session close, grant narrowing, local suppression, or route-layer path exhaustion caused by local disconnects) from ingress through `Node`'s deferred removal into `routed.rs` and the origin.
   - Extend the private `Gone` enum (`Gone::kind`) and public `RouteKind` in `rs/moq-net/src/model/origin.rs` with `Lost`, and update `RouteKind::Offline` rustdoc (`origin.rs:2523-2526`) to state the exact boundary: `Lost` is peer-reported route loss (`Wire::End { lost: true }`, including when the route layer's final path ended via a peer-reported loss), while `Offline` is this origin locally letting go of the route (feeding session closing, local grant narrowing, dominance suppression, or route-layer path loss from local teardown).
2. **Workspace-wide Rust matcher audit (`rs/`)**:
   - Because `RouteKind` is `#[non_exhaustive]`, the compiler will not catch wildcard arms. Audit every `RouteKind::Offline` match across the entire `rs/` workspace, specifically updating:
     - `rs/moq-stats/src/aggregate.rs` (`apply_announce` departure arm so a `Lost` stats route enters grace/age-out instead of falling through to the no-op catch-all), plus `rs/moq-stats/src/{consume.rs,produce.rs}`.
     - `rs/moq-relay/src/{cluster.rs,cluster/,internal.rs}`, `rs/moq-gst/src/source/imp.rs`, and `rs/moq-net/src/` (`auth.rs`, `model/origin.rs`, `model/follow.rs`, `model/announced.rs`, `lite/publisher.rs`, `lite/replay.rs`, `ietf/publisher.rs`).
     - Test helpers and benchmarks across `rs/moq-net`, `rs/moq-relay`, `rs/moq-tokio`, and `rs/moq-cli`.
3. **JS (`js/net`)**:
   - Mirror the variant in the `@internal` `RouteEvent` type in `js/net/src/announced.ts` (`"start" | "update" | "restart" | "end" | "lost" | "offline"`), `js/net/src/lite/routed.ts`, and `js/net/src/origin.ts`.
   - Update every internal JS matcher, specifically including `js/net/src/connection/reload.ts` (`pumpAnnounced` must remove `"lost"` entries from `active` so a later reconnect or URL switch never replays a duplicate absence), `js/net/src/connection/forward.ts`, and `js/net/src/announced.ts`.
4. **Verify**: Add unit and session-level tests in both `rs/moq-net` (including `kixel-net` node loss-cause propagation and `moq-stats` aggregator `Lost` departure) and `js/net` (including `reload.ts` active-map cleanup on `"lost"`) confirming that (a) a peer sending `ANNOUNCE_END { lost: true }` on a healthy session delivers `RouteKind::Lost` (`"lost"`), (b) closing the feeding session delivers `RouteKind::Offline` (`"offline"`), and (c) clean withdrawal still delivers `RouteKind::End` (`"end"`). Run `just check` and `just test interop --all`.

Public API: breaking change in Rust `moq-net` (`RouteKind::Lost`, moving peer-reported loss off `RouteKind::Offline`); internal-only union update in JS `@moq/net` (`RouteEvent` is `@internal`, public `Event` remains `"present" | "absent"`). Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - cuts `rs/moq-net` onto `rattle/route_node` before wiring `RouteKind::Lost`
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - cuts `js/net` onto the redesigned engine before updating internal `RouteEvent`

## Closes

- [#11241](https://github.com/moq-dev/moq/issues/11241)
