# [M] Prove moq-webrtc ICE agent lifecycle and UDP mux security invariants with kla

## Goal

Exhaustively check `moq-webrtc`'s shared-socket UDP demux table (`rs/moq-webrtc/src/server/mux.rs` `Registry`) and `ice::Agent` connection lifecycle wrapper (`rs/moq-webrtc/src/ice/agent.rs`) with `kla` and `kla::live` in `cargo nextest`, proving spoofed STUN packets cannot hijack another session's address route, bounded address tables never leak or drift, and every agent cleanly connects or terminates under timeout, close, or backpressure.

Non-goals: modeling `str0m::Rtc` internals, SDP parsing, RTP/RTCP codec packetization, or standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Run `moq-webrtc` mux and agent proofs immediately on `kla 0.4.0` (`Machine` + `kla::live`), focusing on `moq-webrtc`'s own routing security and lifecycle wrapper rather than `str0m` internals (rejected: waiting on `kla::history`).

Scope:

1. **Shared UDP mux security and table invariants (`server/mux.rs`)**:
   - Extract or directly model `Registry` (`by_ufrag`, `by_addr`, `claims`, per-session `addrs` capped at `MAX_ADDRS`) under arbitrary session registrations, signed and unsigned STUN binding requests, spoofed source addresses, `Route::confirm`, full-inbox drops, and session teardown (`Registration::drop`).
   - Prove `NoUnconfirmedHijack` (a signed binding request from a second session for an address held by a live session only records a claim and never diverts non-STUN traffic until `Route::confirm` or the holder ends), `BoundedPerSessionAddrs` (`addrs.len() <= MAX_ADDRS`), `TableConsistency` (`by_addr`, `claims`, and each session's `addrs` stay in exact bijection with no orphaned entries after teardown or eviction), and `ConfirmedTakeoverClean`.
2. **ICE agent lifecycle and termination (`ice/agent.rs`)**:
   - Extract the pure transition logic around `Phase::{Establishing, Connected, Failed}`, `closing`, `outbox` backpressure, `CHECKS` ring bounds, `ESTABLISH_TIMEOUT`, and DTLS handshake timeout, and check it with `kla` + `kla::live`.
   - Prove `EventuallyConnectsOrFails` (a silent peer or DTLS stall always hits timeout and transitions to `Phase::Failed(Error::Timeout)`), `CloseDrainsOutbox` (queued datagrams flush before closing once writable, or fail cleanly on fatal error), and `TerminalPhaseSticky` (once `Failed`, every later poll returns the same failure without mutating state).
3. Include witness (`find`) and negative-control checks (such as removing the `Route::confirm` guard to confirm `NoUnconfirmedHijack` trips). Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.
