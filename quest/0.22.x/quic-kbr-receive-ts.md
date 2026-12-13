# [M] Graduate BBR3 delay bound and auto receive-ts on KBR

## Goal

`CongestionControl::Kbr` uses `draft-ietf-quic-receive-ts-03` forward-delay trend detection automatically on both clients and relays whenever the peer supports receive timestamps, falling back cleanly to KBR's RTT step-down when the peer does not (such as Chrome). Native `kuic`-to-`kuic` uplinks, mobile viewers, and relay-to-relay links isolate forward queue growth from reverse-path ACK jitter with no new CLI or TOML knob.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ split `bbr3::delay_bound` + auto-enabled `receive_timestamps` on `CongestionControl::Kbr` out of `/quest/0.24/quic-realtime.md` into active `0.22.x` work, enabling auto-request on **both clients and relays** (superseding the 2026-10-17 "relay never requests timestamps" and 2026-10-30 "only `Realtime` sessions pay the ACK bytes" decisions in `/quest/0.24/quic-realtime.md`) while keeping GCC and SCReAMv2 (no pruning) in `/quest/0.24/quic-realtime.md` (rejected: clients-only auto-request; dropping auto `receive_timestamps` on KBR; pruning GCC and SCReAMv2; leaving `bbr3::delay_bound` parked in `m5`).

`bbr3` already implements the hand-off from RTT step-down to forward-delay trend detection once timestamps arrive (`rtt_step_down_hands_off_to_receive_timestamps` in `rs/kongest/src/bbr3/mod.rs`), and `kuic` already sends receive timestamps to any peer that requests them (`transport::Config::receive_timestamps`).

Guidance:

- **Resolve open `bbr3::delay_bound` findings before flipping the default:** Carry over and resolve the two open items from [moq-dev/moq#7544](https://github.com/moq-dev/moq/pull/7544): trim `ProbeBW_UP`'s short transient queues and explain/fix why post-drop utilization fell to 80% on `cellular-step` and `cellular-deep` where BBR3 gets 98%.
- **Sim and real-socket verification:** Verify on both the seeded sim and real `moq-shaper` sockets (`cellular-step`, `cellular-bursty`, `cellular-deep`, plus the `near-zero` noise floor) under both bulk upload and adaptive-encoder sender models: measure queuing delay p50/p95/p99, throughput, capacity step-down reaction, competing CUBIC share, and native bandwidth probing (`Controller::probes` / `probe_inflight`).
- **Graduate `delay_bound` and report timestamp demand via `kongest::Factory` (additive API):** Graduate `bbr3::Config::delay_bound` out of `kongest`'s `lab` feature and enable `delay_bound: true` in `bbr3::Config::kbr()`. Keep `bbr3::Config::default()` (`CongestionControl::Bbr`) unchanged. Because `moq-uring` has no `CongestionControl` enum and takes an opaque `Arc<dyn kongest::Factory + Send + Sync>` (`rs/moq-uring/src/quic/transport.rs:39,58`, populated from `CongestionControl` in `rs/moq-relay/src/uring.rs:498`), add a defaulted method on `kongest::Factory` (for example `fn receive_timestamps(&self) -> Option<NonZeroU32> { None }`, returning `Some(NonZeroU32::new(32).unwrap())` or the spike-validated cap for `bbr3::Config::kbr()`, and `None` for `Bbr`, `Cubic`, `Unlimited`, and custom factories). Wire `kuic` (or both `moq-tokio` and `moq-uring` when building `kuic::transport::Config` from `congestion`) to apply `factory.receive_timestamps()` when `transport::Config::receive_timestamps` is not already overridden.
- **Interaction with multipath (`max_paths`):** `max_paths` does not exist on `main` yet (kuic's lands crate-private in the many-path route (https://github.com/moq-dev/moq/pull/11208) and turns public in `/quest/m3/quic-multipath/failover-and-api.md`, and moq-tokio's and the relay's in `/quest/m3/quic-multipath/paths-linux.md`). If this quest lands before multipath, single-path `Kbr` enables `receive_timestamps` directly; when `failover-and-api.md` and `paths-linux.md` add `max_paths`, clients configuring `max_paths > 0` skip the factory's auto-enabled `receive_timestamps` (respecting the client fail-loud guard), while servers keep `receive_timestamps` on `Conn<One>` and suppress it per connection on `Conn<Many>` until `/quest/0.24/quic-multipath-receive-ts.md` lands.
- **Docs:** Update `CongestionControl::Kbr` and `CongestionControl::Custom` doc comments in `moq-tokio` (`rs/moq-tokio/src/quic.rs`), `moq-uring`'s `quic::transport::Config` docs (`rs/moq-uring/src/quic/transport.rs`), and `rs/kuic/README.md`.
- **Benchmarks:**
  - Keep `just bench-kuic count` (which runs `Unlimited`) as the transport check per `rs/kuic/AGENTS.md`.
  - Measure browser-egress cost with a `Kbr` sender (with `delay_bound` enabled) whose peer sends no timestamps, confirming `delay::Detector` adds negligible overhead when inactive.
  - Measure `kuic`-to-`kuic` egress ACK bytes and CPU (relay-to-relay and native viewers) when timestamps are active, quantifying the real ACK-size cost of enabling timestamps on relay `Kbr`.

Public API: additive (`bbr3::Config::delay_bound` leaves `lab`; defaulted `receive_timestamps` method on `kongest::Factory`; `Kbr` enables forward-delay step-down when negotiated). Wire: none (existing `draft-ietf-quic-receive-ts-03`).

## Related

- [Realtime uplink congestion control](/quest/0.24/quic-realtime.md) - evaluates and exposes GCC and SCReAMv2 without pruning
- [Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)](/quest/0.24/quic-multipath-receive-ts.md) - extends `receive_timestamps` and KBR's auto-enable to multipath connections
- [kuic moves a negotiated connection onto the many-path route](https://github.com/moq-dev/moq/pull/11208) - adds the client fail-loud guard and server per-connection suppression with kuic's `max_paths`
- [moq-tokio opens extra paths on Linux, and relays accept them](/quest/m3/quic-multipath/paths-linux.md) - skips KBR's auto `receive_timestamps` on multipath clients until `PATH_ACK_RECEIVE_TIMESTAMPS` ships
