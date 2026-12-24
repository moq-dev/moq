# [L] Careful Resume (RFC 9959) over NEW_TOKEN for faster egress reconnects

## Goal

`kuic` servers implement RFC 9959 Careful Resume by embedding validated path parameters (`saved_cwnd`, `saved_rtt`, and freshness metadata) inside their existing AEAD-authenticated `NEW_TOKEN` validation tokens, so browsers and native clients reconnecting to the same relay process (same issuing token key) ramp back to full media bitrate without repeating slow-start while bounding queue overshoot via RFC 9959's Safe Retreat. Non-goals: new QUIC wire frames, client-side uplink path caches, cross-process shared token keys or rolling-handover resume, or per-disconnected-client server memory.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ re-open Careful Resume (RFC 9959), superseding the 2026-12-06 rejection in [moq-dev/moq#10842](https://github.com/moq-dev/moq/pull/10842) and the 2026-11-12 deletion notes in [the outage quest](https://github.com/moq-dev/moq/blob/2f81a21375af82a5bca85ffc70ac7174944aec3c/quest/0.22.x/quic-path-return.md) and `/quest/0.22.x/quic-deadline.md`, scoped to **same-process** server egress reconnects carried inside `kuic`'s existing AEAD-authenticated `NEW_TOKEN` payload (`TokenPayload::Validation` in `rs/kuic/src/token.rs`) so both browsers and native clients benefit with zero per-client server RAM and no new shared token-key config (rejected: keeping Careful Resume skipped; adding a shared `token_secret`/`token_key` config for cross-process GOAWAY handovers now; adding a client-side uplink path cache; server-side IP-keyed LRU cache).

Guidance:

- **Measure-first precondition:** Honoring the 2026-11-12 measurement gate from [the outage quest](https://github.com/moq-dev/moq/blob/2f81a21375af82a5bca85ffc70ac7174944aec3c/quest/0.22.x/quic-path-return.md), first measure a live-media redial's slow-start ramp lag (time to full bitrate and missed/degraded frames on a realistic bufferbloat link) before implementing Careful Resume, and record the baseline and post-change numbers in the PR.
- **Token payload and issuing count:** Extend `TokenPayload::Validation` in `rs/kuic/src/token.rs` with optional Careful Resume fields (`saved_cwnd`, `saved_rtt`, and freshness timestamp). Each `server::Config` generates its own random `token_key` (`rs/kuic/src/config/server/mod.rs:112-114`), so a token from another process or incompatible format naturally fails decryption/decoding (`Token::decode` rejects trailing bytes at `rs/kuic/src/token.rs:270`) and falls back cleanly to ordinary slow start; cross-process token-key and replay-state sharing is separate future work. Once `min_rtt` and path capacity stabilize on an established connection, issue at least `validation_token.sent` (default 2) refreshed `NEW_TOKEN` frames so `kuic`'s 2-slot FIFO `TokenMemoryCache` (`rs/kuic/src/token_memory_cache.rs:39-43, 85-89, 118`) evicts the older non-resume handshake tokens and hands out a resume-bearing token on the next dial. Enforce RFC 9959's short freshness window separately from the longer address-validation lifetime so an older token still validates the client address without triggering resume.
- **Preserve native client `TokenStore` across redials:** Today `moq-tokio` and `moq-uring` clients construct a fresh `kuic::client::Config` (with an empty `TokenMemoryCache`) on each dial, so native redials discard saved tokens. Reuse a shared `TokenStore` across dials by the same client in `moq-tokio` and `moq-uring` and verify a reconnect through a runtime adapter returns `NEW_TOKEN` and resumes.
- **Anti-replay and IP binding:** Reuse `kuic`'s existing `TokenLog` single-use anti-replay check and client IP match (`IncomingToken::from_header`): a missing, expired, replayed, or different-IP token falls back cleanly to ordinary slow start.
- **RFC 9959 state machine in `kongest` (additive API):** Add a defaulted no-op resume hook on `kongest::Controller` so external custom controllers remain source-compatible, and implement RFC 9959's phases in `bbr3`/KBR and `cubic`:
  - **Reconnaissance:** Validate the path RTT (`saved_rtt / 2 <= current_rtt <= saved_rtt * 2` per RFC 9959); if RTT diverges, decline the jump and fall back to Normal without entering Unvalidated.
  - **Unvalidated / Validating:** Strictly pace the jump, cap `jump_cwnd` per RFC 9959 (for example `<= saved_cwnd / 2` and bounded by validated pipe capacity), and continue honoring anti-amplification limits before address validation completes.
  - **Safe Retreat:** Enter Safe Retreat on congestion (packet loss or ECN CE) during Unvalidated or Validating.
- **Verification and interop:**
  - Seeded sim across bufferbloat links: reconnect onto the same path (reaching full bitrate without slow-start lag), reconnect onto a narrower path triggering Safe Retreat without persistent queue blowup, reconnect onto a higher-RTT path declining resume in Reconnaissance, replayed/expired/wrong-key token ignored, and a runtime-adapter redial confirming `TokenStore` reuse.
  - Interop: run `test/quic-interop` against its pinned peers (`quic-go`, `ngtcp2`, Cloudflare `quiche`, `quinn`), and verify Chromium's `NEW_TOKEN` return through the browser test suite.
  - Measure under `just bench-kuic count` per `rs/kuic/AGENTS.md` confirming no regression on fresh connections without a resume token.

Public API: additive (defaulted no-op resume hook on `kongest::Controller`). Wire: none (RFC 9959 uses existing RFC 9000 `NEW_TOKEN` frames and Initial tokens).

## Related

- [Per-stream and per-datagram deadlines](https://github.com/moq-dev/moq/blob/d7c6f838ec0/quest/0.22.x/quic-deadline.md) - historical 2026-11-12 deletion record superseded by this quest
