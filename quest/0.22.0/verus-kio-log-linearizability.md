# [M] Prove committed-entry visibility in kio::log's Verus proof

## Goal

Extend `rs/kio/src/log.rs`'s Verus proof (`just rs verify` via `rs/kio/verify/`) beyond memory safety to prove committed-entry visibility and monotonicity: every index below the committed `end` that has not been evicted (at or above the logical `base` frontier) has its slot written (`filled` published before `end`, and `base` never advancing past an un-evicted entry), so a bug that stores `end` before `filled` or spuriously returns `Err(Evicted)` from `Read::get(index)` for a live committed entry fails `just rs verify`.

Non-goals: proving `crossbeam-epoch` internals, verifying the pure-safe `log/safe.rs` fallback, or changing `kio::log`'s public API or wire/memory layout.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` on core formal proofs):
- ✅ Close the safety-only gap documented in `rs/kio/verify/README.md` ("storing `end` before `filled`, which makes a reader report a committed entry `Evicted`, still passes") directly inside `rs/kio/src/log.rs`'s existing Verus proof (rejected: leaving `kio::log` safety-only).

Implementation guidance:

- Ensure `rs/kio/verify/Cargo.toml` keeps `feature = "unsafe"` enabled once [safe-model-storage-feature](/quest/0.22.x/safe-model-storage-feature.md) merges so Verus always verifies the lock-free log rather than the safe fallback.
- Strengthen the ghost ledger invariant (`Ledger` / `SegmentView` in `rs/kio/src/log.rs` and `rs/kio/src/log/specs.rs`) so it couples `view.end`, the logical `shared.base` eviction frontier (distinct from the `head` segment pointer, since `evict(2)` on a segment spanning `1..3` advances `base` to `2` while `head` still starts at `1`), and the committed segment chain's `filled` counts and `next` links:
  - Every committed index `index` in `[base, view.end)` maps to a reachable segment in the chain whose `filled` covers `index`'s slot (so `append` cannot advance `end` before publishing `filled` and linking any new segment).
  - Track the monotonic logical `base` atomic in the ledger (separately from `head`) and prove on `Read::get(index) -> Result<Option<&T>, Evicted>` (`rs/kio/src/log.rs:1569`) that returning `Err(Evicted)` implies `index < base` at the read's linearization point, and returning `Ok(None)` implies `index >= end` at the read's linearization point.
  - Preserve zero `assume`s and keep all `external_body` atomic wrappers strictly documented as `TRUSTED` in `rs/kio/src/log/atomic.rs`.
- Prove the strengthened spec has teeth by verifying on scratch mutants that:
  1. Storing `end` before `filled` fails `nix develop .#verus --command just rs verify`.
  2. Advancing eviction / reporting `Evicted` for a live committed index fails `just rs verify`.
- Update `rs/kio/verify/README.md` and the module doc comment in `rs/kio/src/log.rs` to replace the "safety-only" caveat with the exact strengthened guarantee and remaining trusted assumptions.

Public API: none. Wire: none.

## Related

- [Prove moq-net lock-free frame storage with Verus](/quest/0.22.0/verus-frame-storage.md) - sibling lock-free Verus proof
- [Feature-gate unsafe model storage behind default = ["unsafe"] and test both paths natively](/quest/0.22.x/safe-model-storage-feature.md) - gates lock-free `kio::log` behind `feature = "unsafe"` while keeping Verus proofs on default features
