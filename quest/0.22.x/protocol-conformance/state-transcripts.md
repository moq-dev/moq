# [M] Add cross-language QMux and MoQ control state-machine conformance transcripts

## Goal

Extend the declarative state-machine regression pattern of `vectors/resume-model/regressions.json` to two shared conformance transcripts (`vectors/state/qmux.json` and `vectors/state/control.json`) replayed by both Rust and JS test suites with mocked clocks so session-level state-machine and error-classification parity cannot drift again.

Non-goals: replacing `klaw` proofs or `test/interop/` live end-to-end tests, or testing transport I/O timing on host wall clocks.

## Plan

Steps:

1. **QMux state-machine transcript (`vectors/state/qmux.json`)**:
   - Script deterministic sans-IO / mocked-clock event sequences and expected outcomes (`open`, `send_datagram_max`, `close(transport_error)`) run against both `rs/kuic/src/connection/mux/` and `js/qmux/src/session.ts`:
     - Handshake timer vs idle timer ordering when `idle_timeout < handshake_timeout` (must stay alive until `handshake_timeout`, then arm idle timer only after peer `QX_TRANSPORT_PARAMETERS` arrive).
     - `STREAM_DATA_BLOCKED` on local uni stream (`STREAM_STATE_ERROR`), unopened local bidi stream (`STREAM_STATE_ERROR`), and peer stream past `MAX_STREAMS` (`STREAM_LIMIT_ERROR`).
     - Bilateral datagram disable: local `max_datagram_frame_size` set to `None` / `null` with peer receive enabled reports `max_datagram_size == 0` on both Rust and JS (preserving MoQ's single `max_datagram_size == 0` contract).
2. **MoQ control & boundary transcript (`vectors/state/control.json`)**:
   - Script deterministic control-plane cases replayed against both `rs/moq-net` and `js/net`:
     - IETF Request ID parity (`even`/`odd`), `< 2^62`, and `GoingAway` cutoff across Draft-18, Draft-20, Draft-22, and Draft-23 in both client and server roles, including `SUBSCRIBE_TRACKS`.
     - Client `GOAWAY` carrying a non-empty `new_session_uri` closing the session with `ProtocolViolation` on both `moq-lite` and IETF.
     - Direct-path validation on `consume_broadcast` / `consumeBroadcast` rejecting `*`, `.`, `..`, control characters, and `> 32` segments on both `moq-lite` and IETF.
     - Stream error boundary round-trip verifying peer `StreamCode.NotFound` (`0x33`), `TooFarBehind`, `FrameTooLarge`, `GroupTooLarge`, and `TimestampMismatch` decode to their typed error variants/subclasses on both sides.
3. Run `just ci` with mocked clocks (`Manual` / `kio::clock`) and zero host-wall waits.

Public API: none. Wire: none.

## Required

- [Fix JS @moq/net IETF control validation, Mandatory Track Properties, and DoS caps](/quest/0.22.0/js-net-ietf-control-and-limits.md) - JS IETF Request ID and client `GOAWAY` checks must land first
- [Fix JS @moq/net moq-lite validation, consumeBroadcast paths, and NotFound errors](/quest/0.22.0/js-net-lite-validation-and-errors.md) - JS `consumeBroadcast` validation and `fromTransport(NotFound)` must land first
- [Fix Rust kuic::mux and JS @moq/qmux wire, datagram, and idle-timer parity](/quest/0.22.0/qmux-wire-and-timer-parity.md) - Rust `STREAM_DATA_BLOCKED` and JS bilateral datagram / pre-handshake idle timer fixes must land first
