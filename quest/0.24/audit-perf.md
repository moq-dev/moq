# [M] Performance audit

## Goal

Every benchmark that regressed since the previous run is explained, fixed, or
planned, and every hot or fan-out path without a benchmark gets one or a
follow-up. `main` ships no slower than `release`: every case where the cut
this run gates would be slower is fixed or accepted with the feature it pays
for.

## Plan

Recurs per [Recurring audits](/quest/README.md), keeping each run's results in
its own PR body and Check first rewritten for the next run. Fixes land in that
PR; only maintainer decisions (public API, scope) and changes too large to
review alongside become follow-ups.

Fan-out paths need a sweep over both axes, and JS perf is judged in a
browser. Benchmarks never gate the merge queue (decided 2026-10-20,
maintainer). Say which numbers come from stored history or CI artifacts and
which from fresh runs, and on which host; compare like-for-like on one host.

Previous run: [moq-dev/moq#12746](https://github.com/moq-dev/moq/pull/12746)
(baseline `main` at `e2d3444b40` against `origin/release` code
`7e4dd98109`), and the release comparison in
[release-perf.md](/.github/release-perf.md).

### History

- Stored wall-clock history (B2, read by the Benchmark site) stops at
  `19b68cf50a` (2026-12-13) until
  [moq-dev/moq#12749](https://github.com/moq-dev/moq/issues/12749) restores the
  Weekly upload; read any newer weekly paired comparison first.
- The Instructions workflow's `kixel-metrics` artifacts (30-day retention,
  `ubuntu-24.04`) are the regression signal. Counts compare only within one
  swole fingerprint (the simulated CPU changed between 2026-12-13 and
  2026-12-20) and one swole `PROTOCOL` (`0.1.3` until
  `5cbbd4d66f`, then `549d8cb`, then `0.2.0` from `695c1770c5`). Across either
  boundary, recount both sides fresh on one x86_64 host: in a worktree per
  side, `just rs instructions run --out <scratch>/metrics.json` (optionally
  `--benchmarks <file>`), diff `metrics.json`, and attribute with
  `swole inspect <bench> <base>`. The previous run's fresh counts matched the
  artifacts exactly at equal fingerprint and protocol.
- `bench-rust-test` series names churn between runs, so they cannot be read
  as history.

### Release baseline

The run's last step, once the rest of its milestone's selected work has merged
or been deferred (unrelated outside waits do not hold it), so `main` is close
to what the cut ships; the cycle cut rechecks these results on its candidate.
Pair it with the last cut, keeping the evidence outside the checkout, and
record `/proc/loadavg` around each run:

```bash
sh/rs/instructions.sh compare origin/release   # x86_64; Valgrind
BENCH_ARTIFACTS=<scratch> just bench-relay origin/release "quic ws"
bun bench/browser/micro.ts --bench frames --out <scratch>/frames.json base=<release> current=. aa=.
nix develop --command just bench-kuic compare --hardware --base origin/release  # on the quiet measurement host when the diff falls within rs/kuic/AGENTS.md's measurement scope
```

`<release>` is an export of `origin/release` with its own
`bun install --frozen-lockfile`. The relay comparison reports relay RSS
(`rss_bytes`) beside CPU, and the report gives both per workload; memory that
grows with connections shows only in `chat`. On a shared host three rounds
do not settle CPU: re-run every slower or larger case in at least six
alternating rounds and count instructions for any that holds, or take a heap
profile (`just bench-profile heap chat 1 tokio-workers origin/release`) for
memory. `main` carries features `release` lacks, so a flat per-operation cost
usually pays for one, while a cost that grows with `main`'s own sweep is
accidental. Fix accidental cost in this run, and record each accepted cost
with the feature and PR it pays for. A browser row inside the `aa` spread is
noise.

### Method

Count instructions rather than bisect wall-clock on shared hosts: swole sim
(`swole sim <base>`, `swole inspect <bench> <base>`) for swole benches, or
callgrind for anything else: build each commit from `git archive` with its
own `CARGO_TARGET_DIR`, `CARGO_PROFILE_BENCH_STRIP=none`, and
`CARGO_PROFILE_BENCH_DEBUG=line-tables-only`, wrap the timed routine in an
`#[inline(never)]` boundary, and run
`valgrind --tool=callgrind --toggle-collect='*<boundary>*' <bench> --test --exact <id>`.
A wall-time hold at equal instructions may be page faults; a bench that is
not CPU-bound, such as `relay_auth_refresh`, is not attributable this way.

### Accepted costs (2026-12-20)

Flat per-operation costs that the previous run accepted, with the feature
each pays for. Except where an entry names its own base, each is an
instruction rise across the 2026-12-13 to 2026-12-20 Instructions artifacts
(`e61199cc78` to `7e4dd98109`), recounted fresh. `main` against `release`
rose at most 5.9%. Recheck only if they grow with a sweep:

- `claims::token_moving` up to +5.9% and auth retirement +2 to 6% (against
  `release`):
  [moq-dev/moq#12701](https://github.com/moq-dev/moq/pull/12701)'s `auth::map::Map`
  (idle session auth heap -59%).
- Container exports +13 to 16% per export: ranked seek
  ([moq-dev/moq#12193](https://github.com/moq-dev/moq/pull/12193)).
- `stats::write::*_bytes` 30 to 90 instructions: excluded-prefix per-tier
  counting ([moq-dev/moq#12106](https://github.com/moq-dev/moq/pull/12106)).
- Bandwidth grants +20 to 41%: kio `WaiterList::register` releasing parked
  waiters ([moq-dev/moq#11789](https://github.com/moq-dev/moq/pull/11789)).
- moq-audio `bus_sources` +173%: the Sinc resampler
  ([moq-dev/moq#12502](https://github.com/moq-dev/moq/pull/12502)).
- `frame_recv` +7.7% instructions (+1.8% cycles): Verus frame storage
  ([moq-dev/moq#12616](https://github.com/moq-dev/moq/pull/12616)).
- kuic `group_churn` +10 to 13% and `send_priority` +7 to 8% instructions
  against `708a56dd79`: lease receive
  ([moq-dev/moq#10378](https://github.com/moq-dev/moq/pull/10378)) and
  per-path routing.

### Check first

- The kuic hardware comparison against `origin/release` the previous run left
  waiting for the quiet measurement host, if it is still unrun.
- `track_stamp_groups/append`'s per-group cost (a start-index insert and a
  second track lock per group), then the resume reader, which dominates a
  short Annex B export.
- The TS export's `Schedule::index` and `Schedule::admit` scan and sort every
  queued unit per PCR slot, so cost grows with track count (`ts_schedule`).
- `Lines::make_room` (`rs/moq-net/src/transport/open.rs`) rebuilds the
  session's preemption map on every poll of a waiting open, which a
  credit-starved viewer of K tracks re-polls per frame (O(K²));
  `session_delivery_credit` covers it. `follow_demand` refolds only changed
  readers now; measure before touching either.
- `Catalog::from_slice` parses and traverses catalog JSON four times.
- `js/hang`'s container `Consumer` visits every buffered group on each decoded
  frame, about a third of the CPU of a 60 s lookahead of one-frame audio
  groups (`js/watch/src/audio/replay.test.ts`); `rs/moq-mux`'s consumer exits
  early and does not share it.
- Unbenchmarked paths and per-frame copies:
  [moq-dev/moq#12753](https://github.com/moq-dev/moq/issues/12753) (fan-out
  sweeps over both axes, HLS request fan-out, WebRTC egress per viewer) and
  [moq-dev/moq#12754](https://github.com/moq-dev/moq/issues/12754) (LOC, FLV,
  H.265, AV1, TS passthrough, MKV export copies). Ingest benches are
  [moq-dev/moq#12711](https://github.com/moq-dev/moq/issues/12711), kuic
  congestion control under bufferbloat is
  [kuic CC sim](/quest/0.22.x/kuic-cc-sim/README.md), and `js/qmux`'s
  `TransformStream` and `Array.shift()` are
  [JS qmux perf](/quest/m4/js-qmux-perf.md).
- Settled, do not recheck: per-keyframe copies in `find_sps` /
  `find_sequence_header` (one per GoP); `moq-archive` `Object::encode`'s two
  copies (recording bitrate); TS passthrough's queue size (O(1) since
  2026-12); `frame.rs`'s reuse compare (debug-only); `js/signals` `useValue`
  (gone); the JS CMAF decoder's double copy (fixed 2026-12-20).

## Role

- advice

## Scheduled

- 2026-12-27 - one week after the previous run

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run in the next cycle
