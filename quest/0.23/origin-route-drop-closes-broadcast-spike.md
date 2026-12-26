# [M] Spike: Make dropping the last Rust origin::Route close its owned broadcast

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether making the last `origin::Route` drop close its owned `broadcast::Producer` (in addition to retracting the route announcement) eliminates the pervasive silent zombie-broadcast leak that currently forces ~25 callers across `moq-cli`, `moq-dev/studio`, and `moq-dev/moq.pro` to wrap `Route` in custom `Drop` guards (`Published(Route)`) calling `route.broadcast().close()`.

Callers that want to hide a route temporarily while keeping the broadcast alive already have `route.withdraw()` + `route.announce()`, so no `Route::detach()` escape hatch is added.

Because this is an **API-shape spike**, build the full change in a draft PR, inspect every workspace caller and test affected by the new `Drop` semantics, and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: changing binding handle-refcount ownership in `moq-ffi` (owned separately by [ffi-route-ownership](/quest/0.23/ffi-route-ownership.md)), changing `origin::Claim` or `origin::Producer::create_broadcast()`, or changing wire behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Spike in `0.23`: dropping the last Rust `origin::Route` always closes its owned `broadcast::Producer`, with no `Route::detach()` escape hatch (rejected: adding `Route::detach() -> broadcast::Producer`; keeping the split drop semantics).
- ✅ Treat this behavioral/API change as a spike and evaluate after implementation whether every real caller cleanly simplifies without surprising breakages.

Steps:

1. **Close owned broadcast on last `Route` drop (`rs/moq-net/src/model/origin.rs`)**:
   - In `RouteState::drop` (or via a dedicated inner guard dropped when the last `Route` clone drops), retract the announcement first and then close the owned `broadcast::Producer` (preserving declaration/drop order so no reader observes a closed broadcast before retraction).
   - Ensure `Route::withdraw()` still hides the announcement without closing the broadcast, and closing `route.broadcast().close()` still retracts the route cleanly without double-closing.
   - Audit every place in `rs/moq-net` (including forwarded/relay routes, `Request::route`, and tests) that clones `route.broadcast()` and intentionally drops `Route` while expecting the broadcast to stay open.
2. **Audit and simplify workspace callers (`rs/moq-cli`, `rs/moq-relay`, `rs/moq-mux`, `rs/moq-gst`, `rs/moq-rtmp`, `rs/moq-rtsp`, `rs/moq-srt`, `rs/moq-webrtc`, `rs/moq-transcode`, `rs/moq-ffi`, `rs/libmoq`)**:
   - Delete redundant manual `route.broadcast().close()` / `Drop` wrappers across workspace callers where dropping `Route` now suffices.
   - Verify `rs/moq-ffi` stays aligned with [ffi-route-ownership](/quest/0.23/ffi-route-ownership.md) (where the shared FFI owner holds `Route` alive while any publishing handle lives).
3. **Verify**: run `just check` across the full Rust workspace and `just test interop --all` if `moq-ffi` is touched.
4. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: every workspace caller simplified (with LOC deleted), every caller or test that broke because it relied on the broadcast outliving `Route`, and whether any real use case actually misses a detached broadcast (note affected downstreams `moq-dev/moq.pro`, `moq-dev/studio` for `## Impact`).
   - Add a `Maintainer:` decision under PR `## Waiting` (keep & merge / revise / drop and close). Do not merge until the maintainer signs off on the implemented behavior.

Public API: breaking behavioral change in `moq-net` (dropping the last `origin::Route` closes its owned `broadcast::Producer`; spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none.

## Related

- [Keep a binding's broadcast live while any publishing handle is alive](/quest/0.23/ffi-route-ownership.md) - bindings' separate refcount ownership rule
- [Start every route hidden until announce](/quest/0.23/routes-start-hidden.md) - sibling `0.23` `origin::Route` lifecycle cleanup
- [Require an origin to create broadcasts](/quest/0.23/origin-scope/broadcast-origin.md) - companion `0.23` broadcast ownership cleanup
- [Spike: Collapse origin scope/mount methods into origin::View, move listing options off origin::Consumer, and name RouteMeta](/quest/0.23/origin-view-and-listing-options-spike.md) - sibling `origin` API spike
