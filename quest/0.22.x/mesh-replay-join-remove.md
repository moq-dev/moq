# [S] Add join and remove events to mesh-replay

## Goal

Add `join` and `remove` events to `test/mesh-replay/replay.py` so replays can start held-back relays mid-run and gracefully decommission relays permanently (via `SIGTERM` drain, tearing down their publisher, reader, and incident shapers) while validating per-step mesh connectivity.

Non-goals: rewriting existing `roll`, `reopen-link`, `reopen-relay`, `kill`, or `end-source` semantics.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11195](https://github.com/moq-dev/moq/issues/11195)): ✅ add `join` and `remove` in `0.22.x`, with `remove` performing a graceful `SIGTERM` drain (reporting GOAWAY `DRAIN`/`DEAD` and checking `hung`, like `roll`) and tearing down the removed relay's publisher, reader, and incident shapers so surviving peers stop reconnecting and `versions()` omits removed links (rejected: hard-killing on `remove`).

- Extend `KINDS` (`test/mesh-replay/replay.py:191`) and `load_script` (`:215-282`) to support held-back relays (e.g. an initial/held set in script TOML), `join` events (specifying `relays` and `build = "old" | "new"`), and `remove` events (specifying `relays`), updating per-step `mesh.unreached(on)` connectivity validation for dynamic active membership (including catching invalid transitions such as joining an already-live relay or removing a not-live relay).
- Update `Run.execute` (`:1282-1292`) so held-back relays' shapers, relays, publishers, and readers start only on `join` (and surviving readers follow newly joined paths without flagging held-back paths as `hungry`/`unrouted` beforehand).
- On `remove`, drain the relay gracefully with `SIGTERM` (checking GOAWAY `DRAIN`/`DEAD` and `hung`), then stop its publisher, reader, and incident shapers. For scripts that use `join` or `remove`, configure surviving relays via `moq-relay`'s existing dynamic peer list (rather than static `cluster.connect`) and remove the decommissioned relay's dial target after the drain so surviving relays stop retrying the stopped shaper endpoint. Update `versions()` (`:851-874`), `reader_report()` (`:978-1018`), `end_all()` (`:1297-1300`), `procs()` (`:1317-1320`), and reconnect-settle link tracking (coordinating with open PR `#11144` if already landed) so removed relays and their links are excluded cleanly.
- Add unit tests in `test/mesh-replay/replay.test.py` covering script validation (`join`/`remove` transitions and connectivity errors) and dynamic membership accounting, and document the new events in `test/mesh-replay/README.md`.

Public API: none (test harness only). Wire: none.

## Required

- [Enforce post-restoration reachability and fresh-group delivery in mesh-replay](/quest/0.22.0/mesh-replay-recovery-contract.md) - tighten the recovery oracle before expanding dynamic membership events

## Closes

- [#11195](https://github.com/moq-dev/moq/issues/11195)

## Related

- [Replay host load](/quest/m4/replay-host-load.md) - sibling `test/mesh-replay` work
