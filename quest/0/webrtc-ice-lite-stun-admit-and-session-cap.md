# [S] Fix WebRTC ICE-lite STUN admission DoS, max_sessions pre-check, and Session::run loop

## Goal

Close two DoS bugs introduced in `#14215` (`b5050190d9`) before the next `release` cut: unproved spoofed STUN Binding Requests exhausting `Sources::held` (`MAX_CANDIDATES = 100`) and `whep::accept` / `whip::accept` hitting the MoQ origin before checking `max_sessions`. Also remove the per-POST `HashMap` eviction allocation under the UDP demux lock, expose `pub remote: Option<IpAddr>` on `whip::Request` and `whep::Request` for direct embedders, and clean up `#14502`'s dead `select!` arms and per-event `Box::new(event)` allocation in `Session::run`.

Non-goals: reverting `#14215` ICE-lite support or reverting `#14502`'s `MediaRole`/`EgressSource` cleanup.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` PR `#14553` review): ✅ expose `pub remote: Option<IpAddr>` on `whip::Request` and `whep::Request` in `0.22` for direct embedders, matching sibling `pub` optional fields (`rate`, `references`) on both `#[non_exhaustive]` structs (rejected: keeping `remote` crate-private in `0.22`).

Verified state on `main`:

- `rs/moq-webrtc/src/ice/agent.rs:585-631`: `self.sources.admit(src, request.is_some() && self.rtc.accepts(&input))` runs at line 585 *before* `lite.request(src, local, data)` at line 606 drops unproved addresses. Replaying a signed STUN Binding Request from 100 spoofed source IPs fills `Sources::held` to `MAX_CANDIDATES` even though `str0m` never receives them, permanently blocking legitimate fallback candidates and NAT roaming.
- `rs/moq-webrtc/src/server/whep.rs:237-255` and `whip.rs:217-224`: `whep::accept` executes `resolve(...)` (origin follow + request + up to 5s catalog wait) and `whip::accept` creates a hidden route + `IngestSink` *before* `mux.register(...)` rejects with `Error::SessionLimit` (HTTP 503).
- `rs/moq-webrtc/src/server/mux.rs:371-383`: `Registry::evict` allocates a fresh `HashMap` and scans all `MAX_PENDING = 1024` entries while holding the global UDP demux mutex.
- `rs/moq-webrtc/src/server/whip.rs:142` and `whep.rs:182`: `Request::remote` is `pub(crate)`, preventing direct embedders calling `accept()` from supplying peer IPs for per-source pending eviction.
- `rs/moq-webrtc/src/session.rs:47, 144-158, 189-299` (`#14502`): `Session::run` has four copy-pasted `_ = std::future::pending::<()>() => unreachable!()` `tokio::select!` arms, heap-allocates `Action::Agent(Box::new(event))` on every `agent.drive()` event, keeps `#[non_exhaustive]` on private `enum MediaRole`, and silently drops `rate` in `Session::with_rate` on egress sessions.

Steps:

1. **Gate `Sources::admit` on ICE-lite path proof (`rs/moq-webrtc/src/ice/agent.rs:585-631`)**:
   - Move `self.sources.admit(...)` right before `self.rtc_mut().handle_input(...)` for both proved pass-through packets and `lite.answered` releases so unproved spoofed IPs never consume `Sources::held` slots.
   - Add a regression test sending 100+ spoofed-source signed STUN Binding Requests *before* the real peer connects, verifying the real peer still connects and roams cleanly.
2. **Pre-check `max_sessions` before origin work (`rs/moq-webrtc/src/server/{whep,whip,mux}.rs`)**:
   - Add a cheap `mux.is_full()` check right after `parse_offer` in `whep::accept` and `whip::accept` (keeping the authoritative check in `mux.register` for races), and test that rejected 503 WHEP offers make zero origin broadcast requests.
   - Maintain per-source pending counts in `Registry` instead of allocating a `HashMap` over 1,024 entries under the UDP demux lock during `evict`.
   - Change `pub(crate) remote: Option<IpAddr>` to `pub remote: Option<IpAddr>` on `whip::Request` (`whip.rs:142`) and `whep::Request` (`whep.rs:182`), matching sibling `pub` optional fields (`pub rate`, `pub references`) on both `#[non_exhaustive]` structs, and test direct `accept()` per-source eviction with distinct `remote` IPs.
3. **Clean up `Session::run` (`rs/moq-webrtc/src/session.rs`)**:
   - Split `run_ingest` / `run_egress` (or match on `&mut self.role` around dedicated loops) to delete `Action`, the per-event `Box::new(event)`, and all four `pending() => unreachable!()` arms.
   - Remove `#[non_exhaustive]` on private `MediaRole`, move `rate` onto `Session::ingest` or assert/document role usage, and restore unit coverage for `MediaRole::accepts`.

Validation:

- Run `just rs fast moq-webrtc`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: additive `pub remote: Option<IpAddr>` field on `#[non_exhaustive]` `whip::Request` and `whep::Request` (patch-safe). Wire: none.
