# [M] Cut relay per-session join CPU spent on announce discovery and driver polling

## Goal

Reduce the ~34 ms per-joining-session relay CPU cost (measured in `rs/moq-net` / `moq-relay`) by eliminating eager `origin.snapshot` discovery work for viewer sessions that announce nothing and trimming initial `Driver::poll_protocol` / `SubscriberDriver::poll` overhead, verified with before/after profiles.

Non-goals: breaking `moq-lite-05/06` publisher discovery or public `moq-net` APIs.

## Plan

Tracked in [moq-dev/moq#10327](https://github.com/moq-dev/moq/issues/10327).

Today `SubscriberDriver::new` (`rs/moq-net/src/lite/subscriber.rs`) sets `lazy = false` for every relay-accepted session (`client == false`), so `Discovery::new` (`rs/moq-net/src/discovery.rs`) eagerly snapshots every `origin.allowed()` prefix, and `add_snapshot` / `remove_snapshot` (`rs/moq-net/src/model/origin.rs`) walks every cursor touching that prefix. Every viewer with a permissive publish grant pays this cost even when it publishes nothing.

Steps:
- Measure baseline join CPU and instructions on the session-join bench (`just bench-profile`).
- Skip or defer eager `origin.snapshot` / `AnnouncePrefix` discovery when a session's publish grant is empty or no announce cursor awaits it (preserving `moq-lite-05/06` publisher discovery), and make snapshot registration/drop O(1) or lazy where possible.
- Profile and trim the remaining initial `Driver::poll_protocol` / `SubscriberDriver::poll` overhead, reporting before/after CPU and instruction counts swept across viewers and announced broadcasts.

Public API: none. Wire: none.

## Related

- [Measure known-path viewer joins independently of full discovery](/quest/0.24/perf/mesh-known-path-join.md) - isolates join cost from full discovery in mesh bench
- [Mesh session cost](/quest/0.24/perf/mesh-session-cost.md) - per-session memory and CPU in mesh tests

## Closes

- [#10327](https://github.com/moq-dev/moq/issues/10327)
