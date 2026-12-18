# [M] Widen HashedConnectionIdGenerator nonce to 5 bytes with dual-validate shim

## Goal

A restarted `kuic` endpoint sharing a reset secret validates predecessor CIDs for stateless resets using an 8-byte CID (5-byte nonce + 3-byte signature) without practically reissuing predecessor CIDs at 100k+ clients, preserving zero-downtime rolling-restart interop across adjacent relay releases via a temporary dual-validate shim.

Non-goals: widening CIDs past 8 bytes, changing `RandomConnectionIdGenerator` sharded CID encoding, or changing public `ConnectionIdGenerator` traits.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12353](https://github.com/moq-dev/moq/issues/12353)): ✅ keep 8-byte CIDs (do not widen to 12 bytes) in `kuic`'s `HashedConnectionIdGenerator`, shifting from 3-byte nonce + 5-byte signature to 5-byte nonce (40 bits) + 3-byte signature (24 bits) with a temporary dual-validate rolling-upgrade shim (recognizing both old 3+5 and new 5+3 CIDs, clearly marked for deletion next bump per `AGENTS.md`) (rejected: widening to 12-byte CID, Close).

Today `HashedConnectionIdGenerator` (`rs/kuic/src/cid_generator.rs:290-291`) splits its 8-byte CID into `NONCE_LEN = 3` (24 bits, ~16.7M values) and `SIGNATURE_LEN = 5`. With a shared `listen.reset.secret`, a restarted relay reissues predecessor CIDs with probability roughly `(N * active_connection_id_limit) / 2^24`, already ~1 in 8 runs at 1,000 clients in `relay_reconnect_burst` ([moq-dev/moq#12285](https://github.com/moq-dev/moq/pull/12285)) and thousands of stalled clients at 100k+, causing those packets to hit a live connection in `Endpoint::handle`'s `index.find` instead of drawing a stateless reset (RFC 9000 §10.3.2 / QUIC-LB context).

Approach:
- Shift `HashedConnectionIdGenerator` (`rs/kuic/src/cid_generator.rs`) to `NONCE_LEN = 5` (40-bit nonce, ~1.1T space; collision probability negligible even at 100k+ clients) and `SIGNATURE_LEN = 3` (24-bit tag, ~1 in 16.7M false-positive rate against random non-QUIC UDP noise), updating `entropy_bits()` from 24 to 40.
- Keep `validate` recognizing both the new 5+3 format and the legacy 3+5 format during rolling upgrades across adjacent relay releases, clearly marking the 3+5 fallback shim for deletion on the next bump per `AGENTS.md` (and filing a follow-up issue to remove it after the next release).
- Evaluate whether a keyed PRF (such as SipHash-1-3 / SipHash-2-4, already in workspace deps via `siphasher`) is cheap enough to replace `FxHasher` for the 3-byte tag (hardening against offline tag forging while keeping the legacy 3+5 shim using `FxHasher`); measure instruction impact with `just bench-kuic count` per `rs/kuic/AGENTS.md` (since `HashedConnectionIdGenerator` is `EndpointConfig`'s default CID generator in `rs/kuic/src/config/endpoint.rs:189-190`).
- Record the carried fork change in `rs/kuic/README.md` (per `CONTRIBUTING.md`).
- Add unit tests pinning 40-bit `entropy_bits()`, 5+3 generation/validation, dual-validate acceptance of legacy 3+5 CIDs from the same key (and rejection of foreign keys/lengths), and re-verify `relay_reconnect_burst` sees zero idle-timeout stragglers.

Public API: none. Wire: 8-byte server CID internal layout changes from 3+5 to 5+3 with rolling-upgrade dual-validation compatibility shim (same 8-byte wire CID length).

## Hosts

- linux - `rs/kuic/AGENTS.md` requires `just bench-kuic count` under x86-64 Linux
- x86_64 - `just bench-kuic count` compares against x86-64 baselines

## Closes

- [#12353](https://github.com/moq-dev/moq/issues/12353)
