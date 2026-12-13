# [M] Prove moq-webrtc ICE agent lifecycle and UDP mux security invariants with kla

## Goal

Exhaustively check `moq-webrtc`'s shared-socket UDP demux table (`rs/moq-webrtc/src/server/mux.rs` `Registry`) and `ice::Agent` connection lifecycle wrapper (`rs/moq-webrtc/src/ice/agent.rs`) with `kla` and `kla::live` in `cargo nextest`, proving spoofed STUN packets cannot hijack another session's address route, bounded address tables never leak or drift, and every agent cleanly connects or terminates under timeout, close, or backpressure.

Non-goals: modeling `str0m::Rtc` internals, SDP parsing, RTP/RTCP codec packetization, or standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Run `moq-webrtc` mux and agent proofs immediately on `kla 0.4.0` (`Machine` + `kla::live`), focusing on `moq-webrtc`'s own routing security and lifecycle wrapper rather than `str0m` internals (rejected: waiting on `kla::history`).

Scope:

1. **Shared UDP mux security and ICE confirmation (`server/mux.rs`, `ice/agent.rs`)**:
   - Model `Registry` (`by_ufrag`, `by_addr`, `claims`, per-session `addrs` capped at `MAX_ADDRS`) composed with `ice::Agent`'s check-validation gate (`checks` ring, `answered`, and `answers_check` verifying a successful binding response matches a recorded `(trans_id, src)` before calling `Route::confirm` on ICE connect) under arbitrary session registrations, signed and unsigned STUN binding requests, spoofed source addresses, spoofed STUN answers/role switches, full-inbox drops, and session teardown (`Registration::drop`).
   - Prove `NoUnconfirmedHijack` (a signed binding request from a second session for an address held by a live session only records a claim and never diverts non-STUN traffic until `answers_check` authorizes `Route::confirm` or the holder ends), `ConfirmRequiresValidCheck` (`Agent` calls `Route::confirm(src)` only for addresses whose `(trans_id, src)` answered a check sent by that agent), `BoundedPerSessionAddrs` (`addrs.len() <= MAX_ADDRS`), and `TableConsistency` (every `by_addr`/`claims` entry appears in its own session's `addrs` while live, permitting lazy eviction in `Registry::holder`, and `Registration::drop` leaves no entries for that session in `by_addr` or `claims`).
2. **ICE agent lifecycle and termination (`ice/agent.rs`)**:
   - Extract the pure transition logic around `Phase::{Establishing, Connected, Failed}`, `closing`, `outbox` backpressure, `CHECKS` ring bounds, `ESTABLISH_TIMEOUT`, and `Rtc` errors/disconnects, and check it with `kla` + `kla::live`.
   - Prove `EventuallyConnectsOrFails` (a silent peer or pre-connect DTLS failure hits `Phase::Failed(Error::Timeout)` via `ESTABLISH_TIMEOUT` or pre-connect DTLS mapping, and any post-connect `Rtc` error or disconnect transitions to `Phase::Failed(_)` without wedging, leaving post-ICE DTLS timeout error typing to [webrtc-dtls-timeout](/quest/m4/webrtc-dtls-timeout.md)), `FailedDrainsOutboxThenErrors` (entering `Failed` locks the first error reason, drains already-queued `events` and `outbox` datagrams such as DTLS `close_notify` while logging and dropping send errors without overwriting the reason, and then returns that fixed error on every subsequent poll), and `CloseDrainsWhenConnected`.
3. Include witness (`find`) and negative-control checks (such as bypassing `answers_check` or removing the `Route::confirm` guard to confirm `NoUnconfirmedHijack` / `ConfirmRequiresValidCheck` trip). Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.

## Related

- [webrtc-dtls-timeout](/quest/m4/webrtc-dtls-timeout.md) - owns post-ICE DTLS timeout error classification
