# [M] Collapse punctured live-track drops into a monotonic frontier

## Goal

Redesign `Drops` in `rs/moq-net/src/model/track/drops.rs` (and mirror in `js/net` if its drop store fragments identically) so contiguous proven-skipped spans punctured only by live stored groups collapse into a single monotonic frontier instead of fragmenting into `MAX_FINAL_RUNS = 1024` disjoint `RangeMap`/`RangeSet` islands, cutting sparse-timestamp skip churn to O(1) per group even when an external publisher closes timed groups without `finish_at`.

Non-goals: changing wire protocols (`SUBSCRIBE_SKIP` / `GROUP_END`) or public APIs; replacing `kio::log` (owned by [Replace kio::log](/quest/0.22.x/replace-kio-log/README.md)).

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan` following [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202)): ✅ fix `Drops` so punctured sparse-timestamp skips do not fragment into 1,024 disjoint runs in addition to deprecating end-less `group.finish()` (rejected: relying on `finish_at` callers alone while leaving external early-closing publishers on a 2x cycle cliff).

Root cause measured on `main` (`a3de133bf2`, pinned P-core 0, `GROUP_OPEN_THREADS=0`, 6,000 frames):

- Publishing on `Timescale::MICRO` without `finish_at(next_ts)` creates a disjoint skip `[t_i + 1, t_{i+1})` on every `append_group`, adding +104.7k instructions/group and ~2x extra cycles over dense timestamps (`per_sparse` 524.3k vs `per_dense` 419.6k vs `one` 212.8k instr/frame). Open PR [moq-dev/moq#12802](https://github.com/moq-dev/moq/pull/12802) trims part of the per-run bookkeeping (`Fresh::prune`, lazy `Drops::keys`, `Ledger`/`Delivered` allocs), leaving ~97k extra instructions/group from the 1,024-run fragmentation itself; coordinate with `#12802` if it is still open when this quest starts.
- Because live groups sit at `t_i` between consecutive skips, `Drops::map` and `Drops::gone` cannot coalesce adjacent skips; once `Drops::finals` hits `MAX_FINAL_RUNS = 1024`, every group churns `Drops::map`, `Drops::gone`, `Drops::born`, `Drops::fresh`, `Drops::changes`, `retired_skips`, `retired_fresh`, and `Ledger`'s maps, dropping IPC to ~0.5–0.7.

Design guidance:

- Invert the representation of proven contiguous empty space: instead of storing 1,024 tiny `[t_i + 1, t_{i+1})` islands punctured by live `slots`, track either:
  1. A coalesced proven-skip cover (or monotonic frontier `skipped_below` / merged skip span) that bridges across keys present in `slots` (with `slots` taking precedence over an underlying skip span on lookup), **or**
  2. Coalesced skip runs in `Drops` that merge across stored/evicted contiguous groups while preserving exact `Hole::Skip` vs `Hole::Drop` vs `Hole::Stale` semantics, `Fresh` Max Age protection, `Ledger` arrival/skip accounting, and `MAX_FINAL_RUNS` memory bounds.
- Keep `Drops::cover`, `dropped_cover`, `skipped_in`, `forget_drops`, `trim_drops`, `Cursor::probe`, and `Misses::judge` exact under out-of-order fills, stale drops, `max_age` expiry, and cache eviction.
- Check `js/net/src/track.ts` for the same punctured-run fragmentation and mirror the fix there if present.
- Verify with `dropped_cover_matches_a_walk_of_the_drops`, `model::track::test::`, `just test resume-model`, `just test accounting-model`, and paired before/after `swole` `session_group_open` (`live_groups=1024`, `timed=true`) plus a 1-hop sparse-timestamp loopback probe.

Public API: none. Wire: none.

## Related

- [Deprecate end-less group finish and write_frame across timed tracks](/quest/0.22.x/deprecate-group-finish.md) - eliminates inter-group `SUBSCRIBE_SKIP` frames for callers using `finish_at`
- [moq-dev/moq#12802](https://github.com/moq-dev/moq/pull/12802) - in-flight `Drops`/`Fresh`/`Ledger` fast-path PR (rebase/coordinate if still open)
- [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202) - motivating group-open CPU investigation
