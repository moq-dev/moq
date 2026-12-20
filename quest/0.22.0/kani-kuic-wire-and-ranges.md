# [L] Prove kuic wire parsers and range sets with Kani

## Goal

`kuic`'s hostile-input wire codecs (`rs/kuic/src/{varint,packet,frame,transport_parameters}.rs`, plus `rs/kuic/src/token.rs`'s post-decrypt payload helpers as defense in depth), `VarInt::from_u64_unchecked` call sites, and `ArrayRangeSet` / `RangeSet` (`rs/kuic/src/range_set/`) carry bounded `#[cfg(kani)]` proofs checked by Nightly via `just rs kani kuic`, proving panic-freedom, arithmetic overflow-freedom, encode/decode roundtrip consistency, and range-set equivalence to a finite bitset reference model.

Non-goals: proving `kuic` stream/loss/congestion state machines (owned by [moq-dev/moq#11620](https://github.com/moq-dev/moq/pull/11620)), proving `rustls`/AEAD crypto primitives (owned upstream in `kixel-ai/rind`), or adding standalone `.tla` specs.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` on core formal proofs):
- ✅ Prove `kuic`'s hostile wire parsers and `range_set` implementations with Kani directly on the Rust code, running as its own Nightly matrix leg (`just rs kani kuic`) rather than adding EverParse/C FFI or leaving wire decoders to fuzzing alone (rejected: EverParse/Low\*; leaving `kuic` wire parsers out of Kani).

The draft now checks the CRYPTO extent before queueing, shares allocation between stream opens and accepts, carries stream credit as a VarInt, and exercises the full token decoder with a plaintext key. The new production-storage, queue and decoder proofs still need a tractable Nightly run. Keep the original bounds and mutation coverage when splitting the proofs.

Remaining work after [the first bounded proofs](https://github.com/moq-dev/moq/pull/12596):

- Prove the caller-side bounds for every unchecked VarInt conversion. The stream ID and send-buffer proofs assume legal stream indices and offsets. Establish those assumptions from stream limits and flow-control credit. Track CRYPTO offsets from creation through queueing, splitting and retransmission to the conversion in `connection/mod.rs`. The debug assertion only checks executed paths.
- Exercise the full frame iterator with symbolic payloads across QUIC and extension frame families, including RESET_STREAM_AT, ACK_FREQUENCY, DATAGRAM, CRYPTO, CLOSE, multipath and ACK ranges. Current checks cover frame type decoding and the ACK and receive timestamp scanners and iterators.
- Prove `TransportParameters::read` over arbitrary bounded inputs on both sides, including multiple and duplicate parameters. Current coverage is limited to idle timeout and preferred address. Check deterministic round trips for frames, packet headers and parameters.
- Prove complete post-decryption payload decoding through `Token::decode` with a stub `HandshakeTokenKey`, including trailing bytes. Keep the address, IP and Unix time helper checks.
- Extend both range sets to arbitrary bounded operation sequences against an exact bitset near zero and the upper u64 boundary. Include insert, remove, contains, min, max and pop_min, plus ArrayRangeSet insert_one and RangeSet overlapping. Check sorted, disjoint, non-adjacent, non-empty runs after each operation. Expose the test-only extrema to Kani.
- The current ArrayRangeSet proof checks three symbolic insert/remove operations over three points with TinyVec's inline storage. The singleton check covers all u64 values separately. RangeSet checks one run with symbolic membership and overlap queries. Cover heap promotion, reuse and compaction on production storage without forcing unrelated Kani harnesses to use fixed capacity.
- Keep the existing nightly job within minutes. Verify each new harness catches a broken variant.

Public API and wire format stay unchanged.

## Related

- [Remaining proof coverage](https://github.com/moq-dev/moq/issues/12648)
- [Prove implicit invariants in kuic and kongest, and retire ReceiveCredit.tla](https://github.com/moq-dev/moq/pull/11620) - covers `kuic` stream/recovery/lease state machines and `kongest` arithmetic
- [Prove Linux cmsg bounds and termination in kuic-sock and moq-uring with Kani](https://github.com/moq-dev/moq/pull/12504) - sibling Kani proof on the UDP control-message boundary
