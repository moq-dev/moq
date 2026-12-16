# [L] Prove kuic wire parsers and range sets with Kani

## Goal

`kuic`'s hostile-input wire codecs (`rs/kuic/src/{varint,packet,frame,transport_parameters}.rs`, plus `rs/kuic/src/token.rs`'s post-decrypt payload helpers as defense in depth), `VarInt::from_u64_unchecked` call sites, and `ArrayRangeSet` / `RangeSet` (`rs/kuic/src/range_set/`) carry bounded `#[cfg(kani)]` proofs checked by Nightly via `just rs kani kuic`, proving panic-freedom, arithmetic overflow-freedom, encode/decode roundtrip consistency, and range-set equivalence to a finite bitset reference model.

Non-goals: proving `kuic` stream/loss/congestion state machines (owned by [quic-and-congestion](/quest/0.22.0/formal-invariants/quic-and-congestion.md) / [moq-dev/moq#11620](https://github.com/moq-dev/moq/pull/11620)), proving `rustls`/AEAD crypto primitives (owned upstream in `kixel-ai/rind`), or adding standalone `.tla` specs.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` on core formal proofs):
- ✅ Prove `kuic`'s hostile wire parsers and `range_set` implementations with Kani directly on the Rust code, running as its own Nightly matrix leg (`just rs kani kuic`) rather than adding EverParse/C FFI or leaving wire decoders to fuzzing alone (rejected: EverParse/Low\*; leaving `kuic` wire parsers out of Kani).

Implementation guidance:

- Add `#[cfg(kani)]` proof harnesses (relying on workspace-level `cfg(kani)` in root `Cargo.toml`'s `[workspace.lints.rust]` from [kani-matrix](/quest/0.22.0/ci/kani-matrix.md) so `rs/kuic/Cargo.toml` keeps `[lints] workspace = true`) covering:
  1. **VarInt & unchecked preconditions (`rs/kuic/src/varint.rs`, `rs/kuic/src/stream.rs`, `rs/kuic/src/connection/send_buffer.rs`, `rs/kuic/src/connection/mod.rs:5231`):** Every `u64 <= VarInt::MAX` roundtrips through `VarInt::encode` / `VarInt::decode` with exact byte length `VarInt::size`; every symbolic byte slice up to 8 bytes decodes without panicking or reading past EOF; every `VarInt::from_u64_unchecked` call site (including `CRYPTO` `frame.offset` at `rs/kuic/src/connection/mod.rs:5231`) satisfies `x <= VarInt::MAX`.
  2. **Packet headers, frames, transport parameters, and token payload helpers (`rs/kuic/src/{packet,frame,transport_parameters,token}.rs`):** Over every symbolic byte buffer up to a practical bound (matching `moq-net`'s Kani harness budget of minutes), packet header decode, frame decode (all QUIC + extension frame types including `RESET_STREAM_AT`, `ACK_FREQUENCY`, `DATAGRAM`, `ACK` ranges), and transport parameter decode never panic, overflow, or leave cursor advances out of bounds; structured roundtrip checks where deterministic encoding applies. For `rs/kuic/src/token.rs` (where `Token::decode` authenticates via `aead_key.open` first), prove the post-decrypt helpers (`decode_addr`, `decode_ip`, `decode_unix_secs`, and payload decode with a stub `HandshakeTokenKey`) as defense in depth rather than modeling AEAD.
  3. **Range sets (`rs/kuic/src/range_set/{array_range_set,btree_range_set}.rs`):** Prove across arbitrary bounded sequences of the real operations (`ArrayRangeSet`: `insert`, `insert_one`, `remove`, `contains`, `min`, `max`, `pop_min`; `RangeSet`: `insert`, `remove`, `contains`, `min`, `max`, `pop_min`, `overlapping`) over a small universe (plus boundary values near `0` and `u64::MAX`) that:
     - Both `ArrayRangeSet` and `RangeSet` preserve sorted, disjoint, non-adjacent, non-empty ranges and match an exact finite bitset reference model.
     - Explicitly verify or guard `insert_one(u64::MAX)` (`x..x + 1` in `array_range_set.rs:76`) and fix any reachable overflow/panic inline (or document/enforce the exact precondition if `u64::MAX` is unreachable).
- Wire `kuic` into `rs/justfile`'s `kani` recipe and `.github/workflows/suite-kani.yml`'s per-crate matrix, keeping total `just rs kani kuic` runtime comfortably within minutes (narrow bounds rather than raising timeouts).
- Verify each harness catches a scratch broken variant before trusting it.

Public API: none. Wire: none.

## Required

- [Split Nightly Kani into a per-crate matrix](/quest/0.22.0/ci/kani-matrix.md) - provides the per-crate matrix and `just rs kani <crate>` entry point

## Related

- [Prove implicit invariants in kuic and kongest, and retire ReceiveCredit.tla](/quest/0.22.0/formal-invariants/quic-and-congestion.md) - covers `kuic` stream/recovery/lease state machines and `kongest` arithmetic
- [Prove Linux cmsg bounds and termination in kuic-sock and moq-uring with Kani](/quest/0.22.0/kani-kuic-sock-cmsg.md) - sibling Kani proof on the UDP control-message boundary
