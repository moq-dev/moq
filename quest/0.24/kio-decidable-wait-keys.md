# [M] Add decidable wait keys to profiled kio hot waits

## Goal

Reduce wake-all work in the profiled `kio` hot waits by adding opt-in,
decidable `WaitKey` predicates while keeping today's borrowed `&Waiter` and all
existing `poll_*` signatures unchanged. Start with `Cursor::poll_finished` and
`fill::poll_requested`, where a predicate can skip a wake that cannot satisfy
the parked operation. This is additive work with zero breaking API changes.

The settled verdict from spike PR [#14870](https://github.com/moq-dev/moq/pull/14870)
closes [#13169](https://github.com/moq-dev/moq/issues/13169): keep the measured
optimization as a focused opt-in instead of replacing `&Waiter` with an owned
`WaitToken` across `kio`. The spike measured 17x fewer instructions on a 1/128
selective-wake workload and 3.1–3.7% fewer relay-session instructions. Its
protocol was verified with `klaw`. The `DropCursor` case also exposed a
silent-lost-wake guardrail that this work must preserve.

Non-goals: changing `&Waiter` or `poll_*` signatures, making every wait
predicate decidable, introducing a wake timer, or migrating the whole workspace
to a new token API.

## Plan

1. Add an internal or opt-in `WaitKey` representation in `rs/kio` that lets a
   waiter declare the state transition that can satisfy it while retaining the
   current borrowed `&Waiter` registration and wake ownership.
2. Apply it only to profiled hot waits, starting with
   `Cursor::poll_finished` and `fill::poll_requested`. Keep the existing
   wake-all path for waits whose predicates cannot be expressed safely.
3. Preserve the `DropCursor` silent-lost-wake guardrail. Prove with `klaw` that
   every state transition satisfying a key wakes or remains observable by its
   waiter, including drop, close, and re-registration races.
4. Measure paired `kio` and relay workloads on a quiet host. Reproduce the
   spike's selective-wake case and the 3.1–3.7% relay-session instruction
   reduction, then keep the change only if the hot waits retain the gain without
   increasing work or allocations on ordinary wake patterns.
5. Document which predicates are supported and leave arbitrary `TrackState`
   conditions on the existing wake-all path rather than hiding opaque closures
   behind a nominal key.

Public API: additive opt-in `WaitKey` support only, with zero breaking changes
to `&Waiter` or `poll_*` signatures. Wire: none.

## Closes

- [#13169](https://github.com/moq-dev/moq/issues/13169)
