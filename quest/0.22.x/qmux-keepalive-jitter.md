# [XS] Jitter kuic's QMux keep-alive probes like its QUIC ones

## Goal

`kuic`'s QMux connections (`rs/kuic/src/connection/mux/timer.rs`) send `QX_PING` on deterministic schedules. The keep-alive probe fires at `last_recv.max(last_ping) + interval`, and the RTT probe at `last_ping + rtt_interval`. With default settings, WebSocket and TCP sessions send the RTT probe every second, well before the keep-alive is due. [moq-dev/moq#11366](https://github.com/moq-dev/moq/pull/11366) jittered QUIC's `PathTimer::KeepAlive`, but a relay stall still leaves every idle QMux session probing in lockstep. Give each QMux connection a `keep_alive::Jitter` share and apply it to whichever timer sends the probe, so it fires up to an eighth of its interval early and never late. Leave the stale deadline on the unjittered interval.

Non-goals: wire or public API changes.

## Plan

- Reuse `keep_alive::Jitter`. QMux has no initial CID, so seed it from something per-connection that is random and that the peer already sees, or from the connection's generator if that draws nothing security-relevant afterwards.
- Port the QUIC paused-clock spread test to the QMux pair with default settings (RTT probe on), and check that it fails with the jitter removed.
