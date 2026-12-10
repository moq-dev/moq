# [S] Start kuic multipath path timers only when the path can send

## Goal

In `kuic`, one shared send-readiness gate (`Conn::sends_on`, extended with peer connection ID availability) governs both packet transmission and timer arming so a newly opened multipath path starts its validation, idle, and keep-alive timers only once both handshake confirmation (`HANDSHAKE_DONE`) and the peer's connection ID for that path are present, preventing spurious `ValidationFailed` path abandonments during handshake or CID delays. No public API or wire change.

## Plan

Decided 2026-12-01 (maintainer, on [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7316735826)) and confirmed 2026-12-10 (`/quest-import` of [moq-dev/moq#11243](https://github.com/moq-dev/moq/issues/11243)): ✅ keep `open_path` callable once the handshake completes with no new public API, and refine the timer gate here as a follow-up to [the path lifecycle](/quest/m3/quic-multipath/path-lifecycle.md) (placed in `0.22.x` matching [moq-dev/moq#11248](https://github.com/moq-dev/moq/pull/11248); PR `#11240` is actively landing `path-lifecycle.md` in the `0.22.x` additive phase, as its quest states it lands in either phase).

Guidance:

- Unify the send-readiness check in `rs/kuic/src/connection/multipath.rs` (`Conn::sends_on`, extended to require a peer connection ID for the path) and have both the transmit loop (`transmit_on`) and path timer arming read it so the hold and the clocks cannot disagree.
- Keep a path that cannot send yet in `State::Validating` without arming `PathTimer::PathValidation`, idle, or keep-alive timers in `insert_path`; arm them when `HANDSHAKE_DONE` confirms the handshake or the peer's first connection ID for the path arrives, whichever comes last.
- Add regression tests in `rs/kuic/src/tests/path_lifecycle.rs` covering (a) `HANDSHAKE_DONE` lost several times while an opened path waits and (b) the peer's `PATH_NEW_CONNECTION_ID` arriving seconds after `open_path`, verifying the path validates either way and existing `open_path_once_connected` and `open_path_before_its_connection_id` still pass.
- Follow `rs/kuic/AGENTS.md`: run `just rs kuic-many` and `nix develop --command just bench-kuic count`, verifying one-path rows stay within 1% and negotiated rows stay within budget.

Public API: none. Wire: none.

## Hosts

- linux - acceptance counts instructions under Valgrind

## Waiting

- moq-dev/moq: wait for [the path lifecycle PR](https://github.com/moq-dev/moq/pull/11240) to merge into `main` (which lands `insert_path`, `sends_on`, and `rs/kuic/src/tests/path_lifecycle.rs`); check via `gh pr view 11240 -R moq-dev/moq --json state`

## Closes

- [#11243](https://github.com/moq-dev/moq/issues/11243)

## Related

- [kuic opens, validates, and abandons extra paths](/quest/m3/quic-multipath/path-lifecycle.md) - introduces `open_path`, `insert_path`, and `sends_on`
- [kuic moves traffic off a silent path and opens multipath to its users](/quest/m3/quic-multipath/failover-and-api.md) - later multipath failover and public API work
