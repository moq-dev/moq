# [L] Prove moq-net lock-free frame storage with Verus

## Goal

`moq-net`'s unsafe lock-free frame storage (`Segment`, `Filled`, `Segments::append`, and `FrameContent`'s Dekker `SeqCst` creator/attacher handoff in `rs/moq-net/src/model/frame.rs`, or `rs/moq-net/src/model/frame/segment.rs` once [safe-model-storage-feature](/quest/0.22.x/safe-model-storage-feature.md) merges) carries a Verus proof checked by `just rs verify` (`rs/moq-net/verify-verus/`), proving writer mutual exclusion, initialized-prefix read safety, and segment offset/capacity bounds without adding `vstd` to normal builds.

Non-goals: proving the pure-safe fallback backend in [safe-model-storage-feature](/quest/0.22.x/safe-model-storage-feature.md), proving `Bytes::from_owner` internals, or adding standalone `.tla` specs.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` on core formal proofs):
- ✅ Prove `moq-net`'s lock-free `Segment`/`Filled` and Dekker `SeqCst` publication protocol with Verus in `rs/moq-net/verify-verus/` (matching `rs/kio/src/log.rs`'s attribute-syntax pattern so plain builds compile zero Verus crates) rather than relying only on sampled Miri runs (rejected: skipping frame storage proofs).

Implementation guidance:

- Follow the attribute-syntax and ghost-erasure pattern already used in `rs/kio/src/log.rs` (`#[cfg_attr(verus_keep_ghost, verus_spec(...))]`, `verus!`, `proof!`, no `vstd` in `rs/moq-net/Cargo.toml`). Coordinate with [safe-model-storage-feature](/quest/0.22.x/safe-model-storage-feature.md) ([moq-dev/moq#11928](https://github.com/moq-dev/moq/pull/11928)): target `frame/segment.rs` + `frame.rs` if it has merged, else `frame.rs` directly, and ensure `rs/moq-net/verify-verus/Cargo.toml` enables `feature = "unsafe"` (so Verus compiles and proves the unsafe storage rather than silently compiling the pure-safe fallback).
- Prove three core properties (with zero `assume`s and every `external_body` wrapper marked `TRUSTED` with its exact boundary assumption):
  1. **Creator vs. attacher mutual exclusion (`attach`, `write_chunk`, `release`):** Model the Dekker `SeqCst` handshake (`writing` / `attached` + `publication` lock token) in a Verus atomic invariant so a lock-free `write_alone` / creator `release` can never overlap a locked publication or let `attach` observe a stale `creator_admitted` `AtomicBool` when updating `publication.producers`.
  2. **Initialized-prefix read safety (`Segment`, `Filled`, `store_written`, `share`):** Track the ghost initialized prefix of each `Segment` (`Box<[MaybeUninit<u8>]>`), proving every `Segment::write(offset, src)` is within `capacity` and disjoint from every published `Filled` slice, `store_written(new_written)` publishes with `Release` only after bytes `[..new_written]` are initialized, and `Filled::as_ref` never exposes uninitialized bytes (`len <= written <= capacity`).
  3. **Multi-segment boundary arithmetic (`Segments::append`, `Open::reserve`):** Prove `base`, `len`, `within`, `take`, doubling capacity clamping, and loop termination never overflow or write out of bounds for any `size: usize`, `offset <= size`, and `src.len() <= size - offset`.
- Verify each invariant has teeth by checking a scratch mutant fails `nix develop .#verus --command just rs verify` (e.g., publishing `written` before `Segment::write`, weakening `Release`, or omitting the `attached` recheck).
- Document trusted boundaries (`Box::new_uninit_slice`, `copy_nonoverlapping`, `Bytes::from_owner`, `Mutex` exclusion) in `rs/moq-net/verify-verus/README.md`, and keep `just rs verify` within Nightly's budget.

Public API: none. Wire: none.

## Related

- [Feature-gate unsafe model storage behind default = ["unsafe"] and test both paths natively](/quest/0.22.x/safe-model-storage-feature.md) - splits `frame/segment.rs` behind `feature = "unsafe"`
- [Prove committed-entry visibility in kio::log's Verus proof](/quest/0.22.0/verus-kio-log-linearizability.md) - sibling lock-free Verus proof in `kio`
