# [S] Prove kongest::bbr3::MaxFilter invariants with Verus

## Goal

Prove `kongest::bbr3::MaxFilter` preserves value ordering, round ordering, and window expiration across arbitrary monotonic round sequences in `rs/kongest/verify` under `just rs verify`. Non-goals: proving `rs/kongest/src/rate.rs` in Verus, adding `vstd` to normal `kongest` builds, or changing public APIs or wire formats.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12622](https://github.com/moq-dev/moq/issues/12622)): ✅ prove `MaxFilter` only, dropping `rate.rs` (which already has Kani on `Delivery` saturating-add counters and uses `kio::clock::Instant` + `f64` division ill-suited for Verus) (rejected: including `rate.rs` integer counters; deferring to closing review).

- Add a thin `rs/kongest/verify/src/lib.rs` wrapper (updating `rs/kongest/verify/Cargo.toml`'s `[lib]` path from `../src/pacer/bucket.rs` to `src/lib.rs`) referencing both `../../src/pacer/bucket.rs` and `../../src/bbr3/max_filter.rs` via `#[path = ...]` so both prove together under `just rs verify` without adding `vstd` to `rs/kongest/Cargo.toml`.
- Annotate `rs/kongest/src/bbr3/max_filter.rs` with attribute-syntax Verus specs (matching `rs/kongest/src/pacer/bucket.rs` so plain builds erase ghost code) and prove across arbitrary monotonic `current_round` sequences that `update_max` preserves:
  - Value ordering: `samples[0].value >= samples[1].value >= samples[2].value` (with `get_max()` returning `samples[0].value.unwrap_or(0)`).
  - Round ordering: `samples[0].round <= samples[1].round <= samples[2].round`.
  - Window expiration: `current_round - samples[0].round <= window` after any update.
- Verify with `nix develop .#verus --command just rs verify` (zero `assume`s, and confirm a scratch mutant breaking an invariant fails verification).

Public API: none. Wire: none.

## Closes

- [#12622](https://github.com/moq-dev/moq/issues/12622)

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/0.22.0/formal-invariants/README.md) - sibling core formal verification epic
