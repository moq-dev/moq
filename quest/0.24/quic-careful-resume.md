# [L] Careful Resume (RFC 9959) over NEW_TOKEN for faster egress reconnects

## Goal

`kuic` servers implement RFC 9959 Careful Resume by embedding validated path parameters (`saved_cwnd`, `saved_rtt`, and freshness metadata) inside their existing AEAD-authenticated `NEW_TOKEN` validation tokens, so reconnecting browsers and native clients (including after GOAWAY handovers) ramp back to full media bitrate without repeating slow-start while bounding queue overshoot via RFC 9959's Safe Retreat. Non-goals: new QUIC wire frames, client-side uplink path caches, or per-disconnected-client server memory.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ re-open Careful Resume (RFC 9959), superseding the 2026-12-06 rejection in [moq-dev/moq#10842](https://github.com/moq-dev/moq/pull/10842), scoped to server egress carried inside `kuic`'s existing AEAD-authenticated `NEW_TOKEN` payload (`TokenPayload::Validation` in `rs/kuic/src/token.rs`) so both browsers and native clients benefit with zero per-client server RAM (rejected: keeping Careful Resume skipped; adding a client-side uplink path cache now; server-side IP-keyed LRU cache).

Guidance:

- Extend `TokenPayload::Validation` in `rs/kuic/src/token.rs` with versioned optional Careful Resume fields (`saved_cwnd`, `saved_rtt`, and issue/freshness timestamp) so older tokens decode cleanly across rolling relay upgrades with a shared token key. Issue refreshed `NEW_TOKEN` frames on established connections once `min_rtt` and path capacity have stabilized, bounded by RFC 9959's short freshness window (enforced separately from the longer address-validation token lifetime, so an older token still validates the client address without triggering resume).
- Reuse `kuic`'s existing `TokenLog` single-use anti-replay check and client IP check (`IncomingToken::from_header`): a missing, expired, replayed, or different-IP token falls back cleanly to standard slow start.
- Implement RFC 9959's phases (Reconnaissance, Unvalidated, Validating, Normal, and Safe Retreat on loss, ECN CE, or RTT outside `[saved_rtt / 2, saved_rtt * 2]`) in `kongest` (`bbr3`/KBR and `cubic`) behind a `Controller` resume hook. Pace the Unvalidated jump strictly, cap `jump_cwnd` per RFC 9959 (for example `<= saved_cwnd / 2` and bounded by validated pipe capacity), and continue honoring anti-amplification limits before address validation completes.
- Verify on the seeded sim across bufferbloat links: reconnect onto the same path (reaching full bitrate without slow-start lag), reconnect onto a narrower path triggering Safe Retreat without persistent queue blowup, reconnect onto a higher-RTT path rejecting resume in Reconnaissance, replayed/expired token ignored, and interop against pinned `quic-interop` peers (including Chrome) confirming standard `NEW_TOKEN` return works out of the box.
- Measure under `just bench-kuic count` per `rs/kuic/AGENTS.md` confirming no regression on fresh connections without a resume token.

Public API: none (internal `kuic` and `kongest` server behavior, active wherever servers already issue `NEW_TOKEN`). Wire: none (RFC 9959 uses existing RFC 9000 `NEW_TOKEN` frames and Initial tokens).

## Related

- [A path that's back is used within an RTT](/quest/m3/quic-path-return.md) - recovery on a live connection rather than a reconnect
