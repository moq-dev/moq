# [S] Speed up moq-relay shutdown model test replacement_and_drain

## Goal

`shutdown::model::replacement_and_drain` in `rs/moq-relay/src/shutdown/model.rs` finishes without a `SLOW` mark (well under 30 s, targeting `.config/nextest.toml`'s ~9 s honest-test ceiling) while still covering every ordering.

Non-goals: merging or pruning equivalent orderings in a way that could hide order-dependent bugs; raising nextest's timeout; changing public APIs or wire behavior.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13543](https://github.com/moq-dev/moq/issues/13543).

### Code context

- `rs/moq-relay/src/shutdown/model.rs`: `Drain` holds `history: Vec<Event>` and `drained: bool`. Every `Machine::step` appends one event and calls `Drain::replay`, which builds a fresh `Observer`, `Cluster::new(...)`, `moq_auth::Grant`, tenant subscriber, `PeerKey::canonicalize`, peer connection, and `session::Registry`, replays the entire prefix, and checks every invariant. `replacement_and_drain` runs `klaw::checker(Drain::default()).exact().live(...)` plus three witness replays.
- At ~23 s (the last test to finish in `moq-relay`) for roughly 494 orderings / ~2,800 events, the cost is ~47 ms per ordering / ~8 ms per replay, indicating expensive per-replay setup or repeated checker passes rather than too many orderings.

### Approach

1. **Profile first**: measure `replacement_and_drain`'s runtime, replay invocation count, and CPU profile inside `Drain::replay` and `klaw`'s `.exact().live()` pass before changing structure.
2. **Fix the measured bottleneck while keeping every ordering**:
   - Eliminate unnecessary per-replay setup or repeated checker passes identified by the profile (for example, hoisting immutable fixture setup or avoiding redundant prefix replays/allocations) while preserving every ordering and every assertion in `Drain::replay`.
3. **Verify**:
   - Record before/after timings and explored ordering/state counts to confirm identical coverage and comfortable margin below the 30 s `SLOW` mark.
   - Verify a seeded shutdown-drain bug still fails `replacement_and_drain`.

Public API: none. Wire: none.

## Closes

- [#13543](https://github.com/moq-dev/moq/issues/13543)

## Related

- [Relay tests stop waiting on real time](/quest/0.24/strict-tests/relay.md) - strict Vango `moq-relay` test suite
