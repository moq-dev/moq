# [S] Bound moq-tokio's QUIC ingress event queue and profile connection mutex contention

## Goal

Bound `rs/moq-tokio`'s endpoint-to-connection ingress event queue (`rs/moq-tokio/src/quic/driver/events.rs:66-75`, currently an unbounded `VecDeque::push_back`) by design at the packet boundary through batch dispatch or backpressure into socket reads so a fast peer cannot grow per-connection ingress memory without bound, and profile whether `moq-tokio`'s connection mutex or batched `read_datagrams` yields a measurable win.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split this standalone memory-safety / DoS fix out of `quest/m4/relay-fast-path/quic-engine.md` (where Workstream 4 had absorbed it from deleted `quic-lock-contention` and `quic-io-boundary`), removing its artificial dependency on [QUIC multipath core](/quest/m3/quic-multipath/core.md) ([moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)) so the DoS bound can land independently.

Scope:
- **Safety bound (required, exempt from performance-win drop rules):** bound `rs/moq-tokio/src/quic/driver/events.rs:66-75` by design at the packet boundary via batch dispatch or socket-read backpressure rather than a dropping queue cap (maintainer decision, 2026-10-27 audit), and add a regression test proving a flood of datagrams against a stalled connection cannot grow ingress queue memory unboundedly.
- **Contention profile (optional perf):** profile `moq-tokio`'s connection mutex under GRO/batching and evaluate whether quinn's batched `read_datagrams` (`2697de1e`) pays off measurably; keep only changes that show a measured win.

Public API: none. Wire: none.
