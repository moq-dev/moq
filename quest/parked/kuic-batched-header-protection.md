# [M] Batch 1-RTT header protection across GSO TX trains and GRO RX bursts

## Goal

Batch 1-RTT QUIC header protection across GSO transmit trains and GRO receive bursts in `kuic` (up to 8 packets per call, matching MsQuic's `CxPlatHpComputeMask`) via upstream `rind::aead::quic::HeaderProtectionKey::mask_batch`, reducing per-packet header-protection CPU on AES-NI, VAES, and ARMv8 AES CPUs without changing wire output or breaking non-`rind` TLS providers.

Non-goals: multi-buffer payload AEAD (owned by [AF_XDP QUIC](/quest/parked/quic-af-xdp.md)), kernel bypass, or public `kuic` API changes.

## Plan

Decided 2026-12-13 (maintainer, `/quest-plan` from MsQuic research): ✅ cover both TX GSO trains and RX GRO bursts in a separate quest blocked on `/quest/0.24/relay-fast-path/quic-engine.md` and upstream [kixel-ai/rind#1938](https://github.com/kixel-ai/rind/issues/1938) (rejected: TX-only; folding into `quic-engine.md` and blocking it on `rind`).

Background: encrypting one 16-byte AES-ECB header-protection sample per packet stalls on serial AES round latency. Collecting up to 8 contiguous 16-byte samples across a GSO train (or GRO receive burst) and calling one multi-block `mask_batch` lets hardware AES pipelines process 4–8 independent blocks in parallel.

Implementation guidance:
0. **Profile first**: `rind` closed [kixel-ai/rind#1938](https://github.com/kixel-ai/rind/issues/1938) as premature, and 0.5.0 has no `mask_batch`. Once `quic-engine.md` lands, measure header protection's share of per-packet CPU. Ask `rind` for it again with that number only if batching would show a gain; otherwise delete this quest.
1. **TX GSO trains (`rs/kuic/src/connection/mod.rs`, `packet_builder.rs`)**: Inside `transmit_on` when emitting multiple 1-RTT short-header packets into one GSO buffer (header protection keys do not change across 1-RTT key updates per RFC 9001 section 6), defer applying header protection until a batch of up to 8 packets completes or the train flushes. Record each packet's `(header_offset, pn_len)` and 16-byte sample in small stack arrays (`[[u8; 16]; 8]`), invoke `mask_batch` once, and XOR the returned 5-byte masks onto each packet header.
2. **RX GRO bursts (`rs/moq-uring/src/quic/driver/endpoint.rs`, `rs/kuic/src/endpoint.rs`, `packet.rs`)**: Building on `quic-engine.md`'s borrowed `&mut [u8]` RX slices, preserve coalesced GRO bursts as a batch from the driver through `Endpoint::handle` into connection dispatch (rather than splitting each GRO segment before `Endpoint::handle`). Group same-connection 1-RTT short-header packets by 1-RTT space and DCID only (the key-phase bit is under header protection and HP keys never rotate on key updates), compute their HP masks in one `mask_batch` call (chunks of up to 8), and unmask headers before AEAD decryption. End batching at the HP-mask step so each packet's slice is still charged and released individually (preserving `quic-engine.md`'s invariant that a retained slice never pins an entire GRO batch). Keep single-datagram RX, long headers, unknown CIDs, and non-`rind` providers on the single-sample path.
3. **Verification**:
   - Differential test verifying byte-for-byte identical wire packets on TX and identical decoded headers/payloads on RX compared to single-packet masking across AES-128-GCM, AES-256-GCM, and ChaCha20-Poly1305, including key-phase transitions mid-batch and short/truncated datagrams.
   - Add 8-packet batched seal/open cases to `rs/kuic/benches/crypto.rs` and measure before/after with `just bench-kuic count` and `just bench-kuic compare --hardware` (plus `just bench-profile instructions` on `video`/`fanout`).
   - Run `just test interop --all`.

Public API: none. Wire: none.

## Required

- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/0.24/relay-fast-path/quic-engine.md) - replaces `dyn HeaderKey` with concrete `rind` 1-RTT keys and introduces borrowed `&mut [u8]` RX slices in `Endpoint::handle`

## Related

- [Opt-in Linux AF_XDP QUIC UMEM backend and multi-buffer VAES](/quest/parked/quic-af-xdp.md) - multi-buffer VAES payload AEAD follow-on
