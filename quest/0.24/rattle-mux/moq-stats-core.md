# [S] Rewrite moq-stats counter aggregation and framing in native Rattle

## Goal

Replace the hand-written ~5.3k LOC Rust implementation in `rs/moq-stats` (`aggregate`, `epoch`, `produce`, `consume`) with a single proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_stats`), emitting `rs/moq-stats` via `snek`/`mir2rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`) with zero public API or wire regressions and preserving `produce_bench` throughput.

Non-goals: changing the `.stats` MoQ track JSON/epoch wire schema; breaking `rs/moq-stats` public Rust APIs; adding browser telemetry UI here.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ rewrite `rs/moq-stats` directly in native Rattle so telemetry aggregation and epoch windowing have zero hand-written Rust logic and can be shared natively with the Rattle `moq-relay` and `moq-cli` binaries (rejected: keeping `rs/moq-stats` in Rust because it is small).

### Steps

1. **Build and prove `rattle/moq_stats`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for counter delta/epoch windowing, bounded peer/broadcast aggregation maps (enforcing cardinality bounds in 64-bit MIR so hostile broadcast counts never cause unbounded memory growth), and stats snapshot/delta encode/decode.
   - Upload proven MIR via `snek upload`.
2. **Cut `rs/moq-stats` over and delete hand-written Rust:**
   - Add std-only zero-`build-dep` `rs/moq-stats/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route `rs/moq-stats/src/{aggregate,epoch,produce,consume}` through `rattle/moq_stats`, and delete the superseded Rust logic.
   - Update `nix/`, `sh/dispatch.d/`, `quest.toml`, and `rs/moq-stats/README.md` (proven-vs-tested trust boundary).
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-stats`, `produce_bench` before/after comparison, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle crate design and 64-bit MIR proofs

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
