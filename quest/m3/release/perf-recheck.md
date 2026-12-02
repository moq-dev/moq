# [M] Re-run release performance baseline after m2

## Goal

`main` is measured fresh against `origin/release` once `m2` finishes, `.github/release-perf.md` is updated from the current cut candidate, and every regression (including the 2026-11-23 Nightly paired regressions) is fixed or explicitly accepted with the feature it pays for before 0.22 cuts.

## Plan

Decided 2026-11-25 (maintainer, /quest-run): ✅ keep (rejected: drop); ✅ it blocks the 0.22 cut (rejected: not a blocker).

Found by the 2026-11-23 pre-0.22 performance audit (`890ea4e531`):

- `.github/release-perf.md` was last updated 2026-11-17 (`8c9e13577c`), **479 commits** ago, before the late `m1`/`m2` routing, time-addressing, `Max Age`, and `NodeId` changes landed.
- Nightly [45242597151](https://github.com/moq-dev/moq/actions/runs/45242597151) (`b29b90be29` vs `628ff8199d`) reported **18 confirmed paired regressions** across 3 suites:
  - Relay session benchmarks (6 regressions, +12.0% to +23.3%): `relay_session_churn_sessions`, `relay_session_dash_projects`, `relay_session_delivery_watch` (lite-06 and lite-07), `relay_session_join_broadcasts`, `relay_session_join_relays`.
  - Rust shared bench targets (11 regressions, +12.3% to +28.5%): `annexb-export-frames`, `container-export-idle/{flv,mkv,ts}`, `container-export/flv`.
  - Rust supplemental benchmarks (1 regression).
- Nightly [45459585582](https://github.com/moq-dev/moq/actions/runs/45459585582) (`5d86f05321` vs `b29b90be29`) confirmed 5 more: 4 in the relay session benchmarks and 1 in the Rust shared bench targets.
  - Triaged 2026-11-25: the `relay_session_delivery_fetch_frames` and `fetch_range` regressions bisect to [moq-dev/moq#9422](https://github.com/moq-dev/moq/pull/9422) (+5 to 7% locally on one pinned core, no single hotspot, spread across its new accounting), and it costs `video-reorder/flat/64x256` about 4%, the rest of that +11.1% being noise. `relay_session_dash_projects` is noise (5.0 to 8.3 ms across past Nightlies). Decided 2026-11-25 (maintainer, /quest-plan): ✅ spike kio's waiter cost in [kio-waiter-spike](/quest/m3/kio-waiter-spike.md) (rejected: accept #9422's cost outright; a quest on #9422's accounting alone).

Once `m2` finishes, follow the Release baseline method in [Performance audit](/quest/m3/audit-perf.md):

```bash
BENCH_ARTIFACTS=<scratch> just bench-relay origin/release
bun bench/browser/micro.ts --bench frames --out <scratch>/frames.json base=<release> current=. aa=.
```

If the swole bench-harness conversion ([moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854)) has landed before this recheck, `swole` cannot directly pair-time Criterion targets on `origin/release` or pre-`#9854` commits, and `just bench` moves to Rust benches while relay workloads move to `just bench-relay`. Keep every release and Nightly Rust regression case above comparable across the switch by:

1. Running the relay workloads against `origin/release` with `BENCH_ARTIFACTS=<scratch> just bench-relay origin/release`.
2. Bridging the Rust micro-benchmarks (`relay_session_*`, `annexb-export-frames`, `container-export*`, and the supplemental target) across the harness switch using a baseline that actually contains each target:
   - For targets present on `origin/release`, pair `origin/release` against `#9854`'s pre-conversion parent under Criterion.
   - For flagged Nightly targets missing from `origin/release` (such as `relay_session_*` and `container-export-idle/*`), pair the original pre-regression Nightly baseline (`628ff8199d` / `b29b90be29`) against `#9854`'s pre-conversion parent under Criterion (same fixture and timing harness on both revisions).
   - Cross the conversion itself with instruction counts: `swole sim` counts both CodSpeed's Criterion targets and swole's own, so count the flagged targets on `#9854`'s pre-conversion parent and on its merge commit with the same swole release, then match each case by its format and dimensions (such as `container-export/flv` with the same tracks and frames), since `#9854` renames them and swole pairs only exact names. Record in `.github/release-perf.md` the cases that cannot be compared: those whose workload or measurement boundary changed in the conversion, and those the parent times with Criterion's `iter_custom` (such as `relay_session_delivery_watch` and `container-export-idle/*`), which CodSpeed skips, so `sim` has no parent count for them; the Criterion pairs above are their only cross-check.
   - Then pair `#9854`'s merge commit against the final cut candidate under `swole`.

Record `/proc/loadavg`, re-run every slower or larger case in alternating rounds with instruction counts (or heap profiles for RSS), fix accidental regressions, record accepted costs with the feature and PR each pays for in `.github/release-perf.md`, and confirm the Nightly paired regressions above are resolved or explained.

Public API: none. Wire: none.

## Required

- [Breaking release readiness](/quest/m2/README.md) - run on the final m2 candidate so the baseline does not go stale again before the cut
