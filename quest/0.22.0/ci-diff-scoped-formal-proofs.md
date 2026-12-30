# [M] Run diff-scoped Verus, Kani, and Agda formal proofs in just ci

## Goal

Run diff-scoped Verus (`just rs verify`), Kani (`just rs kani <crate>`), and Agda route-algebra (`just test route-proof`) formal proofs in `just ci` and the merge queue on Linux (cached by input digest in `quest.toml`), so any edit that breaks a proved invariant fails before landing rather than waiting for Nightly (Verus, Agda) or Weekly (Kani).

Non-goals: running formal proofs on non-Linux hosts (skip cleanly off Linux when `nix` / proof shells are unavailable, matching `send-depth`), removing the Nightly/Weekly full-matrix backstops, or rewriting existing proofs.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit):
- ✅ Wire diff-scoped Verus, Kani, and Agda proofs directly into `just ci` / merge queue with `quest.toml` task caching so proved invariants gate merges immediately (rejected: keeping formal proofs Nightly/Weekly-only).

### Scope and selection

1. **Per-crate Verus runner (`rs/manual.just`):**
   - Extend `just rs verify [crate]` to accept an optional crate name from `[kio, kongest, moq-net, moq-relay]` (matching `rs/kio/verify`, `rs/kongest/verify`, `rs/moq-net/verify-verus`, `rs/moq-relay/verify`), defaulting to all four when omitted.
   - Because each Verus verify package compiles its parent crate's entire `src/lib.rs` and workspace dependencies (`rs/kio/verify`, `rs/moq-net/verify-verus`, etc.), add a `strict` module in `sh/dispatch.d/` (cached via `quest.toml` on Linux) that triggers `nix develop .#verus --command just rs verify <crate>` whenever a diff touches that crate's full compilation closure: any file under that crate's `src/**`, `build.rs`, `Cargo.toml`, or `verify*/**`, the root `Cargo.toml`, any workspace path dependency in its `cargo metadata` closure (such as `kio`, `kixel-net`, `kongest`, `moq-net`), `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`, `flake.nix` (which defines the proof shell), `nix/verus.nix`, or `flake.lock` (when `rust-overlay` or `nixpkgs` moved; Verus itself is pinned in `nix/verus.nix`, not as a separate `flake.lock` input).
2. **Diff-scoped Kani (`rs/manual.just` + `.github/workflows/suite-kani.yml`):**
   - Add a `strict` module in `sh/dispatch.d/` (cached via `quest.toml` on Linux) selecting only the affected crate(s) from `[kongest, kuic, kuic-sock, moq-uring, moq-auth, moq-net, kixel-net]` from each crate's real `cargo metadata` dependency closure: all of that crate's `src/**`, `build.rs` (`rs/moq-uring/build.rs` sets `cfg(uring)`), `Cargo.toml`, `verify/**`, the root `Cargo.toml`, workspace path dependencies (such as `kio`, `kixel-net`, `kongest`), `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`, `flake.nix`, `nix/kani.nix`, or `flake.lock`, running `nix develop .#kani --command just rs kani <crate>`.
   - Keep each crate's Kani harness bounded to minutes (per `rs/manual.just`) so `queue-build.yml`'s 80-minute ceiling has ample headroom; note any harness that exceeds a few minutes and narrow or shard it rather than raising timeouts.
3. **Diff-scoped Agda route proof (`rs/kixel-net/verify/route-algebra/`):**
   - Add a `strict` module in `sh/dispatch.d/` (cached via `quest.toml`) running `just test route-proof` when `rs/kixel-net/verify/route-algebra/**`, `flake.nix`, `nix/route-proof.nix`, `rs/kixel-net/src/route/**`, or `flake.lock` (`nixpkgs`) changes.
4. **Dispatcher, cache, and verification:**
   - Register each proof crate's real dependency closure in `quest.toml` (mirroring `sh/quest-tasks.test.py`'s `cargo metadata` closure verification for bindings) and verify `python3 sh/quest-tasks.test.py`, `python3 sh/dispatch-query.test.py`, and `just gh test` pass.
   - Run negative checks (temporarily breaking one Verus postcondition, one unproved module or dependency edge in a Verus crate, one Kani assertion via a path dependency edit, and one Agda proof locally) confirming `just ci` selects and fails each proof module on a scoped diff, that a `flake.nix` diff selects all three, and that it skips all three on unrelated diffs (such as `doc/` or `js/`).

Public API: none. Wire: none.

## Related

- [Run diff-scoped Rattle Miri, minimal-feature checks, and nightly fuzz smoke](/quest/0.22.0/ci-rattle-miri-and-minimal-features.md) - sibling merge-gate verification tightening
- [Prove core implicit invariants and retire Rust TLA+ models](/quest/0.24/formal-invariants/README.md) - overarching formal verification epic

## Hosts

- linux - Verus, Kani, and Agda proof shells run on Linux
- x86_64
- aarch64
- nix
