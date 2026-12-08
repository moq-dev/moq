# [M] Graduate BBR3 delay bound and auto receive-ts on KBR

## Goal

`CongestionControl::Kbr` uses `draft-ietf-quic-receive-ts-03` forward-delay trend detection automatically on single-path connections whenever the peer supports receive timestamps, falling back cleanly to KBR's RTT step-down when the peer does not (such as Chrome). Native `kuic`-to-`kuic` uplinks and mobile viewers isolate forward queue growth from downlink ACK jitter with no new CLI or TOML knob.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ split `bbr3::delay_bound` + auto-enabled `receive_timestamps` on `CongestionControl::Kbr` out of `/quest/m5/quic-realtime.md` into active `0.22.x` work, while keeping GCC and SCReAMv2 (no pruning) in `/quest/m5/quic-realtime.md` (rejected: pruning GCC and SCReAMv2; promoting all of `quic-realtime.md` into active work now; leaving `bbr3::delay_bound` parked in `m5`).

`bbr3` already implements the hand-off from RTT step-down to forward-delay trend detection once timestamps arrive (`rtt_step_down_hands_off_to_receive_timestamps` in `rs/kongest/src/bbr3/mod.rs`), and `kuic` already sends receive timestamps to any peer that requests them (`transport::Config::receive_timestamps`).

Guidance:

- Before enabling `delay_bound` by default in `bbr3::Config::kbr()`, resolve the two open issues carried over from [moq-dev/moq#7544](https://github.com/moq-dev/moq/pull/7544): trim `ProbeBW_UP`'s short transient queues and explain/fix why post-drop utilization fell to 80% on `cellular-step` and `cellular-deep` where BBR3 gets 98%.
- Verify on both the seeded sim and real `moq-shaper` sockets (`cellular-step`, `cellular-bursty`, `cellular-deep`, plus the `near-zero` noise floor) under both bulk upload and adaptive-encoder sender models: measure queuing delay p50/p95/p99, throughput, capacity step-down reaction, competing CUBIC share, and native bandwidth probing (`Controller::probes` / `probe_inflight`).
- Graduate `bbr3::Config::delay_bound` out of `kongest`'s `lab` feature and enable `delay_bound: true` in `bbr3::Config::kbr()`. Keep `bbr3::Config::default()` (`CongestionControl::Bbr`) unchanged.
- In `moq-tokio` and `moq-uring`, automatically set `transport::Config::receive_timestamps` (bounded per ACK, matching the spike's validated cap) when `CongestionControl::Kbr` is selected and multipath is not enabled (`max_paths == 0`), so single-path `Kbr` requests timestamps while multipath connections respect the fail-loud config guard until `/quest/0.24/quic-multipath-receive-ts.md` lands.
- Update `CongestionControl::Kbr` and `CongestionControl::Custom` doc comments in `moq-tokio` and `moq-uring` and `rs/kuic/README.md`.
- Run `just bench-kuic count` per `rs/kuic/AGENTS.md` on connections whose peer does not advertise `receive-ts`, confirming zero regression on browser egress.

Public API: additive (`bbr3::Config::delay_bound` leaves `lab`; `Kbr` enables forward-delay step-down when negotiated). Wire: none (existing `draft-ietf-quic-receive-ts-03`).

## Related

- [Realtime uplink congestion control](/quest/m5/quic-realtime.md) - evaluates and exposes GCC and SCReAMv2 without pruning
- [Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)](/quest/0.24/quic-multipath-receive-ts.md) - extends `receive_timestamps` and KBR's auto-enable to multipath connections
- [kuic carries one connection over several paths](/quest/m3/quic-multipath/core.md) - enforces the fail-loud config guard against combining `max_paths` and `receive_timestamps`
