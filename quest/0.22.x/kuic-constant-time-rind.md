# [XS] Replace kuic's hand-rolled constant_time::eq with rind::constant_time::verify

## Goal

Replace `kuic`'s hand-rolled `constant_time::eq` loop (`rs/kuic/src/constant_time.rs`) and `unprotect_header`'s variable-time reset-token slice comparison (`rs/kuic/src/connection/packet_crypto.rs:33-34`) with `rind::constant_time::verify` so `kuic`'s `ResetToken` comparisons run `rind`'s constant-time assembly and DIT guard rather than compiler-fragile Rust or early-exit slice `==`, leaving assembly/crypto verification in `kixel-ai/rind` and protocol/Rust proofs in the existing `moq` and `kixel-ai/rust2` quests.

Non-goals: adding hand-written assembly or new Lean 4 proofs to `moq`, replacing `ResetTokenTable`'s `HashMap` lookup structure (`rs/kuic/src/endpoint.rs:2077`), changing `ResetToken`'s public/wire behavior, or reopening the proof-tool choices settled in [formal-invariants](/quest/0.22.0/formal-invariants/README.md) and [route-algebra-rust-proof](/quest/0.22.x/route-algebra-rust-proof.md).

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan` on assembly and Lean candidates):

- Goal: ✅ narrow `kuic` constant-time replacement only, leaving verified assembly/crypto in `kixel-ai/rind` (`quest/m3/verified/` and `quest/m4/verified/`) and Lean/formal proofs in existing quests ([formal-invariants](/quest/0.22.0/formal-invariants/README.md), [route-algebra-rust-proof](/quest/0.22.x/route-algebra-rust-proof.md), [fuzz-e2ee-rtmp-js](/quest/0.22.x/fuzz-e2ee-rtmp-js.md), and `kixel-ai/rust2`'s `quest/m2/lean-router.md`) (rejected: adding a new Lean 4 proof quest in `moq` now; reopening the `moq` proof-tool strategy; dropping the `kuic` cleanup).

Implementation steps:

1. Route both `kuic` reset-token comparison sites through `rind::constant_time::verify` (`rs/kuic/Cargo.toml` already depends on `rind` unconditionally, matching `rs/moq-auth/src/serve.rs`, `rs/moq-tokio/src/mdns.rs`, `rs/moq-tokio/src/quic/driver/forward.rs`, and `rs/moq-relay/src/cluster.rs`):
   - In `rs/kuic/src/token.rs:377-381`, update `PartialEq for ResetToken` (`ResetToken::eq`) to call `rind::constant_time::verify(&self.0, &other.0).is_ok()`.
   - In `rs/kuic/src/connection/packet_crypto.rs:33-34`, replace `stateless_reset_token.as_deref() == Some(&packet[packet.len() - RESET_TOKEN_SIZE..])` so `unprotect_header` compares via `rind::constant_time::verify` (or compares `ResetToken` values through `ResetToken::eq`) instead of ordinary slice `==`. Because `unprotect_header` runs on every received packet, explain every one-path row that rose in `just bench-kuic count`; if running `verify` on valid packets is what raised the per-packet rows, check whether the stateless-reset check can move to the header/decrypt failure path (RFC 9000 Section 10.3.1) rather than dropping constant-time comparison.
2. Delete `rs/kuic/src/constant_time.rs` and remove `mod constant_time;` from `rs/kuic/src/lib.rs`.
3. Record the carried change from `quinn-proto` in `rs/kuic/README.md` under `Carried changes` (per `rs/kuic/AGENTS.md` and `CONTRIBUTING.md`).
4. Validate with `just ci` (existing `server_stateless_reset`, `client_stateless_reset`, and `endpoint_paths` tests exercise `ResetToken` equality and `unprotect_header`) and `nix develop --command just bench-kuic count` (required by `rs/kuic/AGENTS.md` for any change under `rs/kuic/src/` that a connection or endpoint can run).

Public API: none. Wire: none.

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/0.22.0/formal-invariants/README.md) - owns core Rust verification in `moq`
- [Mechanize sticky next-hop settling in Agda and prove route-algebra Rust equivalence with Kani](/quest/0.22.x/route-algebra-rust-proof.md) - owns route-algebra proof completion
- [Fuzz moq-rtmp, moq-mux exporters, js/hang parsers, and model-check kodecs-srt](/quest/0.22.x/fuzz-e2ee-rtmp-js.md) - owns remaining parser and protocol fuzz coverage (`moq-e2ee` is scheduled for deletion in [delete-e2ee](/quest/0.23/delete-e2ee.md))
