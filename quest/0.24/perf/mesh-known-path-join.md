# [S] Measure known-path viewer joins independently of full discovery in the relay mesh bench

## Goal

`rs/moq-net/benches/session/mod.rs` and `rs/moq-relay/benches/session.rs` expose settled-mesh and known-path viewer-join benchmark variants alongside the existing full-discovery variant so join latency, discovery cost, and mesh convergence are measured independently.

Non-goals: deleting the existing full-discovery benchmark or changing `moq-net` runtime behavior.

## Plan

Tracked in [moq-dev/moq#10264](https://github.com/moq-dev/moq/issues/10264).

Today `rs/moq-net/benches/session/mod.rs` sets `discovers_all: shape.follow == 0`, causing every joining viewer in `rs/moq-relay/benches/session.rs` to open a root route cursor and confounding connection setup, full announce discovery, and mesh convergence in one 430 ms number.

Steps:
- Coordinate with [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) (Criterion -> swole migration) if still open so bench edits land cleanly on swole.
- Add settled-mesh and known-path viewer-join variants alongside the full-discovery variant so historical trend lines remain legible.

Public API: none. Wire: none.

## Related

- [Cut relay per-session join CPU spent on announce discovery and driver polling](/quest/0.24/perf/session-join-cost.md) - runtime optimization informed by this split
- [Mesh session cost](/quest/0.24/perf/mesh-session-cost.md) - sibling mesh session bench quest

## Closes

- [#10264](https://github.com/moq-dev/moq/issues/10264)
