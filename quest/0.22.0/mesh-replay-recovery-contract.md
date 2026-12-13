# [M] Enforce post-restoration reachability and fresh-group delivery in mesh-replay

## Goal

Every post-fault restoration in `test/mesh-replay` fails if any reader expected to reach an active publisher (derived from the test topology, active publishers, and `upstream` link rules) lacks a route or fails to receive a fresh group demonstrably produced after restoration, verified by mutation tests that remove a route or replay stale/duplicate groups.

Non-goals: adding `join`/`remove` events (`/quest/0.22.x/mesh-replay-join-remove.md`) or fixing any underlying relay re-announce bug this stricter contract exposes (file a separate quest if a live run fails).

## Plan

Decided 2026-12-13 (maintainer, `/quest-plan`): ✅ prove post-restoration freshness by embedding wall-clock `produced_ms` alongside `sequence` in `moq-bench replay`'s frame payload (16 bytes) and advancing `last` / `last_produced` only on strictly newer `sequence` within an identity (or a new identity) (rejected: per-identity sequence watermarks in `replay.py` only, which cannot prove production time for a newly observed identity whose cached group predates restoration).

Why the current contract misses outages (observed in Nightly artifact `16644433715`, `ring4-4/report.json` on `roll c to new`: `unrouted: 12`, `fed_s: 0.51`, `quiet_s: 1.02`, longest interruption `13.6 s`, `violations: []`):
- `Run.hungry()` (`test/mesh-replay/replay.py`) skips any offline reader whose relay no longer shows its path (`not (shown or state.online)`), so a withdrawn route that stays missing is excluded from `unfed`.
- `Run.settle()` and `Run.check()` only wait for and fail on `unrouted` during `start` (`self.baseline(kind)`), never after `roll`, `kill`, `reopen-link`, `reopen-relay`, or `end-source`.
- `read()` (`rs/moq-bench/src/replay.rs`) refreshes `reader.last = millis_wall()` on every received frame, even for duplicate/older `sequence <= newest` or cached groups produced before `restored`.

Implementation guidance:
- In `rs/moq-bench/src/replay.rs`:
  - Write a 16-byte payload per replay frame (`sequence: u64` + `produced_ms: u64` from `millis_wall()` in big-endian).
  - Track `last_produced: Option<u64>` alongside `last: Option<u64>` on `Reader` and include it in `Line::Status`.
  - Advance `reader.last` and `reader.last_produced` (and count the arrival for freshness) only when the group is strictly newer than `newest` for the current identity (or the first group of a new identity), never for duplicate or older sequences.
- In `test/mesh-replay/replay.py`:
  - Derive expected `(reader_relay, path)` reachability per event from the topology graph, active live relays, active publishers, and `upstream` link visibility rules (preferring the relay's own route/visibility contract or keeping `upstream`-marked links explicitly excluded only for paths they hide, rather than disabling `unrouted` globally whenever any link is `upstream`).
  - Wait in `settle()` for every expected reachable `(reader, path)` to be both routed (`shown`) and fed by a fresh group with `last_produced >= restored` (and not stalled past `self.script.stall`), and record `unrouted` / `unfed` violations after *every* restoration event, not only `start`. Allow `[[known]]` entries to scope `unrouted` by `build` (as `unfed` already supports at `replay.py:278`) if an `old`-build-only relay bug needs temporary tracking while a follow-up fixes it.
  - Update `test/mesh-replay/README.md` to document the post-restoration contract.
- Add unit tests in `test/mesh-replay/replay.test.py` and `rs/moq-bench` (mutation tests) that:
  - Remove a route to an active publisher after a fault (`roll`/`kill`) and assert the run fails (`unrouted` / `unfed`) instead of passing.
  - Replay duplicate, older, or pre-`restored` cached groups and assert `last_produced` does not satisfy post-restoration recovery.
  - Verify `upstream`-hidden paths are excluded from expected reachability while reachable paths in the same mesh are still enforced.
- Run a smoke `test/mesh-replay/run.sh` (e.g. `ring4.toml`) to verify whether the 13.6 s `roll c to new` gap reproduces under the tightened contract; if it exposes a real relay/publisher reconnect bug, file a follow-up quest with the evidence.

Public API: none (internal test harness only). Wire: none.

## Related

- [Add join and remove events to mesh-replay](/quest/0.22.x/mesh-replay-join-remove.md) - builds on this harness and requires this contract first
- [Drop mesh-replay's known stuck-follow entry](/quest/0.22.0/mesh-replay-stale-known.md) - adjacent `mesh-replay` cleanup
- [Replay host load](/quest/m4/replay-host-load.md) - sibling `test/mesh-replay` work
