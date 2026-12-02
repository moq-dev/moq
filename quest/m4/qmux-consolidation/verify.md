# [M] Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance

## Goal

Pure `kla` state-machine checks (running directly on the Rust implementation in `cargo nextest`, including fairness-based liveness) prove the unified connection liveness/keep-alive/close-drain machine, driver wakeup/flush ordering (`Phase`, `RecvWake`, and flush-confirmed `transmitted()`), and ordered `RESET_STREAM_AT` + `STOP_SENDING` races, and a deterministic Rust-to-JS conformance vector suite replays identical wire and state-machine edge cases against both `kuic::connection::mux::Connection` and `js/qmux` in CI.

Boundaries and non-goals: no WASM compilation of `js/qmux`; no new standalone TLA+ models; conformance stays deterministic and fast enough for the PR merge gate without sleeping or live sockets.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the QMux audit): ✅ Confirm full scope including formal proofs and Rust-to-JS conformance vectors (rejected: Correctness and web-transport ports only; Drop).

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ switch QMux verification from standalone TLA+ specs under `rs/moq-net/verify/` to pure `kio::model` state machines with SCC liveness checking, matching the repo-wide retirement of Rust TLA+ models (rejected: adding new TLA+ specs).

Decided 2026-12-01 (maintainer, /quest-import of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ these checks run on `kla` once [moq's model checks run on kla](/quest/m4/formal-invariants/kla.md) lands, keep-alive and close-drain termination with `kla::live` (rejected: a liveness checker built into `kio::model`; TLC for liveness).

Guidance:

- Run exhaustive `kla` safety and liveness checks directly over the unified Rust state machines in `cargo nextest` (`kla` as a dev-dependency, matching [send-credit-machine](/quest/m4/send-credit-machine.md)).
- Model and check:
  1. Connection liveness, the derived probe interval and stale threshold, one-way-sender probing, and close-drain termination (no premature idle kill of active senders, no missed dead-peer timeout, no deadlock during `Phase::Flushing` / `Phase::Closing`).
  2. Driver wakeup and flush ordering (`RecvWake`, `poll_flush`, flush-gated `transmitted()` / `reset_acked()`). These live in `rs/qmux/src/driver.rs`'s async poll code, which a model of `mux::Connection` never runs: pull the driver's step decisions into a pure transition function that both the driver and the model use, or add a deterministic test of the real poll path with a scripted transport that holds back `poll_flush` and wakes the receive and write sides separately, asserting `transmitted()` and `reset_acked()` fire only after a completed flush and no wakeup is lost (found re-reviewing [moq-dev/moq#9730](https://github.com/moq-dev/moq/pull/9730)).
  3. Ordered `RESET_STREAM_AT` + `STOP_SENDING` + buffered reliable prefix races.
- Add a shared checked-in conformance vector suite (wire bytes, scripted events, expected outgoing frames/errors/states) replayed deterministically by both Rust unit tests against `kuic::connection::mux::Connection` and `bun test` in `js/qmux`, covering `qmux-00`/`01`/`02` framing, transport parameters, `QX_PING` coalescing and monotonicity, `RESET_STREAM_AT`, `FINAL_SIZE_ERROR`, and close handling.

Public API: none. Wire: none.

## Required

- [Unify QMux and kuic sans-IO connection state machines](/quest/m4/qmux-consolidation/core.md) - models and tests the unified state machines
- [moq's model checks run on kla](/quest/m4/formal-invariants/kla.md) - provides fairness-based liveness checking for keep-alive and close-drain termination
