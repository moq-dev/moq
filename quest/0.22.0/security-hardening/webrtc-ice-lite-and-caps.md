# [M] Switch moq-webrtc server to ICE-lite by default with separate pending caps and SDP pre-parse bounds

## Goal

Make server-side ICE UDP SSRF and unverified STUN reflection/amplification unrepresentable on `moq-webrtc`'s WHIP/WHEP server by answering as ICE-lite by default, isolate unestablished pending sessions behind their own global budget with heaviest-source (IPv4 or IPv6 `/64`) eviction while adding optional `server::Config::{policy, max_sessions}` (defaulting `max_sessions` to `None`) plus a matching `moq` CLI flag, and cap total SDP `m=` sections (including refused ones) and raw `a=candidate:` lines before `str0m` parses an offer.

Non-goals: breaking `moq_webrtc::server::Config` or `Server::bind` / `Server::feed` signatures, imposing a silent active-viewer ceiling on existing `0.22.x` deployments, breaking `127.0.0.1` local dev/test flows, or changing `moq-webrtc` outbound client behavior (`client::Config` already carries `DialPolicy`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` and review):
- ✅ Run `moq-webrtc`'s WHIP/WHEP server in ICE-lite mode by default (`str0m` `set_ice_lite(true)`) with pre-parse SDP section/candidate limits (rejected: adaptive full-ICE fallback for `a=ice-lite` offers; keeping full-ICE server with public-only `DialPolicy` default that breaks loopback dev/tests).
- ✅ Give pending/unestablished WebRTC sessions their own separate bounded budget (global `1,024` pending cap with heaviest-source eviction by canonical IPv4/IPv6-`/64` instead of a hard per-source refusal that would cap a TLS reverse proxy) and leave active `server::Config::max_sessions` unlimited by default (`None`) in `0.22.x`, adding additive `#[non_exhaustive]` `server::Config::{policy, max_sessions}` and a matching `moq` CLI flag (rejected: sharing one `1,024` budget for pending and active sessions; default `16,384` active cap; adaptive ICE-lite fallback; full-ICE with public-only `DialPolicy` default; deferring `server::Config` fields to `0.23`).

Verified state on `main` (`ca356acb19`):
- `rs/moq-webrtc/src/ice/wire.rs:178,260-262`: `Socket::new` initializes `policy: kuic_sock::DialPolicy::default()` (`Scope::Any`), permitting loopback, RFC1918 private LAN/VPC, link-local / cloud metadata (`169.254.169.254`), multicast, and arbitrary third-party IPs.
- `rs/moq-webrtc/src/server/mod.rs:171-184,334`, `rs/moq-webrtc/src/server/whip.rs:232-244`, `rs/moq-webrtc/src/server/whep.rs:248-264`, `rs/moq-webrtc/src/server/mux.rs:324,658`: `whip::accept` and `whep::accept` run full-ICE with no `DialPolicy` and no cap on unestablished pending sessions (`ESTABLISH_TIMEOUT = 30s`, `rs/moq-webrtc/src/ice/agent.rs:21`); `Agent::with_raw_packets` (`rs/moq-webrtc/src/ice/agent.rs:275,394`) immediately triggers `Input::Timeout`, spraying STUN Binding Requests (~600-700 packets over ~21 s) to up to `MAX_CANDIDATES = 100` unverified offer candidates per POST.
- `rs/moq-cli/src/webrtc.rs:141` constructs `moq_webrtc::server::Config::default()` setting only `ice_candidates`, and mounts the WHIP/WHEP routers with no auth when run directly.
- `rs/moq-webrtc/src/sdp.rs:50-83`: `MAX_SECTIONS = 256` counts only accepted audio/video sections (excluding refused sections like `m=text`/`m=application` or surplus WHEP media lines), allowing tens of thousands of refused sections and `a=candidate:` lines within the 2 MiB axum body limit to be parsed by `str0m` and echoed in answers before `check_candidates` rejects them.

Implementation:
- **ICE-lite on WHIP/WHEP server (`rs/moq-webrtc/src/server/{whip.rs,whep.rs}`)**:
  - Build server `str0m::Rtc` instances with `.set_ice_lite(true)` so the server never initiates outbound STUN probes to attacker-supplied offer candidates and only replies to incoming STUN Binding Requests from verified peer source addresses. Local `127.0.0.1` tests and standard full-ICE clients (browsers, `moq-webrtc` client, OBS, GStreamer) continue working without config changes; `a=ice-lite` offers are cleanly rejected per RFC 8445 section 6.1.1 with `InvalidSdp` / `400 Bad Request`.
  - Note: `rs/moq-webrtc/src/ice/agent/test.rs:134` (`an_ice_lite_offerers_candidate_is_checked_unprompted`) and `rs/moq-webrtc/src/server/mux/feed.rs:394` (`an_ice_lite_peer_connects`) test `Agent` / `Mux` directly rather than `whip::accept` / `whep::accept`, so they stay valid.
- **Separate pending session budget + additive `server::Config` and `moq-cli` flag (`rs/moq-webrtc/src/server/{mod.rs,mux.rs,whip.rs,whep.rs}`, `rs/moq-cli/src/webrtc.rs`)**:
  - Track pending (unestablished, pre-ICE/DTLS) sessions under a dedicated internal budget completely separate from established active sessions: a global pending cap (e.g., `MAX_PENDING_SESSIONS = 1_024`) with **heaviest-source eviction** keyed by canonical IPv4 or IPv6 `/64` (`source_key` when peer IP is available via axum `ConnectInfo` / request extensions) rather than a hard per-source refusal. When the global pending table is full, evict the oldest pending session from the source holding the most pending slots (releasing any pending slot immediately once ICE/DTLS connects or `ESTABLISH_TIMEOUT` / drop fires). Direct clients from one abusive source evict only their own oldest pending slots without touching legitimate sources or active sessions; behind a documented TLS reverse proxy (`doc/bin/webrtc.md:22`, where every client shares the proxy's `ConnectInfo` IP), all 1,024 pending slots remain available rather than refusing at 32, degrading cleanly to oldest-of-1,024 eviction.
  - On `#[non_exhaustive] pub struct server::Config`, add `pub policy: kuic_sock::DialPolicy` (default `DialPolicy::default()` so loopback dev/tests keep working while production deployments can restrict reply destinations) and `pub max_sessions: Option<usize>` (default `None` so existing `0.22.x` deployments with >1,024 viewers see no surprise ceiling; when set to `Some(cap)`, enforce across active sessions and return `503 Service Unavailable` when full).
  - Add matching `--max-sessions` / `MOQ_WEBRTC_MAX_SESSIONS` (optional) on `rs/moq-cli/src/webrtc.rs` and wire `config.policy` onto each accepted session's `ice::Socket`.
- **Pre-parse SDP bounds (`rs/moq-webrtc/src/sdp.rs`)**:
  - Before calling `SdpOffer::from_sdp_string`, scan the raw SDP line-by-line and reject offers exceeding `MAX_SECTIONS` total `m=` lines (accepted + refused combined) or exceeding a hard cap on total `a=candidate:` lines (e.g., `MAX_CANDIDATES * 4` raw lines before deduplication, still enforcing `MAX_CANDIDATES = 100` unique candidates after parsing).

Verification:
- Unit & integration tests in `rs/moq-webrtc` and `rs/moq-cli`:
  - WHIP and WHEP `accept` emit `a=ice-lite` in answers and send zero outbound UDP packets toward offer `a=candidate:` destinations (including loopback/private IPs) before a peer sends a STUN Binding Request.
  - Pending POST floods from one source evict that source's own oldest pending slots once `MAX_PENDING_SESSIONS` fills without blocking another source or established active sessions; connecting or timing out releases the pending slot.
  - Behind a shared single source IP (simulating a TLS reverse proxy where every request shares one `ConnectInfo` IP), more than 32 concurrent viewers join cleanly up to the full `MAX_PENDING_SESSIONS` budget, and overflow evicts only the oldest pending slot rather than locking out active sessions.
  - `server::Config::max_sessions` defaults to `None` (allowing arbitrary active sessions unless configured), enforces `Some(n)` cleanly with `503` when set, and `policy` filters disallowed reply destinations when restricted.
  - Offers with >`MAX_SECTIONS` total `m=` sections (including `m=application`/`m=text`) or excessive `a=candidate:` lines are rejected before `str0m` parsing.
- Run `quest gate cargo test -p moq-webrtc -p moq-cli` and `quest gate just api-diff --deny --changed=origin/main`.

Public API: additive (`moq_webrtc::server::Config` gains `policy` and `max_sessions` on `#[non_exhaustive]` struct; `moq-cli` gains optional `--max-sessions`). Wire: SDP answers from WHIP/WHEP server advertise `a=ice-lite` (standard RFC 8445).
