# [XS] Jitter kuic's QMux keep-alive probes like its QUIC ones

## Goal

`kuic`'s QMux connections (`rs/kuic/src/connection/mux/timer.rs`, `probe_at`) probe at `last_recv.max(last_ping) + interval`, the same deterministic schedule [moq-dev/moq#11366](https://github.com/moq-dev/moq/pull/11366) jittered for QUIC's `PathTimer::KeepAlive`. A relay stall therefore still leaves every idle QMux (WebSocket or TCP) session probing in lockstep. Give each QMux connection a `keep_alive::Jitter` share so it probes up to an eighth of the interval early, never late, with the stale deadline left on the unjittered interval.

Non-goals: wire or public API changes.

## Plan

- Reuse `keep_alive::Jitter`. QMux has no initial CID, so seed it from something per-connection that is random and that the peer already sees, or from the connection's generator if that draws nothing security-relevant afterwards.
- Port the QUIC paused-clock spread test to the QMux pair, and check that it fails with the jitter removed.
