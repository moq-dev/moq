# [M] Split RouteKind::Lost from RouteKind::Offline across moq-net and @moq/net

## Goal

In Rust `moq-net` and JS `@moq/net`, split peer-reported route loss (`Wire::End { lost: true }` / `Change::Lost`) into `RouteKind::Lost` (JS `"lost"`), keeping `RouteKind::Offline` (JS `"offline"`) strictly for local loss such as the consumer's own feeding session closing, so `Routes` consumers can distinguish upstream route loss from local session teardown without racing connection state. Non-goals: wire changes (moq-lite-07 already carries `Wire::End { lost: true }`), exposing session topology on `origin::Consumer`, or changing `moq-ffi`'s `MoqAnnounceEvent` (`Present` / `Absent`, which maps all departure kinds to `Absent`).

## Plan

Decided 2026-12-10 (maintainer, `/quest-import` of [moq-dev/moq#11241](https://github.com/moq-dev/moq/issues/11241)):

- ✅ Add `RouteKind::Lost` (JS `"lost"`) in `0.23` (`phase = "breaking"`) rather than keeping `RouteKind::Offline` for both cases (rejected: adding an additive cause field on `RouteEvent` in `0.22.x`, which creates parallel state meaningless on `Start`/`Update`/`Restart`/`End`; adding a cursor-level session-loss event on `Routes`, which leaks session topology into `origin::Consumer`).

Placed in `0.23` because moving peer-reported loss off `RouteKind::Offline` is behaviorally breaking for existing `RouteKind::End | RouteKind::Offline` matchers in Rust and widens the returned `RouteEvent.kind` discriminated union in TypeScript (`js/net/src/announced.ts`).

Guidance:

1. **Rust (`rs/moq-net`)**:
   - Extend `origin::Gone` and `origin::RouteKind` (`rs/moq-net/src/model/origin.rs`) with `Lost`, documenting clearly that `Lost` means an upstream peer reported the route lost (`Wire::End { lost: true }`), whereas `Offline` means this origin locally let go of the route (for example, its feeding session closed or local dominance suppression withdrew a route).
   - Thread peer-reported `Change::Lost` in `rs/moq-net/src/lite/subscriber/routed.rs` separately from local session teardown so `Routes` emits `RouteKind::Lost` for peer-reported loss and `RouteKind::Offline` when the feeding session closes.
   - Audit every internal match on `RouteKind::End | RouteKind::Offline` across `rs/moq-net` (`auth.rs`, `model/origin.rs`, `model/follow.rs`, `model/announced.rs`, `lite/publisher.rs`, `lite/replay.rs`, `ietf/publisher.rs`, and tests) so `RouteKind::Lost` is handled intentionally everywhere (mapping to `AnnounceEvent::Absent`, `Change::Lost` when forwarding upstream, etc.).
2. **JS (`js/net`)**:
   - Mirror the variant in `js/net/src/announced.ts` (`RouteEvent.kind`: `"start" | "update" | "restart" | "end" | "lost" | "offline"`) and `js/net/src/origin.ts` (`prev.lost?.()` / peer-reported vs session-closed distinction), updating internal `js/net` consumers (`connection/forward.ts`, `announced.ts`, etc.) to match.
3. **Verify**: Add unit and session-level tests in both `rs/moq-net` and `js/net` confirming that (a) a peer sending `ANNOUNCE_END { lost: true }` on a healthy session delivers `RouteKind::Lost` (`"lost"`), (b) closing the feeding session delivers `RouteKind::Offline` (`"offline"`), and (c) clean withdrawal still delivers `RouteKind::End` (`"end"`). Run `just check` and `just test interop --all`.

Public API: breaking change in `moq-net` (`RouteKind::Lost`, moving peer-reported loss off `RouteKind::Offline`) and `@moq/net` (`RouteEvent.kind` union gains `"lost"`). Wire: none.

## Closes

- [#11241](https://github.com/moq-dev/moq/issues/11241)

## Related

- [Expose a route incarnation token matching a resolved broadcast to its route event](/quest/m3/origin-route-incarnation.md) - sibling `Routes` API work
