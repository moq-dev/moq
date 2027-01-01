# [M] Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance

## Goal

Pure `klaw` state-machine checks (running directly on the Rust implementation in `cargo nextest`, including fairness-based liveness) prove the `rattle/qmux`-backed connection liveness/keep-alive/close-drain machine, `rs/qmux` async driver wakeup/flush ordering (`Phase`, `RecvWake`, and flush-confirmed `transmitted()`), and ordered `RESET_STREAM_AT` + `STOP_SENDING` races, and a deterministic Rust-to-JS conformance vector suite replays identical wire and state-machine edge cases against both `rs/qmux` and `js/qmux` in CI.

Boundaries and non-goals: no new standalone TLA+ models; conformance stays deterministic and fast enough for the PR merge gate without sleeping or live sockets.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the QMux audit): ✅ Confirm full scope including formal proofs and Rust-to-JS conformance vectors (rejected: Correctness and web-transport ports only; Drop).

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ switch QMux verification from standalone TLA+ specs under `rs/moq-net/verify/` to pure `kio::model` state machines with SCC liveness checking, matching the repo-wide retirement of Rust TLA+ models (rejected: adding new TLA+ specs).

Decided 2026-12-01 (maintainer, /quest-import of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ these checks run on `klaw` once [moq's model checks run on klaw](https://github.com/moq-dev/moq/pull/10047) lands, keep-alive and close-drain termination with `klaw::live` (rejected: a liveness checker built into `kio::model`; TLC for liveness).

Updated 2027-01-01 (maintainer, `/quest-plan` vision backlog audit): ✅ fold into [rattle-qmux](/quest/0.23.x/rattle-qmux/README.md) after dropping superseded `qmux-kuic-core.md`, verifying the cut-over `rattle/qmux`-backed `rs/qmux` and `js/qmux` implementations directly.

Guidance:

- Run exhaustive `klaw` safety and liveness checks directly over the Rust `rs/qmux` driver and `rattle/qmux` state machines in `cargo nextest` (`klaw` as a dev-dependency, matching [send credit](https://github.com/moq-dev/moq/pull/11744)).
- Model and check:
  1. Connection liveness, the derived probe interval and stale threshold, one-way-sender probing, and close-drain termination (no premature idle kill of active senders, no missed dead-peer timeout, no deadlock during `Phase::Flushing` / `Phase::Closing`).
  2. Driver wakeup and flush ordering (`RecvWake`, `poll_flush`, flush-gated `transmitted()` / `reset_acked()`). These live in `rs/qmux/src/driver.rs`'s async poll code, which a pure sans-IO model never runs: pull the driver's step decisions into a pure transition function that both the driver and the model use, or add a deterministic test of the real poll path with a scripted transport that holds back `poll_flush` and wakes the receive and write sides separately, asserting `transmitted()` and `reset_acked()` fire only after a completed flush and no wakeup is lost (found re-reviewing [moq-dev/moq#9730](https://github.com/moq-dev/moq/pull/9730)).
  3. Ordered `RESET_STREAM_AT` + `STOP_SENDING` + buffered reliable prefix races.
- Add a shared checked-in conformance vector suite (wire bytes, scripted events, expected outgoing frames/errors/states) replayed deterministically by both Rust unit tests against `rs/qmux` (`rattle/qmux`) and `bun test` in `js/qmux`, covering `qmux-00`/`01`/`02` framing, transport parameters, `QX_PING` coalescing and monotonicity, `RESET_STREAM_AT`, `FINAL_SIZE_ERROR`, and close handling.

Public API: none. Wire: none.

## Required

- [Cut rs/qmux over to rattle/qmux and deprecate kuic::connection::mux](/quest/0.23.x/rattle-qmux/rs-cutover.md) - cuts `rs/qmux` over to `rattle/qmux` before verifying the final driver and Rust conformance side
- [Cut js/qmux over to rattle/qmux wasm32 and delete hand-written TypeScript protocol mirror](/quest/0.23.x/rattle-qmux/js-cutover.md) - cuts `js/qmux` over to `rattle/qmux` `wasm32` before verifying JS conformance against the shared vectors
