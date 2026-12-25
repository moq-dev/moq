# [M] Fix tunnel reader loss during relay handoff

## Goal

`tunnels_that_stay_on_the_old_relay_keep_the_cluster` (and its `io_uring` sibling `tunnels_that_stay_on_an_io_uring_relay_keep_the_cluster`) in `rs/moq-relay/tests/integration/handoff.rs` keep existing media readers alive across a relay handoff without `SessionError::Cancel`, fixing the relay if the handoff drops active readers before their replacement route is ready.

Non-goals: making the test sleep or retry around a relay bug; raising `goaway.handover` blindly; reproducing the flake by loading the host CPU; changing public APIs or wire behavior.

## Plan

Imported 2026-12-25 from [moq-dev/moq#13968](https://github.com/moq-dev/moq/issues/13968) (with `io_uring` sighting in [moq-dev/moq#14002](https://github.com/moq-dev/moq/issues/14002)). Related to [moq-dev/moq#10969](https://github.com/moq-dev/moq/issues/10969) (publish-only handovers, not a duplicate).

### Code context

- `rs/moq-relay/tests/integration/handoff.rs:368-388`: `Feed::reads` panics at line `381` (`reading {name} failed: {err}`) when `self.reader.recv_group()` returns an error. All sightings (`#13968` on Tokio at `tunnels_that_stay_on_the_old_relay_keep_the_cluster`, line `478`; `#14002` on `io_uring` at `tunnels_that_stay_on_an_io_uring_relay_keep_the_cluster`, line `503`) occur in the tunnel-enabled variants (`keeps_the_cluster(backend, [true, true])`, line `517`), where the reported `"no error"` is `SessionError::Cancel`, not the 200 ms `GoawayTimeout`.
- `rs/moq-relay/tests/integration/handoff.rs:550-605`: configures `peer` with `connect.goaway.handover = 200 ms`, waits for `peer` to end its session on `old` (lines `598-600`), and then immediately calls `outward.reads().await` and `inward.reads().await` (lines `603-604`).

### Approach

1. **Retest against post-#13950 routing**: confirm whether the failure still reproduces on `main` after [moq-dev/moq#13950](https://github.com/moq-dev/moq/pull/13950).
2. **Check idle-close vs. route-readiness ordering**: inspect whether the old session closes as idle (`SessionError::Cancel`) before the reader's replacement route over the handoff link is ready, specifically when tunnels (`kixel`) are enabled on both relays.
3. **Reproduce deterministically**: delay the handoff link's route propagation in a targeted test (never by loading the host CPU) so the race triggers reliably.
4. **Fix the relay if it is a product bug**: keep active readers on staying sessions from being cancelled before their replacement route is ready across handoff, rather than merely making the test wait. Retain the deterministic delayed-route regression test.

Public API: none. Wire: none.

## Closes

- [#13968](https://github.com/moq-dev/moq/issues/13968)
