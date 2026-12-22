# [L] Audit build and CI cost

## Goal

The merge gate, tests, builds, and shipped artifacts each earn their cost, with regressions since the last baseline fixed or added as follow-ups (dependencies belong to [audit-deps](/quest/0.24/audit-deps.md), instruction size to audit-instructions, and scheduled, release-gate, and dispatched jobs plus cache hit rates and cold builds to audit-ci). Table every other workflow and job by unique signal, visibility, and runner minutes. Find the merge gate's slowest, flakiest, or low-signal steps and needless path triggers. Weigh per-test timing against bug-catching value. Measure the heaviest crates and packages cold and incremental plus edit-to-signal latency. Attribute artifact size growth by package. Compare like with like and vet measurements with `quest context perf`. Delete what doesn't earn its cost (noting measured cost), move slow checks post-merge, fix flakes at root cause, or add follow-ups for structural wins. Public API, feature, release-target, or build-vs-runtime trade-offs are maintainer decisions. Record baselines (commits, hosts, numbers) and rejected approaches in the next run's Plan. Run per [Recurring audits](/quest/README.md).

## Plan

Use the [2026-12-14 audit](https://github.com/moq-dev/moq/pull/11833)
for the job and artifact tables, sampling procedure and follow-ups. Local
measurements used [the audited tree](https://github.com/moq-dev/moq/commit/91d877f28302651dd8f5fe8e70ce0543fec87cd8)
on azure-arm (Linux aarch64, Rust 1.98.1, Bun 1.4.4), CPUs 0–15 for
timings. Keep runner time, test slot time, instructions and elapsed time
separate. Recheck feature sets, toolchains, host and cache state before
drawing trends. Runner and cache infrastructure belongs to
[CI cost and latency](/quest/0.22.0/ci/README.md).

### CI and tests

- For a matched UTC day, enumerate Actions runs and every job attempt,
  including skipped workflows in the inventory. Sum start-to-finish seconds
  only on assigned runners. Check visibility in `alert.yml`, Pages and job
  summaries. The 24 hours to Dec 14 at 11 UTC cost 3,358.95 runner-minutes
  outside schedules and dispatches (327.35 macOS). Main queue CI used
  72,426 s across 130 jobs, median 420 s and p90 1,241 s. Check took
  51,598 s and API diff 17,649 s. Runtime Cache used 65,125 s. Preserve
  publication and SHA pins when considering path filters.
- Check latest Nightly alongside audit-ci. Dec 13 used 2,385.6 minutes
  across 175 non-skipped jobs including failures, versus 3,054.0 across
  219 on Nov 23. The old 847.7-minute mutants suite retired on Nov 28.
  Compare the same jobs. Watch scarce macOS time, especially the CLI
  (2,271 s build and package on the sampled release). Preserve each Pages
  report's directory under `benchmark-pages` and shared default-feature FFI
  builds. Combining capture/play test builds with main or moving them to
  Nightly still needs the maintainer's call.
- Check `cold/rust-test/*` and `cold/js-test/*` history, last collected
  [in November](https://github.com/moq-dev/moq/pull/8760). Measure again
  through `quest gate` with the same CPUs and 16 nextest threads. Sum
  each result once. Dec 14 had 920.606 passing slot-seconds plus one
  60.007 s timeout in 67.941 s wall time. Net integration used 168.121 s,
  mux 139.179 s and net unit tests 130.920 s. JS took 19.15 s, net 19.07 s.
  Keep compressed-cache bounds, io_uring timeout/backlog, macro UI failures,
  GStreamer reconnects, CLI redundant-importer export and report mid-import,
  late-sink and stdin-EOF coverage.

### Build and shipping size

- Check cold and edit `crate/*/instructions` rows where available. Use
  `perf stat --no-scale`, shared mbx, a fresh target and warmed incremental
  edits. Dec 14 default-feature `cargo check --lib` took 5.611 s for net
  then 12.422 s for mux with shared dependencies. Five warm comment edits
  gave medians of 1.360 and 1.363 s. JS full build took 79.05 s (docs
  66.37 s). Median package build/check after edits was 1.068/0.275 s for
  net, 2.043/0.130 s for publish and 2.016/0.130 s for watch.
- Keep fat LTO (2026-11-02). Do not repeat [BTree key sharing](/.github/btree-build-audit.md),
  moving MP4 readers from slices to cursors or
  [generic transport session bodies](https://github.com/moq-dev/moq/pull/6176).
- Compare complete `nightly-size-history` artifacts. The latest on Dec 14
  was [Dec 8](https://github.com/moq-dev/moq/commit/f8ebcf0d21567e8afb744f8046141c1321668827).
  Brotli bytes for net, hang, watch, watch-ui and publish were 184,966,
  209,050, 235,284, 246,105 and 235,922. Linux x64 archives were
  13,299,535 bytes for relay, 22,530,992 for CLI and 17,329,886 for libmoq.
  FFI profiling text was 17.9 MiB (moq_net 4.9 MiB, std 3.8 MiB, rind 1.1 MiB).
  Attribute initial chunks with `sh/size/bundles.ts` and static metafile
  edges, and matched native profiles with `size -A` and
  `nm -S -C --defined-only`. Dec 14 arm64 relay profiling text was
  20,037,316 bytes, including 949,908 bytes of track symbols. Check track,
  resume and lite subscriptions first.
- Use `sh/size/report.py` against the last report at least 30 days old.
  Recompute both anchors from the actual history. The [first
  comparison](https://github.com/moq-dev/moq/pull/12859) (Dec 21 against
  Nov 21) lists all 44 flagged keys with their causes. At unchanged sizes the
  check goes green by Jan 20 only because the anchor moves, which accepts
  nothing.
  - **Owned here**, in x64 relay profiling text from Nov 21 to Dec 21. Read
    moq_net and kixel_net together, since
    [#11083](https://github.com/moq-dev/moq/pull/11083) extracted one from the
    other: 5,018 to 7,782 KiB (moq_net 6,758, kixel_net 1,024). kuic is 786 KiB
    where moq_quic was 523. std generics went from 3,891 to 5,120 KiB. By
    symbol, `model::track` grew 464 KB, `model::origin_impl` 326 KB,
    `lite::subscriber` 212 KB, std drop glue 373 KB and BTree code 544 KB.
    Reduce it, or bring the shortfall to the maintainer.
  - **Settled**: rind's 1.6 MB of per-CPU kernels
    ([accepted](https://github.com/moq-dev/moq/pull/10028)).
  - **Owned elsewhere**: the CLI's media I/O
    ([#12890](https://github.com/moq-dev/moq/issues/12890)), and js/net, which
    retires with [rust2-wasm](/quest/0.23/rust2-wasm/README.md). Compare its
    replacement against 763,343 raw and 209,515 Brotli bytes for net.

  For bundled JS compression, keep
  pako until [native decoding](/quest/parked/native-compression-adopt.md)
  satisfies the frame contract. Keep the
  [workspace minus test_data in the sdist](https://github.com/moq-dev/moq/pull/6867),
  and out of it the [unit-test files](https://github.com/moq-dev/moq/pull/12859).
  Measure codec, crypto and FFI throughput before considering `opt-level = "s"`.

Decided 2026-12-14 (afk, /quest-afk): preserve release coverage, features,
native crypto and size checks. Track the initial anchor separately from
the next audit. Keep the JS trim and earlier FFI failure in separate PRs.

Decided 2026-12-14 ([maintainer](https://github.com/moq-dev/moq/pull/11833#issuecomment-7714902447)): no growth waiver. Drop the standalone
`Misses::judge` rewrite because the duplicated code is too small to
explain the archive growth.

## Role

- advice

## Scheduled

- 2026-12-21 - one week after the 2026-12-14 audit

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run in the next cycle
