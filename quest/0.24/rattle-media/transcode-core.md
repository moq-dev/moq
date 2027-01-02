# [M] Rewrite moq-transcode ladder, demand pool, and pipeline core in native Rattle

## Goal

Replace the hand-written ~19.3k LOC Rust orchestration in `rs/moq-transcode` (`ladder`, `rung`, `active`, `warm`, `feed`, `decoded`, `catalog`, `pipeline`, `audio`, `thumbnail`) with a proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_transcode`), emitted via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), proving demand/active/warm lifecycle, cold bounded windowing, and teardown-without-leaks invariants directly in 64-bit Rattle MIR (subsuming the retired Rust-only `klaw` lifecycle quest) and deleting the superseded hand-written Rust state machines.

Non-goals: duplicating H.264/H.265/Opus/AAC codecs (owned by `moq-dev/kodecs` and `moq-video`/`moq-audio`); breaking `rs/moq-transcode` public APIs or catalog output.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ rewrite `rs/moq-transcode` in native Rattle with linear lifecycle permits/tickets proven in 64-bit MIR so transcode orchestration needs zero hand-written Rust and integrates directly into the native Rattle `moq-cli` binary (rejected: keeping `rs/moq-transcode` in Rust with only `klaw` tests).

### Steps

1. **Build and prove `rattle/moq_transcode`:**
   - Implement `#![never_panics]` `#![total]` single-owner Rattle state machines for ladder/rung selection, on-demand activation and idle teardown (`active`, `warm` pool), cold bounded backlog/window bounds (`0.24/transcode-cold-bounded-window.md`, `0.24/transcode-compressed-cold-backlog.md`), decoded-frame fanout scheduling, thumbnail cadence, and timing-only catalog generation.
   - Encode worker/encoder hold and teardown obligations with linear types so forgotten cleanup or stranded waiters fail to compile, proving bounded queues and leak-free teardown across cancel/close/reorder in 64-bit Rattle MIR, plus all lifecycle, retirement, and billing invariants carried over from `rs/moq-transcode/src/{rung,ladder,feed,active}.rs` (`active.rs:32-42`) with explicit reachability witnesses or negative controls:
     - `NoLeakedSessions`, `OpenGroupFinishesOnIdle` (going `unused` finishes the open live group cleanly rather than aborting mid-group), and `FetchCapRespected` (`MAX_CONCURRENT_FETCHES`).
     - `RetireDrainsInFlightFetches` (resize retirement drains accepted fetches without deadlocking, returns retryable `Cancel` to new fetches on a retained rung while draining so callers retry live/in-flight groups, drops the track at the group boundary, and answers `NotFound` once retired).
     - `PublishedFlagTruthful`, `EncodingEdgeConsistent`, `NoUnboundedRetiredHandles`, and `CountersNeverLost` (an accepted fetch that encodes after resize retirement restores/re-reports the same billing handle with `published = false` and retains its counters).
   - Upload MIR via `snek upload`.
2. **Cut `rs/moq-transcode` over and delete hand-written Rust:**
   - Add std-only zero-`build-dep` `rs/moq-transcode/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route `rs/moq-transcode` through `rattle/moq_transcode`, and delete the superseded Rust orchestration modules.
   - Document proven-vs-tested trust boundaries in `rs/moq-transcode/README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-transcode`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle transcode state machine and 64-bit MIR lifecycle proofs

## Related

- [Bound cold-start transcode backlog windows](/quest/0.24/transcode-cold-bounded-window.md) - backlog bounds preserved in `rattle/moq_transcode`

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
