# [S] Account for safe-storage allocations in chunked frame billing and tiny-frame trim

## Goal

Account for safe-storage heap allocations in `moq-net`'s chunked frame billing and `GroupState::trim` prefix selection so measured allocations and releases stay bounded across default (`unsafe`), safe (`--no-default-features`), and mixed `kio/unsafe` builds without double-billing shared payloads or the fixed first slot.

## Plan

Follow-up from review of [moq-dev/moq#11928](https://github.com/moq-dev/moq/pull/11928) (separate from the unread pin accounting fixed in that PR).
Decided 2026-12-15 (maintainer, `/quest-import`): ✅ cover both chunked-frame billing and `GroupState::trim` prefix selection in one quest gated on safe model storage.

- **Measure first**: measure actual heap allocations vs billed bytes on (1) many small canonical frames written in two chunks compared with whole-buffer writes, and (2) `GroupState::trim` prefix selection at safe `VecDeque` growth boundaries compared against memory actually recovered.
- **Chunked frame billing (`rs/moq-net/src/model/frame.rs`)**: in safe builds, `FrameBuf::append_suffix` uses `FrameStorage::Chain(Box<Mutex<Segments>>)` even for short frames written in chunks, and a canonical row can retain that allocation after sealing while `FrameContent::bill_content` and `add_charge` charge only inline content, published bytes, and payload growth. Account for the retained `Box<Mutex<Segments>>` and `sealed` `Vec<Bytes>` capacity (or avoid the 4-slot `Vec<Bytes>` overhead for single-segment safe frames via `reserve_exact(1)` or a single-segment state inside the box while billing the retained box) without double-billing shared payloads.
- **Trim prefix selection (`rs/moq-net/src/model/group.rs`, `rs/kio/src/log/safe.rs`)**: `GroupState::slots` includes both safe deque capacities and per-entry `Arc` allocations, whereas `GroupState::trim` credits a flat `size_of::<Entry>()` per frame, which can shed extra tiny frames as deques grow (and spare deque capacity stays allocated until a shrink). Replace the `size_of::<Entry>()` estimate with an additive `kio::log::Writer` post-eviction heap helper reflecting actual `Arc` frees and the `len <= capacity / 4` shrink threshold in safe builds (and whole-segment frees in `unsafe` builds), keeping the fixed first slot in fixed overhead (`CACHE_OVERHEAD`).
- **Verification**: exercise the native storage matrix across default (`unsafe`), safe (`--no-default-features`), and mixed `kio/unsafe` builds, confirming measured allocations and releases match billed accounting without double-billing shared payloads or the fixed first slot.

Public API: additive `kio::log::Writer` helper; no `moq-net` public API or wire change.

## Required

- [Feature-gate unsafe model storage behind default = ["unsafe"] and test both paths natively](/quest/0.22.x/safe-model-storage-feature.md)

## Closes

- [#12079](https://github.com/moq-dev/moq/issues/12079)
