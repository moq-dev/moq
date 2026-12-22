# [L] Switch moq-net group frame storage off kio::log and deprecate kio::log

## Goal

Replace `kio::log::Writer<Entry>` / `kio::log::Reader<Entry>` in `rs/moq-net/src/model/group.rs` (and `prefetch.rs`, `pace.rs`) with the winning safe inline-frame-0 storage design selected by [the spike](/quest/0.22.x/replace-kio-log/spike.md), and mark `kio::log` `#[deprecated]` for deletion in `0.23`, eliminating per-group `kio::log` and `crossbeam_epoch` heap/flush overhead on `moq-net`'s hot path without regressing 16-worker fanout.

Non-goals: removing the public `kio::log` module from `kio` while `version.json` `phase = "additive"` (owned by [0.23](/quest/0.23/delete-kio-log.md)); changing wire formats or `moq-net` public APIs.

## Plan

Follows the measured verdict in [the spike](/quest/0.22.x/replace-kio-log/spike.md).

Steps:

1. Implement the winning safe storage in `rs/moq-net/src/model/group.rs` (updating `GroupState`, `prefetch.rs`, and `pace.rs` heap accounting constants/formulas to match the new inline + chunk/deque layout).
2. Verify all `moq-net` cache-pool accounting invariants, eviction/shedding tests, `warm` head tests, and `klaw` / Verus pool proofs remain green.
3. Mark `pub mod log` in `rs/kio/src/lib.rs` `#[deprecated(note = "...")]` (strictly additive so `just api-diff --deny` passes in `0.22.x`).
4. Update [SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) to remove its `kio::log` reference in favor of its own track-level ring design.
5. Re-run paired `swole` `session_group_open` (`alloc_count`, `instr:u`, wall) and 16-worker `chat`/`fanout`/`video` profiles and record the verified numbers in the PR `## Validation`.

Public API: additive deprecation of `kio::log` only; no `moq-net` API changes. Wire: none.

## Required

- [Spike: safe group frame storage vs kio::log](/quest/0.22.x/replace-kio-log/spike.md) - selects the winning safe storage variant and confirms no 16-worker fanout regression
