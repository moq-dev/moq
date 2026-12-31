# [S] Share Linux UDP cmsg, GSO, and port-0 filtering between kuic-sock and moq-uring

## Goal

Eliminate the duplicated Linux UDP ancillary-data (`UDP_SEGMENT`, `UDP_GRO`, `IP_PKTINFO`/`IPV6_PKTINFO`, `IP_TOS`/`IPV6_TCLASS`, `SCM_TIMESTAMPNS`), `sockaddr` encode/decode, port-0 filtering, and GSO segment-size validation logic between `rs/kuic-sock/src/udp/{mod,unix,cmsg/unix}.rs` and `rs/moq-uring/src/udp.rs` (2,110 LOC), sharing one zero-allocation, Kani-proved implementation in `rs/kuic-sock` consumed by `rs/moq-uring`.

Non-goals: unifying the higher-level QUIC/WebTransport/QMux connection drivers (tracked in [quic-sansio-driver.md](/quest/0.23.x/quic-sansio-driver.md)); breaking `kuic-sock` or `moq-uring` public APIs (`just api-diff --deny`).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ consolidate duplicated Linux UDP cmsg/GSO/port-0 helpers into `rs/kuic-sock` and consume them from `rs/moq-uring` in `0.23.x` so transport fixes (single-segment GSO gating, port-0 dropping, `segment_size` validation) live in one place (rejected: keeping parallel implementations in `kuic-sock` and `moq-uring`).

### Steps

1. **Extract shared zero-alloc Linux UDP helpers in `rs/kuic-sock`:**
   - Expose clean, allocation-free helpers (internal/crate-shared or additive `kuic_sock::udp::cmsg` / `Transmit::effective_segment_size` API) for:
     - `effective_segment_size(len, segment_size)` validation (`segments > 1`, `1..=u16::MAX`, rejecting `0` and `> u16::MAX`).
     - `encode_control` (`UDP_SEGMENT`, `IP_PKTINFO`/`IPV6_PKTINFO`, `IP_TOS`/`IPV6_TCLASS`) into a caller-supplied stack/slot buffer.
     - `decode_addr` (rejecting source port `0`) and `RecvMeta::parse` (`UDP_GRO`, ECN, dst IP, `SCM_TIMESTAMPNS`).
2. **Switch `rs/moq-uring/src/udp.rs` to call `kuic-sock`'s shared helpers:**
   - Delete `moq-uring/src/udp.rs`'s duplicate `encode_control`, `decode_addr`, and cmsg parsing code while preserving `io_uring` SQE/CQE zero-copy buffer ownership and existing `moq-uring/src/udp/proof.rs` invariants.
3. **Verify:**
   - Keep existing `kuic-sock` and `moq-uring` Kani proofs (`just rs kani kuic-sock`, `just rs kani moq-uring`), `sock_cmsg`/`uring_cmsg` fuzz targets, Miri tests (`sh/rs/miri.sh`), and `just api-diff --deny` green.
   - Run `just rs fast kuic-sock`, `just rs fast moq-uring`, and `just check`.

Public API: none or strictly additive in `kuic-sock`. Wire: none.

## Related

- [Fix moq-uring handshake errors, single-segment GSO, port-0 drops, kuic-sock panics, and qmux parity](/quest/0.22.0/uring-and-kuic-sock-udp-fixes.md) - immediate bug fixes ahead of `0.23.0` that motivated this consolidation
- [Spike: unified sans-IO QUIC, HTTP/3 WebTransport, and QMux engine in kuic](/quest/0.23.x/quic-sansio-driver.md) - higher-level driver consolidation
