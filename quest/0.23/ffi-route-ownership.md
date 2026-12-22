# [M] Keep a binding's broadcast live while any publishing handle is alive

## Goal

In every binding, a broadcast created by a route stays announced and readable while the app holds any handle that publishes on it. It retracts when the app calls `cancel()` on the route or ends the broadcast, or when the last publishing handle drops. Today only `MoqRoute` holds the route, so a garbage collector can take a live broadcast offline while writes still succeed and nothing reports an error.

Non-goals: Rust `moq-net`, where dropping the last `Route` retracts it by documented ownership; `@moq/net`, whose routes end only explicitly; `rs/libmoq`, whose integer handles nothing collects; and claims, which publish nothing and still retract when their handle drops.

## Plan

Decided 2026-12-22 (maintainer): ✅ in `0.23` a broadcast stays live while any publishing handle is alive (rejected: changing it in `0.22.x`, where code that drops a route to unpublish while holding a track would silently stay live; keeping the rule and fixing only the docs). A separate Fix PR fixes the `0.22` samples now.

Reproduced in Python on `moq-rs` 0.22.1: a helper that returns only the track leaves its path `unroutable`, and `write_frame` still succeeds.

- **Rule.** The publishing handles are the route, its `MoqBroadcastProducer`, and every handle that writes a track, serves one on request, or edits the catalog: raw, datagram, JSON, audio, video, media, and container producers, catalog producers, and the broadcast, track and datagram request handlers with the requests they yield. A finished handle still counts until it is closed or dropped. Watch-only handles (`MoqTrackDemand`), consumers, timebases, and groups do not count. An explicitly closed handle lets go at once.
- **Shape.** Give all of them one shared strong owner in `rs/moq-ffi/src/producer.rs`, holding the native `origin::Route` and the broadcast state, rather than a parent reference in each wrapper (five copies, and a cycle in Python). This reverses two documented rules: `Children` never letting a child keep its broadcast open, and `BroadcastProducer`'s drop moving the family to `Released`. The owner's registry of children stays weak so there is no cycle, and native tasks (a JSON refresh, an in-flight video call) hold the owner only for as long as they hold their producer.
- **Explicit ends stay immediate.** `MoqRoute::cancel` retracts and releases the route even while tracks live, and later calls fail with `Cancelled`. `MoqBroadcastProducer::close` ends everything. Dropping the last handle does what dropping the route and broadcast does today. A standalone broadcast (`MoqBroadcastProducer::new`) follows the same rule without a route.
- **Closing a Kotlin `Route` handle** (`close()` or `use { }`) only releases that handle, so it no longer retracts while another publishing handle is open. Its doc points at `cancel()`. Python's `async with route` already cancels.
- Invert the tests that pin the old rule, such as `test_the_route_keeps_its_broadcast_announced` in `py/moq-rs/tests/test_local.py`. Remove the `runtime.KeepAlive(route)` workarounds in the Go tests, and the "hold the route" advice from the wrapper docs, READMEs, and `doc/lib`.

Check in `moq-ffi`: for each kind of publishing handle, drop every other handle and request the path successfully, then drop that one and see the path become unroutable. Also cover `cancel()` with a live track, `close()` with live children, and a drop racing a close. In Go (`runtime.GC()`) and Python (a helper returning only the track), prove the original report fixed. Run `just test interop --all`.

The [unpublished facade](/quest/0.22.x/ffi-facade/core.md) builds the same rule for the exporter's bindings. This quest changes `rs/moq-ffi`, so drop it if [ffi-exporter](/quest/0.23/ffi-exporter.md) lands first.

Public API: no signature changes, but dropping a route no longer unpublishes while another publishing handle lives; list it in the PR's `## Impact` with `cancel()` as the replacement. Wire: none.

## Closes

- [#12937](https://github.com/moq-dev/moq/issues/12937)

## Related

- [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) - must keep this rule rather than export Rust's drop behavior
- [Start every route hidden until announce](/quest/0.23/routes-start-hidden.md) - edits the same `MoqRoute` (`rs/moq-ffi/src/origin.rs:154` and its `MoqRoute::new` constructor)
