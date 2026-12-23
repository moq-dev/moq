# [M] Unify QMux and kuic sans-IO connection state machines

## Goal

`kuic` owns one shared implementation of each connection-level state machine used by both QUIC and QMux:

- One liveness, idle-timeout, and keep-alive timer machine (absorbing the probe interval, stale threshold, and floors [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) derives from `idle_timeout` and `ping_interval` across QUIC and QMux).
- One transport-parameter codec with an explicit QUIC vs QMux profile, removing `rs/kuic/src/connection/mux/params.rs`'s divergent second pass.
- One shared `Datagrams` wrapper and one unified stream-ack, ordered `RESET_STREAM_AT`, and close-drain contract.

Boundaries and non-goals: internal refactor inside `rs/kuic` and `rs/qmux`; no wire changes and no breaking public API changes.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the QMux audit): ✅ Unify sans-IO core AND shared async Session/Stream handles now (rejected: defer async handles to `quic-sansio-driver`).

Guidance:

- Fold `mux::Timer` and QUIC's idle/keep-alive timer into one timer module parameterized by transport capability (ACK-eliciting packets vs `QX_PING` records, plus optional backpressure deferral) and by the effective idle deadline each transport computes: QUIC floors it at three PTOs of the current space and uses `handshake_timeout` during the handshake, QMux floors the negotiated idle at one second (`MUX_MIN_IDLE_TIMEOUT`). Keep that floor, or a high-RTT QUIC connection closes before its recovery probes run; add a high-RTT test that it survives the merge (found re-reviewing [moq-dev/moq#9730](https://github.com/moq-dev/moq/pull/9730)). This keeps the probe and stale derivation and one-way-sender liveness from diverging again.
- Parameterize `TransportParameters` decode/encode by profile (`Quic` vs `QMux(Version)`) so duplicate-parameter rejection, forbidden QUIC v1 parameters, `max_record_size`, and `application_protocols` run in one pass with no QUIC-only checks (`min_ack_delay`, receive timestamps) applied to QMux blobs.
- Align `Datagrams`, stream flush-ack confirmation, ordered `RESET_STREAM_AT` serialization, and close-drain phase handling so `Connection` and `mux::Connection` expose one consistent contract to the shared async handle layer in [handles](/quest/0.24/qmux-consolidation/handles.md).

Public API: none. Wire: none.
