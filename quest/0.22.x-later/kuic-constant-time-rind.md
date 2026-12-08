# [XS] Replace kuic's hand-rolled constant_time::eq with rind::constant_time::verify

## Goal

Replace `kuic`'s hand-rolled `constant_time::eq` loop in `rs/kuic/src/constant_time.rs` with `rind::constant_time::verify` so every constant-time secret comparison in `moq` runs `rind`'s constant-time assembly and DIT guard rather than compiler-fragile Rust, leaving assembly/crypto verification in `kixel-ai/rind` and protocol/Rust proofs in the existing `moq` and `kixel-ai/rust2` quests.

Non-goals: adding hand-written assembly or new Lean 4 proofs to `moq`, changing `ResetToken`'s public/wire behavior, or reopening the proof-tool choices settled in [formal-invariants](/quest/m3/formal-invariants/README.md) and [route-algebra-rust-proof](/quest/0.22.x-later/route-algebra-rust-proof.md).

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan` on assembly and Lean candidates):

- Goal: ✅ narrow `kuic` constant-time replacement only, leaving verified assembly/crypto in `kixel-ai/rind` (`quest/m3/verified/` and `quest/m4/verified/`) and Lean/formal proofs in existing quests ([formal-invariants](/quest/m3/formal-invariants/README.md), [route-algebra-rust-proof](/quest/0.22.x-later/route-algebra-rust-proof.md), [safe-path](/quest/m3/safe-path.md), [fuzz-e2ee-rtmp-js](/quest/m3/fuzz-e2ee-rtmp-js.md), and `kixel-ai/rust2`'s `quest/m2/lean-router.md`) (rejected: adding a new Lean 4 proof quest in `moq` now; reopening the `moq` proof-tool strategy; dropping the `kuic` cleanup).

Implementation steps:

1. In `rs/kuic/src/token.rs`, update `PartialEq for ResetToken` (`ResetToken::eq`) to call `rind::constant_time::verify(&self.0, &other.0).is_ok()` (matching `rs/moq-auth/src/serve.rs`, `rs/moq-tokio/src/mdns.rs`, `rs/moq-tokio/src/quic/driver/forward.rs`, and `rs/moq-relay/src/cluster.rs`; `rs/kuic/Cargo.toml` already depends on `rind` unconditionally).
2. Delete `rs/kuic/src/constant_time.rs` and remove `mod constant_time;` from `rs/kuic/src/lib.rs`.
3. Add a unit test in `rs/kuic/src/token.rs` verifying `ResetToken` equality on equal tokens and single-bit/single-byte mismatches (at start, middle, and end).
4. Record the carried change from `quinn-proto` in `rs/kuic/README.md` under `Carried changes` (per `rs/kuic/AGENTS.md` and `CONTRIBUTING.md`).
5. Validate with `just ci` and `nix develop --command just bench-kuic compare` (required by `rs/kuic/AGENTS.md` for any change under `rs/kuic/src/` that a connection or endpoint can run).

Public API: none. Wire: none.

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/m3/formal-invariants/README.md) - owns core Rust verification in `moq`
- [Mechanize sticky next-hop settling in Agda and prove route-algebra Rust equivalence with Kani](/quest/0.22.x-later/route-algebra-rust-proof.md) - owns route-algebra proof completion
- [Store Path without unsafe](/quest/m3/safe-path.md) - retires `rust2-lean`'s hand-written `Path` model for `moq-net`'s `Router`
