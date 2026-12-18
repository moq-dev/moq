# [S] Fix moq-net canonical_charge macOS heap accounting mismatch

## Goal

Resolve the macOS heap-allocation discrepancy in `moq-net`'s `FrameContent` / `Segments` (`std::sync::Mutex` allocating ~64 B on the heap per lock on Apple platforms) so `moq-net::canonical_charge::chunked_canonical_charge_tracks_real_memory` passes accurately on both macOS and Linux.

Non-goals: loosening the 4 B tolerance in `rs/moq-net/tests/canonical_charge.rs` or disabling the test on macOS.

## Plan

Culprit: [moq-dev/moq#12252](https://github.com/moq-dev/moq/pull/12252) added `rs/moq-net/tests/canonical_charge.rs`, which fails deterministically on macOS (`aarch64-apple-darwin`) because `FrameContent.publication: std::sync::Mutex<Publication>` (`rs/moq-net/src/model/frame.rs:522`) and `FrameStorage::Segments`'s `std::sync::Mutex<Segments>` (`rs/moq-net/src/model/frame.rs:802-821`) each allocate ~64 B on the heap on Apple platforms (`whole`: 418 B charged vs 484 B real heap, delta ~66 B; `chunked`: 474 B charged vs 604 B real heap, delta ~130 B).

Steps:
- Inspect `FrameContent` and `FrameStorage::Segments` in `rs/moq-net/src/model/frame.rs`:
  - Prefer eliminating the hidden Apple heap allocation entirely (e.g. replacing `std::sync::Mutex` with `kio::Lock` if it fits `no-async`, poison/contention, and performance budgets), so macOS relays also save ~64–128 B/frame of heap overhead and `FrameBuf::CONTENT_HEAP` / `Segments::heap` remain exact without platform-specific constants.
  - If `std::sync::Mutex` must stay, account accurately for its real heap footprint on Apple platforms in `CONTENT_HEAP` and `Segments::heap`.
- Verify `cargo test --locked -p moq-net --features _fuzz --test canonical_charge -- --nocapture`, `just rs no-async`, and `just ci` pass on macOS (and remain exact on Linux).

Public API: none. Wire: none.

## Hosts

- macos - reproduces deterministically on Apple platforms (`aarch64-apple-darwin`)

## Closes

- [#12442](https://github.com/moq-dev/moq/issues/12442)
