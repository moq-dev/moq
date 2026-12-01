# [M] Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance

## Goal

Pure state-machine checks (running directly on the Rust implementation in `cargo nextest`: safety with `kio::model`, fairness-based liveness with `kla::live`) prove the unified connection liveness/keep-alive/close-drain machine, driver wakeup/flush ordering (`Phase`, `RecvWake`, and flush-confirmed `transmitted()`), and ordered `RESET_STREAM_AT` + `STOP_SENDING` races, and a deterministic Rust-to-JS conformance vector suite replays identical wire and state-machine edge cases against both `kuic::connection::mux::Connection` and `js/qmux` in CI.

Boundaries and non-goals: no WASM compilation of `js/qmux`; no new standalone TLA+ models; conformance stays deterministic and fast enough for the PR merge gate without sleeping or live sockets.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the QMux audit): ✅ Confirm full scope including formal proofs and Rust-to-JS conformance vectors (rejected: Correctness and web-transport ports only; Drop).

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ switch QMux verification from standalone TLA+ specs under `rs/moq-net/verify/` to pure `kio::model` state machines with SCC liveness checking, matching the repo-wide retirement of Rust TLA+ models (rejected: adding new TLA+ specs).

Guidance:

- Run exhaustive `kio::model` safety checks directly over the unified Rust state machines in `cargo nextest` (using `kio`'s `model` dev-feature, matching [send-credit-machine](/quest/m4/send-credit-machine.md)), and `kla::live` liveness checks as below.
- Model and check:
  1. Connection liveness, soft/hard keep-alive, one-way-sender probing, and close-drain termination (no premature idle kill of active senders, no missed dead-peer timeout, no deadlock during `Phase::Flushing` / `Phase::Closing`).
  2. Driver wakeup and flush ordering (`RecvWake`, `poll_flush`, flush-gated `transmitted()` / `reset_acked()`). These live in `rs/qmux/src/driver.rs`'s async poll code, which a model of `mux::Connection` never runs: pull the driver's step decisions into a pure transition function that both the driver and the model use, or add a deterministic test of the real poll path with a scripted transport that holds back `poll_flush` and wakes the receive and write sides separately, asserting `transmitted()` and `reset_acked()` fire only after a completed flush and no wakeup is lost (found re-reviewing [moq-dev/moq#9730](https://github.com/moq-dev/moq/pull/9730)).
  3. Ordered `RESET_STREAM_AT` + `STOP_SENDING` + buffered reliable prefix races.
- Add a shared checked-in conformance vector suite (wire bytes, scripted events, expected outgoing frames/errors/states) replayed deterministically by both Rust unit tests against `kuic::connection::mux::Connection` and `bun test` in `js/qmux`, covering `qmux-00`/`01`/`02` framing, transport parameters, `QX_PING` coalescing and monotonicity, `RESET_STREAM_AT`, `FINAL_SIZE_ERROR`, and close handling.

Liveness (keep-alive and close-drain termination) is checked with `kla::live`, the fairness-based checker in kixel-ai/rust2's `kla` crate, moq's model checker moved out of `kio::model`. How moq takes `kla` is an open decision under [formal-invariants](/quest/m4/formal-invariants/README.md)'s `## Waiting`.

Public API: none. Wire: none.

## Waiting

- Maintainer: this quest's liveness checks need `kla::live` from kixel-ai/rust2's `kla` crate, which moq cannot use yet; settle the open decision on how moq takes `kla` under [formal-invariants](/quest/m4/formal-invariants/README.md)'s `## Waiting` before starting.

## Required

- [Unify QMux and kuic sans-IO connection state machines](/quest/m4/qmux-consolidation/core.md) - models and tests the unified state machines
