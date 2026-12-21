# [S] Spike: safe group frame storage vs kio::log

## Goal

A measured verdict comparing `kio::log` in `rs/moq-net/src/model/group.rs` against safe zero-`unsafe` alternatives with inline frame-0 storage across both single-frame group-open workloads (`session_group_open`) and 16-worker multi-frame fanout contention (`chat`, `fanout`, `video`), selecting the winning design for [implementation](/quest/0.22.x/replace-kio-log/replace.md) (or retiring the replacement if no safe design matches `kio::log` under high fanout).

Non-goals: merging prototype code directly; deleting `rs/kio/src/log.rs` (owned by [0.23](/quest/0.23/delete-kio-log.md)); changing wire formats or public APIs.

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan`): ✅ run a quick throwaway spike before replacing `kio::log` so we confirm the replacement is genuinely faster on group-open and does not regress 16-worker fanout contention (rejected: replacing `kio::log` directly without measuring fanout contention).

Prototype 2–3 throwaway variants in a throwaway worktree (all with zero `unsafe` and zero `crossbeam-epoch`):

1. **Inline frame-0 + `VecDeque<Entry>` inside `GroupState`** (behind `kio::Producer`'s existing `Mutex<GroupState>`, zero extra locks, zero heap allocs for 1-frame groups).
2. **Inline frame-0 + `RwLock<VecDeque<Entry>>`** (shared read lock across concurrent readers on multi-frame groups; inline slot avoids extra allocation for 1-frame groups).
3. **Inline frame-0 + immutable `Arc<[Entry]>` / small fixed chunk list** (readers clone an `Arc` or read under brief read lock; front eviction drops whole chunks with no `crossbeam-epoch`).

Measure paired before/after on a quiet host:

- `just bench <base> -- -p moq-net --features _fuzz --bench session` (`session_group_open`, both `frames_per_group=1` and `frames_per_group=64`, wall, `instr:u`, and `alloc_count`).
- `just bench-profile instructions` and `just bench-profile lock` on `chat`, `fanout`, and `video` at 1, 4, and 16 workers (`tokio-workers`).
- Check cache-pool heap accounting (`kio::log::Writer::<Entry>::HEAP` / `SEGMENT_HEAP` / `ENTRY_HEAP` constants in `rs/moq-net/src/model/group.rs` and `pace.rs`).

Outcome:

- Record the paired tables and chosen variant in [replace.md](/quest/0.22.x/replace-kio-log/replace.md), or retire the epic via `quest rm` (removing `replace.md`, [delete-kio-log.md](/quest/0.23/delete-kio-log.md), and the epic `README.md` together with any stale links) if no safe variant improves group-open without materially regressing 16-worker fanout.

Public API: none (spike). Wire: none.
