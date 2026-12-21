# [M] Scheduled CI passes on main

## Goal

Every scheduled run of a suite [moq's release checks](/quest/0.22.0/ci/release-checks.md)
also run passes on `main`, so a red run, and the alert it raises, means a new
break instead of noise: Nightly's member jobs and the members
[its batches](/quest/0.22.0/ci/nightly-batch.md) call (TS, Instructions, Video).
This quest gates no release (it left m0 on 2026-12-03). Signal-only suites are
owned elsewhere: Interop's failures belong to
[interop green](/quest/0.22.0/interop-green/README.md), and Smoke, Cache, the
weekly tier (benches, TLA+, miri), and the GStreamer image and Smoke toolchain
updaters to the ci epic. Since 2026-12-01 no release reads a scheduled
run: every release candidate runs [moq's release checks](/quest/0.22.0/ci/release-checks.md)
itself, and those share most of their suites with Nightly. Nightly is the
backstop for what the PR gate skips on purpose (benches, examples, feature
shapes; see [moq-dev/moq#5531](https://github.com/moq-dev/moq/pull/5531)), and
it has failed every night since at least 2026-10-19, which let a bench and two
example breaks reach `main` unnoticed.

## Plan

Decided 2026-10-24 (maintainer), from a triage of run
[40090959108](https://github.com/moq-dev/moq/actions/runs/40090959108): one
child per distinct cause, each landing on its own. The PR gate keeps
skipping benches and examples; a green Nightly catches them within a day.

Decided 2026-10-27 (maintainer), from the coverage audit's triage of run
[40506938673](https://github.com/moq-dev/moq/actions/runs/40506938673): more
children for the causes nothing owned.

Decided 2026-12-03 (maintainer, [moq-dev/moq#10386](https://github.com/moq-dev/moq/pull/10386#issuecomment-7382273392)):
✅ moved from m0 to m3's ci epic, next to [release checks](/quest/0.22.0/ci/release-checks.md),
so m0 empties and 0.22.0 can be cut with the three unreproduced flakes
([moq-dev/moq#10467](https://github.com/moq-dev/moq/issues/10467),
[moq-dev/moq#10468](https://github.com/moq-dev/moq/issues/10468),
[moq-dev/moq#10469](https://github.com/moq-dev/moq/issues/10469)) still open
(rejected: keeping it in m0, holding the cut until every member passes). ✅ The
Linux moq.sh installer wait moved to [release checks](/quest/0.22.0/ci/release-checks.md),
whose [moq-dev/moq#10311](https://github.com/moq-dev/moq/pull/10311) restores the
installer dry run (rejected: keeping it here).

This README's own work, after the children:

- Confirm the latest executed result of each release-check member on `main`
  passes; a batch that skipped a member leaves its earlier result standing, and
  signal-only suites need not pass. Never dispatch Nightly. A
  triage counts a cancelled job as failed: a workload that overruns fails at
  its step's timeout, so a job cancelled at its own timeout hung outside it. Failures
  already owned elsewhere stay there: the
  macOS `receive_credit` timeout has no owner since its quest was deleted in
  [moq-dev/moq#6732](https://github.com/moq-dev/moq/pull/6732), so plan one under
  a test flakes epic if it recurs, and the paired bench
  threshold is calibrated in [Paired comparison](/bench/README.md#paired-comparison). The moq-net benchmark
  fixtures were repaired in [moq-dev/moq#7940](https://github.com/moq-dev/moq/pull/7940).
  The receive-windows benchmark's overcommitted cells, skipped since
  [moq-dev/moq#7838](https://github.com/moq-dev/moq/pull/7838), run again
  since [moq-dev/moq#10545](https://github.com/moq-dev/moq/pull/10545).
  The [December 5 run](https://github.com/moq-dev/moq/actions/runs/47539293240) already included that change.
  All eight failed jobs in the four groups under review passed again, across two runs.
  [December 6](https://github.com/moq-dev/moq/actions/runs/47670396955) passed Rust benchmark tests, Rust shared
  bench targets, OBS, OBS TSan, kuic and ngtcp2, and session_lite fuzzing.
  [December 7](https://github.com/moq-dev/moq/actions/runs/47910128023) passed Relay session benchmarks and Rust
  supplemental benchmarks. No scheduled run from December 6 through 13 passed all eight together.
  On [December 13](https://github.com/moq-dev/moq/actions/runs/49172158894), Rust benchmark tests
  (including `benchmark_receive_windows`) and all 33 fuzz jobs passed. Eight benchmark jobs and all five
  quic-interop peers failed. This check leaves their triage to this epic. OBS had
  [moved out of this repository](https://github.com/moq-dev/moq/pull/11347).
- Recheck the first scheduled results on `main` after
  [moq-dev/moq#10386](https://github.com/moq-dev/moq/pull/10386) merged:
  `platform / macOS`, `TS long recovery`, `features / Features (rs features test)`
  ([moq-dev/moq#10467](https://github.com/moq-dev/moq/issues/10467)), Gate's
  `test js` ([moq-dev/moq#10468](https://github.com/moq-dev/moq/issues/10468)) and
  `check py`, and `TS congested path`
  ([moq-dev/moq#10469](https://github.com/moq-dev/moq/issues/10469)).

Decided 2026-11-05 (maintainer, /quest-plan): catch the next moq-net bench
break in Nightly's measured coverage only. Do not add a test-mode bench run
to the PR gate; the full run costs about 17 minutes per PR.

Public API: none. Wire: none.

Decided 2026-11-09 (maintainer, /quest-complete), from the triage of runs
[42377867523](https://github.com/moq-dev/moq/actions/runs/42377867523) and
[42487375545](https://github.com/moq-dev/moq/actions/runs/42487375545): four
more children for the causes nothing owned. Dropped: one-night bench moves
near the paired threshold (re-check if one repeats), a one-off
`remote error: 52` in the browser bench smoke, and failures main or
[moq-dev/moq#8290](https://github.com/moq-dev/moq/pull/8290) already fixes.

Decided 2026-11-13 (maintainer, /quest-plan), from the triage of run
[43447849289](https://github.com/moq-dev/moq/actions/runs/43447849289): four
more children, all in m0. Owned elsewhere: the fuzz build
([moq-dev/moq#8657](https://github.com/moq-dev/moq/pull/8657)), the Python
audit ([moq-dev/moq#8648](https://github.com/moq-dev/moq/pull/8648)), the size
report's output ([moq-dev/moq#8654](https://github.com/moq-dev/moq/pull/8654)),
the firefox resume ([moq-dev/moq#8635](https://github.com/moq-dev/moq/pull/8635)),
and the chromium `av_lag` rows
([moq-dev/moq#8676](https://github.com/moq-dev/moq/pull/8676)).
After #8635 landed, run
[43601796176](https://github.com/moq-dev/moq/actions/runs/43601796176) still
failed the firefox resume, now on audio arriving late rather than trailing:
[moq-dev/moq#8799](https://github.com/moq-dev/moq/pull/8799) fixed that.

Decided 2026-11-17 (maintainer, /quest-plan), from the triage of runs
[43909101837](https://github.com/moq-dev/moq/actions/runs/43909101837) and
[44127032469](https://github.com/moq-dev/moq/actions/runs/44127032469): two
more children, the lite-07 route hang and the credential-established reconnect
signal. Fixed in PRs from the same triage: fuzz path
([moq-dev/moq#9015](https://github.com/moq-dev/moq/pull/9015)), cli-export
([moq-dev/moq#9017](https://github.com/moq-dev/moq/pull/9017)), audit ignores
([moq-dev/moq#9012](https://github.com/moq-dev/moq/pull/9012)), JS coverage
([moq-dev/moq#9013](https://github.com/moq-dev/moq/pull/9013)), Gate cost
([moq-dev/moq#9014](https://github.com/moq-dev/moq/pull/9014)), Tests (gate)
disk ([moq-dev/moq#9033](https://github.com/moq-dev/moq/pull/9033)), benches
([moq-dev/moq#9020](https://github.com/moq-dev/moq/pull/9020),
[moq-dev/moq#9021](https://github.com/moq-dev/moq/pull/9021),
[moq-dev/moq#9022](https://github.com/moq-dev/moq/pull/9022)), and mutants
([moq-dev/moq#9019](https://github.com/moq-dev/moq/pull/9019)).

Decided 2026-11-18 (maintainer, /quest-plan), from the triage of runs
[44127032469](https://github.com/moq-dev/moq/actions/runs/44127032469) and
[44342367698](https://github.com/moq-dev/moq/actions/runs/44342367698): four
more children (JS resume window, audio-quality p50 ceilings, publisher drop
cost, resume mutants). Owned elsewhere: the firefox player by
[moq-dev/moq#9141](https://github.com/moq-dev/moq/pull/9141), OBS by
[moq-dev/moq#9016](https://github.com/moq-dev/moq/pull/9016), and fixes in PRs
from the same triage: benches
([moq-dev/moq#9089](https://github.com/moq-dev/moq/pull/9089),
[moq-dev/moq#9090](https://github.com/moq-dev/moq/pull/9090),
[moq-dev/moq#9098](https://github.com/moq-dev/moq/pull/9098),
[moq-dev/moq#9099](https://github.com/moq-dev/moq/pull/9099)), features
([moq-dev/moq#9091](https://github.com/moq-dev/moq/pull/9091),
[moq-dev/moq#9092](https://github.com/moq-dev/moq/pull/9092)), quic-interop
([moq-dev/moq#9096](https://github.com/moq-dev/moq/pull/9096),
[moq-dev/moq#9097](https://github.com/moq-dev/moq/pull/9097)), fuzz
([moq-dev/moq#9105](https://github.com/moq-dev/moq/pull/9105),
[moq-dev/moq#9106](https://github.com/moq-dev/moq/pull/9106)), and route-sweep
([moq-dev/moq#9108](https://github.com/moq-dev/moq/pull/9108)). The JS audit's
picomatch advisory was withdrawn upstream.

Decided 2026-11-19 (maintainer, /quest-plan), from the triage of runs
[44562804083](https://github.com/moq-dev/moq/actions/runs/44562804083) and
[44342367698](https://github.com/moq-dev/moq/actions/runs/44342367698): seven
more children (push-to-talk native listener, drain exit, mesh replay
violations, shared-bench regressions, resume and node mutants, Miri's
boottime clock, the ingest fuzz bound). Owned elsewhere: quic-interop's
`handshakecorruption`
([moq-dev/moq#9097](https://github.com/moq-dev/moq/pull/9097)), the JS
benches ([moq-dev/moq#9099](https://github.com/moq-dev/moq/pull/9099)),
features ([moq-dev/moq#9091](https://github.com/moq-dev/moq/pull/9091),
[moq-dev/moq#9092](https://github.com/moq-dev/moq/pull/9092)), route-sweep's
empty filter ([moq-dev/moq#9200](https://github.com/moq-dev/moq/pull/9200)),
the Rust bench targets' step timeout
([moq-dev/moq#9199](https://github.com/moq-dev/moq/pull/9199)), browser Opus
`bursty` underruns
([moq-dev/moq#9191](https://github.com/moq-dev/moq/pull/9191)), and the
Firefox lite-07 `replacement` stall, noted in
[interop green](/quest/0.22.0/interop-green/README.md). Fixed on `main`: the JS
resume model ([moq-dev/moq#9115](https://github.com/moq-dev/moq/pull/9115))
and the relay session bench's base panic
([moq-dev/moq#9098](https://github.com/moq-dev/moq/pull/9098), clears once
the base moves past it). Dropped: the aac `step` `av_lag_ms_p50` of 5.1
against 5, a one-night move near the threshold, and the Kotlin wrapper's
Gradle plugin resolution failure, a one-off after two passing nights
(re-check either if it repeats).

Decided 2026-11-20 (maintainer, /quest-plan), from the triage of runs
[44562804083](https://github.com/moq-dev/moq/actions/runs/44562804083) and
[44767045952](https://github.com/moq-dev/moq/actions/runs/44767045952): two
more children (resume and relay route mutants, drill leak sensitivity), and
the Firefox `replacement` stall went to
[interop green](/quest/0.22.0/interop-green/README.md). Fixed on
`main`: the ingest fuzz bound
([moq-dev/moq#9216](https://github.com/moq-dev/moq/pull/9216)), Miri's
boottime clock ([moq-dev/moq#9212](https://github.com/moq-dev/moq/pull/9212)),
the earlier resume mutants
([moq-dev/moq#9217](https://github.com/moq-dev/moq/pull/9217)), and
push-to-talk ([moq-dev/moq#9214](https://github.com/moq-dev/moq/pull/9214)).
Owned by open PRs: the JS benches
([moq-dev/moq#9099](https://github.com/moq-dev/moq/pull/9099)), the Rust bench
timeout ([moq-dev/moq#9199](https://github.com/moq-dev/moq/pull/9199)), and the
container export slowdown from
[moq-dev/moq#9196](https://github.com/moq-dev/moq/pull/9196)
([moq-dev/moq#9235](https://github.com/moq-dev/moq/pull/9235)). Dropped as
one-offs: the Windows C and Cpp release builds' runner bash startup failure,
and the Benchmark site's artifact fetch (re-check either if it repeats).

The mesh replay's violations with no known entry on 2026-11-19 and 11-20
came from debug-built relays starved for CPU on the 4-core runner, and from
a strand counted again at every later event; both fixed in
[moq-dev/moq#9236](https://github.com/moq-dev/moq/pull/9236). Its `shown`
rows (a relay still showing a broadcast after its source ended) appeared only
in those starved runs and did not reproduce locally. A failed replay job now
uploads its relay and reader logs, so read those if `shown` recurs.

Accepted 2026-11-22, from run
[45035580806](https://github.com/moq-dev/moq/actions/runs/45035580806): the
lazy CMAF chunk of `js/watch` and `js/watch-ui` grew from 5,783 to 6,249 bytes
raw (2,491 to 2,627 gzip, 2,281 to 2,403 Brotli), all in
`js/hang/src/cmaf/decode.ts`. The cause is
[moq-dev/moq#9344](https://github.com/moq-dev/moq/pull/9344)'s esds parser, which
now skips the ES_Descriptor's optional fields and refuses truncated
descriptors, so AAC with those flags set gets its decoder config. The
thresholds are unchanged: the failed report became the next daily baseline,
and 6,249 is 8% over the 5,783 that will be the 30-day anchor, inside its 10%.

Triaged 2026-11-23 (maintainer away; agent recommendation, for review), from runs
[44767045952](https://github.com/moq-dev/moq/actions/runs/44767045952),
[44916717292](https://github.com/moq-dev/moq/actions/runs/44916717292), and
[45035580806](https://github.com/moq-dev/moq/actions/runs/45035580806): one more child,
the mesh replay's reader stranded after every link of its source's relay reopened
(11-21's `ring6-4`). The Firefox player's `replacement` failures went to
[interop green](/quest/0.22.0/interop-green/README.md). Fixed on `main` since: features
([moq-dev/moq#9428](https://github.com/moq-dev/moq/pull/9428)), route-sweep
([moq-dev/moq#9200](https://github.com/moq-dev/moq/pull/9200)), the 11-20 and 11-21 mutants
([moq-dev/moq#9294](https://github.com/moq-dev/moq/pull/9294),
[moq-dev/moq#9312](https://github.com/moq-dev/moq/pull/9312)), cli-export
([moq-dev/moq#9311](https://github.com/moq-dev/moq/pull/9311)), the Gate's moq-ffi dial
([moq-dev/moq#9431](https://github.com/moq-dev/moq/pull/9431)), the audit
([moq-dev/moq#9429](https://github.com/moq-dev/moq/pull/9429)), the benches
([moq-dev/moq#9099](https://github.com/moq-dev/moq/pull/9099),
[moq-dev/moq#9235](https://github.com/moq-dev/moq/pull/9235),
[moq-dev/moq#9251](https://github.com/moq-dev/moq/pull/9251),
[moq-dev/moq#9305](https://github.com/moq-dev/moq/pull/9305),
[moq-dev/moq#9310](https://github.com/moq-dev/moq/pull/9310),
[moq-dev/moq#9433](https://github.com/moq-dev/moq/pull/9433),
[moq-dev/moq#9434](https://github.com/moq-dev/moq/pull/9434)), drain
([moq-dev/moq#9213](https://github.com/moq-dev/moq/pull/9213)), drill sensitivity
([moq-dev/moq#9292](https://github.com/moq-dev/moq/pull/9292)), and the 11-20 mesh replay
([moq-dev/moq#9236](https://github.com/moq-dev/moq/pull/9236)). Owned by open PRs or
quests: the 11-22 resume mutants
([moq-dev/moq#9393](https://github.com/moq-dev/moq/pull/9393),
[moq-dev/moq#9750](https://github.com/moq-dev/moq/pull/9750)), quic-interop's
lossy handshake cells ([moq-dev/moq#9445](https://github.com/moq-dev/moq/pull/9445),
[moq-dev/moq#9447](https://github.com/moq-dev/moq/pull/9447),
[moq-dev/moq#9453](https://github.com/moq-dev/moq/pull/9453)), the TLA+ failover model's
deadlock ([moq-dev/moq#9430](https://github.com/moq-dev/moq/pull/9430)), and quic-sim's
live-edge budget ([moq-dev/moq#9439](https://github.com/moq-dev/moq/pull/9439)). Infra:
the Benchmark site's artifact listing missed the `github-pages` artifact uploaded a second
before (11-20 and 11-22, so no longer a one-off; re-check if it fails a third night), and
the 11-20 Windows C and Cpp release builds failed on Chocolatey not finding `nasm` 3.2.0,
not a runner bash startup failure as recorded above.

Accepted the same day: `routes/lagging` doubled on 11-20 (`100c_1l` +92%, `100c_100l`
+89%), from [moq-dev/moq#9179](https://github.com/moq-dev/moq/pull/9179). Measured locally
in alternating pairs: 2.62 µs at its parent, 4.82 µs with it, and 4.8 to 4.9 µs on every
later commit. Its rule that a request follows a claim only through a neighbour whose copy
holds it makes the lagging stream's older batch a real change, which marks the claim dirty
so the relay works its ways out again, a constant cost per step. The bench's comment now
says so. Nightly compares against a base that already carries the cost, so it will not
flag it again.

Triaged 2026-11-25 (pre-0.22 recurring audits), from run
[45242597151](https://github.com/moq-dev/moq/actions/runs/45242597151) (`b29b90be29`):
`Tests (test resume-model)` at seed `1465722607` was fixed by
[moq-dev/moq#9509](https://github.com/moq-dev/moq/pull/9509); `Nightly (JS coverage)`'s
`widened_max_age.test.ts` failure is
[moq-dev/moq#9607](https://github.com/moq-dev/moq/pull/9607); and
`Shipping sizes`' +10% `moq_ffi.dll.lib` is the Windows import library growing with the
exports [moq-dev/moq#9359](https://github.com/moq-dev/moq/pull/9359) added, while every
shipped library stayed under the 5% bound. Already owned: `Tests (rs quic-sim)`'s
`many_groups_carry_bulk_transfers_losslessly` by
[moq-dev/moq#9439](https://github.com/moq-dev/moq/pull/9439), and the paired benchmark
regressions by [moq-dev/moq#10768](https://github.com/moq-dev/moq/issues/10768).

Triaged 2026-11-26 (maintainer, /quest-plan), from Nightly runs
[45667362304](https://github.com/moq-dev/moq/actions/runs/45667362304) (`420b8dcb0d`) and
[45867457463](https://github.com/moq-dev/moq/actions/runs/45867457463) (`4fba5df73f`),
scheduled Interop [45873739689](https://github.com/moq-dev/moq/actions/runs/45873739689), and
TS [45872586504](https://github.com/moq-dev/moq/actions/runs/45872586504). New children: the
JS resume model's failed final group, the route sweep's job split, the bursty audio rows, and
the 11-26 paired regressions; two Interop children went to
[interop green](/quest/0.22.0/interop-green/README.md), and the Pages deploy to
[CI](/quest/0.22.0/ci/README.md). The macOS moq-cli tarball's crc-fast link failure is fixed by
[moq-dev/moq#9728](https://github.com/moq-dev/moq/pull/9728). Fixed on `main` since: the track
bench ([moq-dev/moq#9635](https://github.com/moq-dev/moq/pull/9635); 11-26 failed only on its
base), `widened_max_age` ([moq-dev/moq#9607](https://github.com/moq-dev/moq/pull/9607)),
cli-export ([moq-dev/moq#9662](https://github.com/moq-dev/moq/pull/9662)), and the TS
congested path ([moq-dev/moq#9621](https://github.com/moq-dev/moq/pull/9621)). Owned by open
PRs: Windows' CRLF crate names ([moq-dev/moq#9545](https://github.com/moq-dev/moq/pull/9545))
and quic-interop's lossy handshakes ([moq-dev/moq#9445](https://github.com/moq-dev/moq/pull/9445),
[moq-dev/moq#9447](https://github.com/moq-dev/moq/pull/9447),
[moq-dev/moq#9453](https://github.com/moq-dev/moq/pull/9453)); the 11-26 mutants went to
[moq-dev/moq#9750](https://github.com/moq-dev/moq/pull/9750). Dropped as one-night
failures (re-check if one repeats): `benchmark_receive_windows`' `group timed out` on a
non-skipped cell, the Firefox player's `after resume` tone at 65/75 samples, Interop's
Chromium `volume 0.25` at 27/31 samples, Interop's `finish go -> *` gst reader on 11-25, and
the supplemental benchmarks' 55-minute step timeout on 11-25 (28 minutes compiling).

Bisected 2026-11-27 (maintainer away; agent recommendation, for review), the paired
regressions Nightly [45867457463](https://github.com/moq-dev/moq/actions/runs/45867457463)
confirmed, still on `main` at `83e10f008a`. Counted in user instructions per iteration on one
pinned core, since wall time on the shared host varied by up to 30% between runs:

- `moq-audio/capture` `capture_fanout/*`: from
  [moq-dev/moq#9675](https://github.com/moq-dev/moq/pull/9675). Once kio left the workspace,
  `cargo hakari` unified its test-only `sim` and `manual` features into the workspace-hack,
  so every bench and test build compiled kio's per-poll accounting: 13 more instructions per
  read, +3.9% to +9.7% per cell. Release builds never carried it. [moq-dev/moq#9747](https://github.com/moq-dev/moq/pull/9747) excludes kio from the
  workspace-hack (`.config/hakari.toml`), which restores every cell's count to the base's.
- `moq-net/session` `session_delivery_group_cost_cpu/moq-lite-07-wip/.../publishers=16/.../viewers=1`:
  from [moq-dev/moq#9529](https://github.com/moq-dev/moq/pull/9529), not #9686 (about 1,000
  instructions). It cost every version 6 allocations and about 11,000 instructions (+2.3%)
  per viewer-group: 487,300 at the base, 500,200 on `main`. [moq-dev/moq#9747](https://github.com/moq-dev/moq/pull/9747) removes the
  allocations (a `Vec` per arrival walk, and a group consumed only to judge it stale),
  leaving 498,500. Accepted: the remaining 2.3% pays for serving held groups in Group
  Order, where a newest-first read judges the oldest group it holds before handing out a
  newer one. Fastest-of-six cycles agree: +2.4% on `main`, +1.4% with #9747, not +11%.

Triaged 2026-11-27 (maintainer, /quest-plan). No scheduled run had finished since 11-26's
[45867457463](https://github.com/moq-dev/moq/actions/runs/45867457463), and the 11 dispatched
runs since are the automated bisect of its paired regressions, at commits from before the 11-27
fixes, so the triage read them only for failures that predate no fix. New children: the Firefox
player's lifecycle steps, which failed 6 of 15 runs at a different step almost every time
([interop green](/quest/0.22.0/interop-green/README.md); every failure predates
[moq-dev/moq#9561](https://github.com/moq-dev/moq/pull/9561)'s 100 ms audio groups, so
[moq-dev/moq#9809](https://github.com/moq-dev/moq/pull/9809) deleted it), and the MediaCodec
keyframe test (fixed by [moq-dev/moq#9814](https://github.com/moq-dev/moq/pull/9814)). Fixed by
[moq-dev/moq#9785](https://github.com/moq-dev/moq/pull/9785): `Features (rs features)`'s
`concurrent_ephemeral_groups_all_bind`, where an ephemeral group failed with `Overlap` on a port
another address's group had locked. Fixed on `main` since: the resume model's seed `478520378`
(passes at `f7a41c3ea5`), moq-ffi's `server_client_run_end_draft22`
([moq-dev/moq#9722](https://github.com/moq-dev/moq/pull/9722)), and the benches, cli-export, and
route-sweep, which failed only at commits before
[moq-dev/moq#9747](https://github.com/moq-dev/moq/pull/9747),
[moq-dev/moq#9662](https://github.com/moq-dev/moq/pull/9662), and
[moq-dev/moq#9751](https://github.com/moq-dev/moq/pull/9751). Owned by open PRs: Audio quality
([moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783)), mutants
([moq-dev/moq#9750](https://github.com/moq-dev/moq/pull/9750),
[moq-dev/moq#9623](https://github.com/moq-dev/moq/pull/9623)), Windows
([moq-dev/moq#9545](https://github.com/moq-dev/moq/pull/9545)), and quic-interop
([moq-dev/moq#9445](https://github.com/moq-dev/moq/pull/9445),
[moq-dev/moq#9447](https://github.com/moq-dev/moq/pull/9447),
[moq-dev/moq#9453](https://github.com/moq-dev/moq/pull/9453)). Scheduled run
[46038678705](https://github.com/moq-dev/moq/actions/runs/46038678705) (`f7a41c3ea5`), the first
with those fixes, goes to the next triage.

Triaged 2026-11-28 (maintainer, /quest-plan), from Nightly
[46038678705](https://github.com/moq-dev/moq/actions/runs/46038678705) (`f7a41c3ea5`), scheduled TS
[46044376056](https://github.com/moq-dev/moq/actions/runs/46044376056) and Interop
[46045301725](https://github.com/moq-dev/moq/actions/runs/46045301725) and
[46166329015](https://github.com/moq-dev/moq/actions/runs/46166329015), and Cache's
`Warm (macos-latest)` since `f101d7908e`. Fixed in PRs from this triage: the lite-07 fetch cells
of the Rust and relay session benches and the JS `publisher-update` hang, both from
[moq-dev/moq#9687](https://github.com/moq-dev/moq/pull/9687)
([moq-dev/moq#9855](https://github.com/moq-dev/moq/pull/9855)); `TS long recovery`'s fault model,
from [moq-dev/moq#9561](https://github.com/moq-dev/moq/pull/9561)'s 100 ms audio groups
([moq-dev/moq#9856](https://github.com/moq-dev/moq/pull/9856)); the macOS dev shell, whose
nixpkgs from the quest v0.31.0 bump fails Darwin swift-collections and no binary cache carries a
Darwin `swift-format` at it or at nixpkgs-unstable's head
([moq-dev/moq#9857](https://github.com/moq-dev/moq/pull/9857)); Interop's open-GOP fixture,
from [moq-dev/moq#9794](https://github.com/moq-dev/moq/pull/9794)
([moq-dev/moq#9858](https://github.com/moq-dev/moq/pull/9858)); and the three easy surviving
`resume.rs` mutants ([moq-dev/moq#9861](https://github.com/moq-dev/moq/pull/9861)). The remaining
16 `resume.rs` back-cut mutants went away with `cargo-mutants`, which the maintainer retired from
Nightly on 2026-11-28. Owned by open
PRs or quests: Windows' CRLF crate names
([moq-dev/moq#9545](https://github.com/moq-dev/moq/pull/9545), a draft since 11-24),
quic-interop's kuic client against quic-go `handshakeloss`, a runner miscount
([moq-dev/moq#9445](https://github.com/moq-dev/moq/pull/9445), which now conflicts with `main`),
and Chromium lite-06 stream credit
([moq-dev/moq#9864](https://github.com/moq-dev/moq/pull/9864) fixes it). Dropped as
one-night failures (re-check if one repeats): `moq-relay/http_auth`'s paired
`relay_http_admission` +10 to 15% (each night flags a different unrelated bench at that size),
the TS congested path (passed on 11-28), and `relay_fill_javascript`'s lite-07
`below the start` (passed 10 of 10 locally at `f7684041f5`).

Accepted the same day: `Shipping sizes`' `js/hang` grew 5.4% raw (678,554 to 715,316 bytes;
brotli 183,890 to 193,538) over the 5% day-over-day bound, two days of growth since the 11-26
job skipped. About 29.5 KB is `@moq/net` (`track`, the lite subscriber and publisher, `resume`)
and 7.4 KB is `@moq/hang` (`health.js`, `util/aac.js`, the `cts` and `raw` containers), with no
single culprit; the failed report is the next baseline. The trend (`js/hang` +20% since 11-18)
went to the [December cost audit](https://github.com/moq-dev/moq/pull/11833).
Today's run [46162157084](https://github.com/moq-dev/moq/actions/runs/46162157084) goes to the
next triage; it already shows `kuic/wire` `wire_decode/padded/packets_64` +11.4% and a
browser benchmark smoke `#writeFrame` error.

Triaged 2026-11-29 (maintainer, /quest-plan), from Nightly
[46162157084](https://github.com/moq-dev/moq/actions/runs/46162157084) (`f101d7908e`) and
[46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323) (`3be969a376`, read while it
was still running), scheduled TS [46165717865](https://github.com/moq-dev/moq/actions/runs/46165717865),
Interop [46166329015](https://github.com/moq-dev/moq/actions/runs/46166329015), Smoke
[46285975818](https://github.com/moq-dev/moq/actions/runs/46285975818), and Cache's pushes on
11-28 and 11-29.

Fixed in [moq-dev/moq#9951](https://github.com/moq-dev/moq/pull/9951):
- the session fuzzers' bystander check, which assumed publish order where `recv_group` hands out a backlog newest first, exposed by [moq-dev/moq#9770](https://github.com/moq-dev/moq/pull/9770)
- the JS `drift` bench's decreasing timestamps ([moq-dev/moq#9794](https://github.com/moq-dev/moq/pull/9794))
- `publisher-update`'s 8192-range edit, one byte over a message since [moq-dev/moq#9719](https://github.com/moq-dev/moq/pull/9719)
- the session bench's lite-06 fetch cells and the resume model's timestamps, both from [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848)
- miri's timeout on [moq-dev/moq#9800](https://github.com/moq-dev/moq/pull/9800)'s exhaustive path tests
- RUSTSEC-2026-0620 (curve25519-dalek 5.1.0)

New children:
- the amplification-limited handshake probe, quinn `handshakeloss`, fixed in [moq-dev/moq#9995](https://github.com/moq-dev/moq/pull/9995); its remaining 1-in-8 stall, a first Initial counted without its AEAD tag, fixed in [moq-dev/moq#10017](https://github.com/moq-dev/moq/pull/10017)
- the aarch64 `wire_ack` step (accepted as an aarch64-only regression and quest deleted 2026-12-07 by maintainer: x86_64 flat; later Nightlies compare against a base that already includes it, so they do not show it resolved)

Owned elsewhere:
- Smoke's upstream Docker interop. Since #9848, a relay re-keys lite-05/06 groups by frame 0's timestamp and sends that key back out as the group number, which fails the required moq-dev pairs. The maintainer has another session fixing it; the lasting fix is planned in `drop-lite06-rekey-and-timestamps` ([moq-dev/moq#9949](https://github.com/moq-dev/moq/pull/9949)).
- Smoke's Kotlin cells, by `kt-maven-b2`.
- Windows' CRLF crate names, by [moq-dev/moq#9545](https://github.com/moq-dev/moq/pull/9545).
- mutants, by [moq-dev/moq#9913](https://github.com/moq-dev/moq/pull/9913).

Fixed on `main` since:
- quic-go `handshakeloss`/`handshakecorruption`, listed as known by [moq-dev/moq#9445](https://github.com/moq-dev/moq/pull/9445), which has merged
- the lite-07 fetch cells and the JS `publisher-update` hang ([moq-dev/moq#9855](https://github.com/moq-dev/moq/pull/9855))
- TS long recovery ([moq-dev/moq#9856](https://github.com/moq-dev/moq/pull/9856))
- Gate's stale `cargo shear` ignores ([moq-dev/moq#9851](https://github.com/moq-dev/moq/pull/9851))
- Interop's open-GOP fixture ([moq-dev/moq#9858](https://github.com/moq-dev/moq/pull/9858)) and Chromium lite-06 stream credit ([moq-dev/moq#9864](https://github.com/moq-dev/moq/pull/9864))

Accepted: `moq-audio/capture capture_fanout` +15 to 19%. [moq-dev/moq#9670](https://github.com/moq-dev/moq/pull/9670) added kio's `sim` feature to moq-audio's dev-dependencies, and Cargo applies dev-dependencies to bench builds; release builds never carry it.

Dropped as noise (re-check if one repeats): `wire_decode/padded/packets_64` +11.4%, which reads differently per build in both directions; `cmaf-import-bytes/1tracks-1frames/256` +53%, which flips between two speeds; `schedule/group_priority/queued_4096_changed_16_front` +11.3%; `kio/contended contended_log/threads_16/16` +11.8%; and `kuic/sent_packets pto_probe_holes` +12.9%.

Accepted 2026-11-29 (agent recommendation, for review): `moq-archive/producer`'s six cases
+21 to 30% against `f101d7908e`. Counted in user instructions on one pinned core, for one track
of 100 two-frame groups, `Producer::run` cost 3.12M at `f101d7908e`, 3.37M after
[moq-dev/moq#9877](https://github.com/moq-dev/moq/pull/9877) (bisected), and 4.12M after
[moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848);
[moq-dev/moq#9719](https://github.com/moq-dev/moq/pull/9719) changed nothing. Both are fixed
costs per group per reading cursor:
- #9877, about 2,500 instructions: a key-order cursor's floor moves with every group it reads, so
  it re-counts what it admits in the track's `Admits`, the price of no longer pausing ingest for a
  group every subscriber passes over.
- #9848, about 7,400 instructions: frame-0 keys leave a hole between consecutive groups, which the
  cursor judges through the deferred-miss path (`Misses::judge`, `Deferred`, the ledger). Contiguous
  keys cost 2.70M, below the old 3.37M; a hole of 1 and of 999 cost the same.

The bench's groups are two 64-byte frames, so this overhead is a quarter of its work. A video
group's many frames dilute it; a one-frame group, such as a catalog track's, pays it in full, about
10,000 instructions per group per reader. The bench's comment now says so. Nightly's next base carries the cost,
so it will not flag it again.

Bisected 2026-11-29 (agent, run unattended; recommendation for review): `kuic/wire`
`wire_ack/packets_2048/ranges_16` and `ranges_128`, which came out slower three nights running.
Counted user instructions across the timed `deliver` call on one pinned core at every commit in
`4fba5df..3be969a376` that touched kuic, kio, the workspace-hack, or `Cargo.lock`, and user
cycles at the four Nightly commits, all on x86_64. Over the range, `ranges_16` rose 1,080,975 to
1,149,049 instructions (+6.3%) and `ranges_128` 1,233,544 to 1,328,374 (+7.7%). Night by night:

- 11-27 (`4fba5df` to `f7a41c3ea5`, +9.6% and +7.5%) is real, and cycles agree here (+8 to 10%).
  [moq-dev/moq#9709](https://github.com/moq-dev/moq/pull/9709) costs about 23 to 29 instructions
  per acknowledged packet (+5.7% on `ranges_16`): it counts ECN marks per packet by path and keeps
  ACK_FREQUENCY bookkeeping for the Data space only. Some of the cost lands in code it never
  touched (`on_packet_acked`), where whole-program inlining moved. No single spot holds it:
  replacing `on_acked`'s linear scan with a bounded binary search cost 5 more instructions per
  packet. [moq-dev/moq#9712](https://github.com/moq-dev/moq/pull/9712) adds 0.8%. Both are
  correctness fixes worth the cost.
- 11-28 (`f101d7908e`, +5% and +6.5%, unconfirmed screen): instructions and cycles here match
  the night before exactly, though kuic changed in between
  ([moq-dev/moq#9801](https://github.com/moq-dev/moq/pull/9801),
  [moq-dev/moq#9805](https://github.com/moq-dev/moq/pull/9805)).
- 11-29 (`3be969a376`, confirmed at +11.8% and +13.2%) was tracked in
  `wire-ack-creep` (accepted as an aarch64-only regression and quest deleted 2026-12-07 by maintainer: it does not reproduce on x86_64).

The benches build with fat LTO and one codegen unit, so inlining moves with unrelated edits: in
this bisect, [moq-dev/moq#9779](https://github.com/moq-dev/moq/pull/9779), whose only kuic
change was a test, moved `ranges_16` +1.2%. Weigh a step that small against the diff before
blaming it.

Triaged 2026-11-30 (maintainer, /quest-plan), from the remaining jobs of Nightly
[46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323) (`3be969a376`) and the scheduled
Interop [46285860190](https://github.com/moq-dev/moq/actions/runs/46285860190) and Smoke
[46285975818](https://github.com/moq-dev/moq/actions/runs/46285975818) at the same commit. No scheduled
Nightly had run on 11-30 yet. No new child.

Fixed on `main` since:
- `Tests (rs tsan)`, whose kio test binary segfaulted at startup on the ARM runner ([moq-dev/moq#9993](https://github.com/moq-dev/moq/pull/9993) runs the lane on x86)
- `Tests (test drill-sensitivity)`'s `fetch-never-sent` mutation ([moq-dev/moq#9982](https://github.com/moq-dev/moq/pull/9982))
- `Tests (test drill impaired)`'s `bursts_cross_a_flapping_peer` losing group 29 as `not found` ([moq-dev/moq#9984](https://github.com/moq-dev/moq/pull/9984))
- the resume model's `TimestampMismatch`, both session fuzzers, miri, the audit, the JS `drift` and `publisher-update` benches (the browser benchmark smoke runs `drift` too), and the session benches' lite-06 fetch cells ([moq-dev/moq#9951](https://github.com/moq-dev/moq/pull/9951))
- mutants, retired from Nightly ([moq-dev/moq#9913](https://github.com/moq-dev/moq/pull/9913))
- Interop's `Stream credit in browsers`, `Released wire compatibility`, and the lite-05 case that failed `Relay fills` ([moq-dev/moq#9953](https://github.com/moq-dev/moq/pull/9953))

Owned elsewhere:
- the lite-07 race `Relay fills` reaches once lite-05 is gone, by the relay fill fix ([moq-dev/moq#10020](https://github.com/moq-dev/moq/pull/10020))
- quinn `handshakeloss`, by the later-PTO stall ([moq-dev/moq#10017](https://github.com/moq-dev/moq/pull/10017))
- Smoke's upstream Docker interop, by [moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954)
- the paired bench regressions, every one triaged on 11-29 above
- Windows' CRLF crate names, by [moq-dev/moq#9545](https://github.com/moq-dev/moq/pull/9545), a draft since 11-24 because its fix never ran on a Windows runner. Decided (maintainer): `/quest-iterate` it next, dispatching `platform.yml` on its branch to prove the shim (rejected: leave it waiting).

Accepted (maintainer): `Shipping sizes`' moq-relay archives grew past the 5% day-over-day bound on
Linux and Windows: the x86_64 Linux tarball from 11,943,564 to 12,778,679 bytes, the Windows zip
from 11,447,884 to 12,205,663, and the aarch64 Linux tarball from 10,976,675 to 11,680,411. macOS
grew 0.2%. The cause is rind 0.4, from [moq-dev/moq#8432](https://github.com/moq-dev/moq/pull/8432).
Built unstripped on x86_64 at #8432 and at its parent, moq-relay's `.text` grew 1.84 MB and
`.rodata` 481 KB. rind's symbols went from 1.52 MB to 3.85 MB, and no other crate moved more than
20 KB. Of that, 2.25 MB is rind's new `low::x86_64::vg` module: whole RSA, ECDSA P-256/P-384,
ML-KEM-768, and ChaCha20 operations, one copy per CPU feature level (ADX, AVX2, AVX-512, IFMA)
chosen at runtime, plus a 330 KB P-384 comb table. rind 0.4 has no feature that leaves them out.
The aarch64 growth was not broken down. The failed report is the next baseline (rejected: a
kixel-ai/rind follow-up to let embedders drop variants; a moq-side size budget).

Triaged 2026-11-30 (agent, run unattended; recommendations for review), from Nightly
[46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) (`64ff4bb1d2`).

Fixed in PRs from this triage:
- every kuic fuzz target, whose corpus cache glob (`rs/*/fuzz/corpus/<target>`) restored the pre-rename `rs/moq-quic/` and broke the `rs/*` workspace ([moq-dev/moq#10068](https://github.com/moq-dev/moq/pull/10068))
- `Features (rs features)`' rustdoc link to `encode::Config::kind`, renamed `backend` by [moq-dev/moq#9923](https://github.com/moq-dev/moq/pull/9923) ([moq-dev/moq#10070](https://github.com/moq-dev/moq/pull/10070))
- Windows' `tls_runs_on_a_provider_without_quic`, whose failover stagger fired a host timer because `localhost` resolves to `::1` too ([moq-dev/moq#10069](https://github.com/moq-dev/moq/pull/10069))
- `receive_credit::benchmark_join_lag`'s `TimeOverflow` on lite-06's unscaled timestamps since [moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954) ([moq-dev/moq#10071](https://github.com/moq-dev/moq/pull/10071))
- quic-sim's `random_workloads`, which counted every datagram on a reordering path ([moq-dev/moq#10078](https://github.com/moq-dev/moq/pull/10078))
- Gate's `two_peers_redirecting_to_each_other_escalate_the_backoff`, measured on the host clock ([moq-dev/moq#10079](https://github.com/moq-dev/moq/pull/10079))
- miri's 55-minute timeout, from [moq-dev/moq#9800](https://github.com/moq-dev/moq/pull/9800)'s safe path tests ([moq-dev/moq#10080](https://github.com/moq-dev/moq/pull/10080)); its margin stays thin
- quic-interop's kuic client against the quinn server `handshakecorruption`: the pinned quinn 0.11 server stalls after three lost ServerHellos, recorded as known ([moq-dev/moq#10076](https://github.com/moq-dev/moq/pull/10076))

New children:
- the lite-07 session bench cells' double upstream ask, from [moq-dev/moq#9889](https://github.com/moq-dev/moq/pull/9889) ([moq-dev/moq#10092](https://github.com/moq-dev/moq/pull/10092))
- the 11-30 paired bench regressions, settled below

Fixed on `main` since: `Tests (test drill impaired)`'s `bursts_cross_a_transport_peer` (`too far behind`), by [moq-dev/moq#10030](https://github.com/moq-dev/moq/pull/10030) (2 of 10 pinned runs failed before it, 0 of 10 after).

Not a failure on `main`: the session benches' lite-06 `Unsupported` at `mod.rs:1142` came from the paired base build at `3be969a37`, before [moq-dev/moq#9951](https://github.com/moq-dev/moq/pull/9951) skipped lite-06 fetch cells.

Settled 2026-12-01: the five paired regressions
[46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) confirmed against
`3be969a376`. No scheduled Nightly had run since. Counted in user instructions per call of each
case's timed routine on one pinned core (`perf stat --control` enabled around each call only), at
both ends and bisected over the commits that touched moq-net, moq-stats, or moq-mux:

- Accepted by the maintainer: `stats/tick/1000p_4t_10pct`, `stats/prefix/10000p_2d_0h`, and
  `stats/roots/10000p_1r`, all from [moq-dev/moq#10013](https://github.com/moq-dev/moq/pull/10013),
  which puts each path's `announced` start on its bucket track. Per tick, `tick` went from 120.3M
  to 134.7M (+12.0%), `prefix` from 302.4M to 338.4M (+11.9%), and `roots` from 611.7M to 683.2M
  (+11.7%). The field adds 40 bytes to each path's entry (the 4,000-entry snapshot grew from
  1,205,378 to 1,365,378 bytes, +13.3%), and every tick serializes and `lockstep`-diffs the whole
  snapshot, so a tick costs in proportion to its bytes. Leaving the field empty with the rest of
  #10013 in place counts 120.29M, so its locked readout costs nothing measurable. The
  whole-snapshot rescan predates #10013 and is now [a follow-up](/quest/m4/stats-tick-rescan.md).
- Fixed in part: `annexb-export-bytes/1tracks-64frames/4096` and
  `annexb-export-queued-groups/64/1`, an export of 64 one-frame groups, went from 3.747M to 4.164M
  (+11.1%) in two steps, both costs per group a reader reads (a one-group export moved 0.7%):
  - [moq-dev/moq#9968](https://github.com/moq-dev/moq/pull/9968), +228k, fixed by
    [moq-dev/moq#10095](https://github.com/moq-dev/moq/pull/10095) but for about 37k. Every
    resume reader that left copied each skip run of the copy it read into the logical track's
    `Skips`, here the runs that frame-0 keys leave between groups, though the front still
    served that copy and keeps its skips when it lets go of it. A reader now leaves the served
    copy to the front, which also keeps them as it parks the copy, and a drop poll keeps what the
    serving copy skipped below its floor, which that copy's own drop poll never reaches. Each drop
    poll also re-cloned its view of the window to fold `Skips` in, and now keeps it while
    unchanged. What remains is that poll's lock and waiter registration.
  - [moq-dev/moq#9579](https://github.com/moq-dev/moq/pull/9579), +188k, landed with a follow-up
    by maintainer decision: coalescing each reader's reported runs, which bounds its record on
    sparse keys. Every handed-out group is told to the copy's record too, and `rangemap` extends a
    coalesced run by removing and re-inserting it, so each report costs about four `BTreeMap`
    descents instead of one insert. [A run map that extends in place](/quest/m4/record-run-map.md)
    is to recover it.

  [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) (`71e0781c8f`), merged since, adds
  179k more: 4.162M at its parent to 4.341M (+4.3%), under the 10% screen. On `main` with it
  (`838b8cefe3`), the #10095 fix takes the 64-group export from 4.345M to 4.171M. Each count is of
  that commit's own build, so the same code reads tens of thousands apart between builds.

Nightly's next base carries what remains, so it will not flag it again.

Triaged 2026-12-01 (maintainer, /quest-plan). No scheduled Nightly had run since 11-30's
[46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170), whose fixes have all merged.
The dispatched Nightlies since are the `measure/audio-bursty/*` runs, owned by
the bursty audio rows, which [moq-dev/moq#10037](https://github.com/moq-dev/moq/pull/10037) finished,
moving the 20 ms bisect to `opus-20ms-groups` (accepted and quest deleted 2026-12-07 by maintainer: all lite-07 rows pass; legacy lite-06 20 ms skipped). No new child.

Fixed in this triage's PR: `Cache push` failed 10 of about 100 runs on `main` from 11-29 to 12-01, nine of
them on a B2 `.narinfo` request timing out at 15 s. The tenth, a 503, already had `download-attempts 8`
and this fix doesn't change it. Nix 2.36 (NixOS/nix `1a80bcab43`) stopped
retrying curl timeouts, so `download-attempts 8` never covered the nine. Decided (maintainer):
✅ `infra/nix/justfile` passes `--option connect-timeout 0`, lifting Nix's 15 s cap to curl's 300 s
(rejected: a shell retry around `nix copy`; waiting for [the shared cache move](/quest/0.22.0/ci/retire-infra-nix.md)).
Re-check the Cache failure rate at the next triage.

Fixed on `main` since: scheduled Interop [46510847564](https://github.com/moq-dev/moq/actions/runs/46510847564)'s
`open-gop.browser.ts` `Decoding error.`, by [moq-dev/moq#10081](https://github.com/moq-dev/moq/pull/10081)
(24 of 24 local runs pass at `8572a2bda7`, 8 of them pinned to one core).

Decided 2026-11-30 (maintainer, cross-repo CI planning): the Goal widens from Nightly to every scheduled workflow on `main`. There is no quarantine list, so every red scheduled workflow or job is fixed or deliberately removed.

Decided 2026-12-01 (maintainer, cross-repo release model), superseding the 2026-11-30 rule that a red scheduled job blocks releases: batches are signal and alerts only, each suite runs only when its inputs changed, weekly suites stay weekly, and Interop is never a release gate. A release instead runs [moq's release checks](/quest/0.22.0/ci/release-checks.md) on its own candidate, and a red suite in them blocks that release, which is why the suites they share with Nightly matter most here. Scheduled runs from 11-23 to 11-30 passed Nightly 0 of 7, Interop 0 of 7, TS 2 of 7, and Smoke 5 of 7; Video, the GStreamer CI image, and the Smoke toolchain update passed every one, and Instructions every one since 11-22.

Triaged 2026-11-30 (agent, run unattended; recommendations for review), the latest scheduled run of each workflow beside the Nightly triage above:

- Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170): `features / Features (rs features)` was cancelled at its 60-minute job limit during the workspace nextest, after ten nights of growth. New child: Features finishes inside its job limit, since Features is a release check.
- The same run paired no `kuic/*` bench cell, since the bench targets were renamed from `moq-quic` and their cells read as `new`. That is a one-night gap: the next run pairs them under the new names. `wire-ack-creep` (deleted 2026-12-07) read its cells' head times there and no longer waits.
- TS: green on 11-29 ([46285255867](https://github.com/moq-dev/moq/actions/runs/46285255867)) and 11-30 ([46508987509](https://github.com/moq-dev/moq/actions/runs/46508987509)). The congested path failed 11-23 to 11-26 until [moq-dev/moq#9621](https://github.com/moq-dev/moq/pull/9621), then once more on 11-27 ([46044376056](https://github.com/moq-dev/moq/actions/runs/46044376056)); that stays the one-night failure the 11-28 triage dropped, so re-check it if it repeats. `TS long recovery` was fixed by [moq-dev/moq#9856](https://github.com/moq-dev/moq/pull/9856), and `EIT fixtures` failed only on 11-23 and 11-24.
- Smoke: green on 11-30 ([46511088744](https://github.com/moq-dev/moq/actions/runs/46511088744)). Its two red runs had different causes, each fixed: 11-25's Pages deploy ([moq-dev/moq#9759](https://github.com/moq-dev/moq/pull/9759)) and 11-29's upstream Docker interop ([moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954)).

Planned 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)): [moq's release checks](/quest/0.22.0/ci/release-checks.md) joined m0 (moved to m3 on 2026-12-03) and [the x86_64 macOS drop](https://github.com/moq-dev/moq/pull/10302) joined m2, and the ci epic took [the 6-hour batches](/quest/0.22.0/ci/nightly-batch.md), [the release checks' 20-minute target](/quest/0.22.0/ci/release-checks-fast.md), and Cache's cadence. Interop green and test-flakes-5 moved to m3.

Triaged 2026-12-02 (maintainer, /quest-plan), from Nightly
[46804888103](https://github.com/moq-dev/moq/actions/runs/46804888103) (`8d36b4c11a`), scheduled Interop
[46817302001](https://github.com/moq-dev/moq/actions/runs/46817302001) and Smoke
[46817590453](https://github.com/moq-dev/moq/actions/runs/46817590453) (`caebaed0d3`), and Cache on `main` since
12-01's fix.

Fixed in this triage's PR:
- `Nightly (JS audit)`: `ws` below 8.23.0 (GHSA-37g9-w4hg-h9qr, high), pinned exactly by miniflare (even its newest beta) under wrangler in all eight Bun projects, plus the root's minimatch, glob, and terser advisories. Each project now overrides `ws@8`, the root's minimatch and glob overrides start past their advisories, and terser updated within its range.
- `TLA+ (rest)`, cancelled at its 180-minute limit: [moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138) and [moq-dev/moq#10186](https://github.com/moq-dev/moq/pull/10186) changed the subscribe models, so every subscribe config re-ran in that leg (`SubscribeAccounting` 59 minutes, `PlainReset` 27, `Dedup` 15, `Mesh` 30) and `SubscribeDedupThree` (37 minutes locally, so about 100 here) never finished. The four large configs ran in two separate legs until [the Rust subscription checks](https://github.com/moq-dev/moq/pull/12197) replaced them.
- Release FFI's Kotlin publish ([moq-dev/moq#9905](https://github.com/moq-dev/moq/pull/9905) called it without `secrets: inherit`), which kept `moq-ffi` 0.4.29 off maven.moq.dev and failed Smoke's Kotlin cells. Decided (maintainer): ✅ republish 0.4.29 now (rejected: Kotlin only; skipping 0.4.29): `release-kt-ffi.yml` dispatched on `release` with `tag=moq-ffi-v0.4.29`, and the 0.4.29 run's Go bindings job, which hung 50 minutes in `cargo install uniffi-bindgen-go` with no log, re-run. The `release` port landed as [moq-dev/moq#10393](https://github.com/moq-dev/moq/pull/10393).

New children (outside m0, by the questline's routing):
- [the sparse-poll cliff](https://github.com/moq-dev/moq/pull/10388) from [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961), bisected: `track_sparse_poll/timed/4096` from 24.6 ns to 3.5 ms. Its confirm rounds took 7 minutes and pushed `Nightly (Rust bench targets)` past its 55-minute step. Decided (maintainer): ✅ m1 (rejected: m0; m3).
- Miri through `Prefetch`'s own module: `Tests (rs miri)` timed out, with each of `model::group::`'s 101 tests loading moq-net under Miri for about 60 seconds.
- the supplemental benchmarks' split ([moq-dev/moq#11048](https://github.com/moq-dev/moq/pull/11048)): timed out two minutes short, a repeat of 11-25.
- [lite-07 stream-credit fetches](https://github.com/moq-dev/moq/pull/11742): Interop's lite-07 cells in both browsers fetched stopped groups as `NotFound`, new since 11-30's `87254a8bf0`.
- [kuic on a reused address](https://github.com/moq-dev/moq/pull/11517) timed out in kuic-to-kuic `handshakecorruption`. Simulation confirmed the server accepts a fresh connection ID during drain. The next seven retained self-pair runs passed.

Owned elsewhere:
- `Verus proofs`, `rs/moq-net/verify-verus/Cargo.lock` still at kio 0.6.2 after [moq-dev/moq#10053](https://github.com/moq-dev/moq/pull/10053): [moq-dev/moq#10268](https://github.com/moq-dev/moq/pull/10268), open and ready.
- `Features (rs features)`: Features finishes inside its job limit ([moq-dev/moq#10290](https://github.com/moq-dev/moq/pull/10290)).
- `Tests (rs v4l2)`, which failed its cache check on B2's `503 SlowDown`: [the typed throttled verdict](/quest/0.22.0/ci/mbx-doctor-throttled.md).
- Cache: 2 of 39 completed runs on `main` since 12-01 failed, both `.narinfo` 503s rather than the timeouts 12-01's fix lifted (it was 10 of about 100): [moq-dev/moq#11296](https://github.com/moq-dev/moq/pull/11296).

Not a failure on `main`: `Nightly (Relay session benchmarks)` failed only its paired base build at `64ff4bb1d2` (`one upstream request per group`, 6 against 5), fixed since by [moq-dev/moq#10092](https://github.com/moq-dev/moq/pull/10092). The next base carries the fix.

Triaged 2026-12-03 (agent, /quest-iterate of [moq-dev/moq#10386](https://github.com/moq-dev/moq/pull/10386)), from
Nightly [47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793) (`a23ea8cc17`), TS
[47078665036](https://github.com/moq-dev/moq/actions/runs/47078665036) (`6f42b0c209`), and Interop, Video, and
Instructions on 12-03. Passed since 12-02: `Verus proofs` (after [moq-dev/moq#10268](https://github.com/moq-dev/moq/pull/10268)),
`Tests (rs v4l2)`, Features' `crates`, `isolated`, `lint`, and `media` shards, Video, Instructions, and Released wire
compatibility (in Interop).

Fixed in that PR:
- `platform / macOS` (`Rust tests`) and `TS long recovery`: moq-mux's report tests, from
  [moq-dev/moq#10436](https://github.com/moq-dev/moq/pull/10436), await `moq_json::snapshot::Consumer::next`, which
  needs `moq-json/async`. Only a workspace build unified that feature in, so `-p moq-mux` alone failed to compile.
  moq-mux's dev-dependencies now enable it.
- `Nightly (Audit)`, signal only: `pin-project-lite` 0.2.17 was yanked (0.2.18 too). The root lockfile takes 0.2.19.

Still red, each filed:
- `features / Features (rs features test)`: `moq-video`'s `a_failed_drain_costs_only_its_rendition` hung 120 s
  ([moq-dev/moq#10467](https://github.com/moq-dev/moq/issues/10467)).
- `Gate`, `test js`: `@moq/watch`'s player-path retention test timed out at 5 s, and its armed host timer failed the
  next three tests ([moq-dev/moq#10468](https://github.com/moq-dev/moq/issues/10468)).
- `TS congested path`: audio joined 3.008 to 3.024 s after its source, past the 3.0 s limit, repeating 11-27
  ([moq-dev/moq#10469](https://github.com/moq-dev/moq/issues/10469)).

Not filed, re-check if it repeats: `Gate`'s `check py` failed once on `uniffi-bindgen`'s build finding
`target/ffi-testing` rmeta files not writeable.

Signal only, not release checks: `Nightly (Rust bench targets)`, `Nightly (Rust supplemental benchmarks)`,
`Tests (test drill-sensitivity)`, and `Shipping sizes`.

Triaged 2026-12-03 (maintainer, /quest-plan), the signal-only jobs of Nightly
[47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793) (`a23ea8cc17`) that the triage above left
unowned. Decided (maintainer): ✅ one child per regression in this epic (rejected: drill only; one bench quest for all
four crates; Drop).

- `Nightly (Rust supplemental benchmarks)`: moq-hls include lookups (fixed by [moq-dev/moq#11613](https://github.com/moq-dev/moq/pull/11613)),
  `moq-e2ee` protection (accepted 2026-12-10 with no owner as the per-group and per-datagram-run key derivation
  `moq-e2ee-01` requires ([moq-dev/moq#10184](https://github.com/moq-dev/moq/pull/10184)) plus a more realistic
  datagram bench, measured in [moq-dev/moq#11058](https://github.com/moq-dev/moq/pull/11058); the crate and bench leave
  in [delete-e2ee](/quest/0.23/delete-e2ee.md)), and `mux-decode-clock-drain` (accepted and quest deleted 2026-12-07 by
  maintainer as noise).
- `Nightly (Rust bench targets)`: moq-net's deep-history fetch budget (closed 2026-12-12 as noise in
  [moq-dev/moq#11496](https://github.com/moq-dev/moq/pull/11496): the timed write counts 1,903 instructions at
  `8d36b4c11a` and 1,906 at `a23ea8cc17`; counting the track target
  would have shown it).
- `Shipping sizes`, accepted: libmoq's archives grew 5.0% to 7.1% (x86_64 Linux 15,836,944 to 16,960,400 bytes) and
  the macOS relay's 6.0% (10,442,533 to 11,073,213) because of [moq-dev/moq#10365](https://github.com/moq-dev/moq/pull/10365)
  (`c0dd38ba69`). That change hands crate2nix builds their target features, so `rind` now builds its native backend.
  `libmoq.a`'s `rind` symbols went from 0.64 MB to 3.86 MB, almost all of it `rind::low::x86_64` replacing
  `rind::low::generic`. The faster crypto is intended. The next run compares against this point. The 30-day
  comparison belongs to the [first shipping size comparison](https://github.com/moq-dev/moq/issues/12035).

Triaged 2026-12-04 (agent, scheduled /quest-plan run), from Nightly
[47365344448](https://github.com/moq-dev/moq/actions/runs/47365344448) (`01c79c6a8a`, read while its release
builds still ran), Instructions [47365176069](https://github.com/moq-dev/moq/actions/runs/47365176069)
(`01c79c6a8a`), and scheduled Interop [47080476045](https://github.com/moq-dev/moq/actions/runs/47080476045)
(`848dc39221`, 12-03). TS and Smoke passed on 12-04 (`80db6dacda`); that day's Interop goes to the next triage. Decided 2026-12-06
(maintainer, [moq-dev/moq#10626](https://github.com/moq-dev/moq/pull/10626)): ✅ land the children below as written
in m3 (rejected: gate-py-readonly to m0; dropping the kuic child).

Fixed in [moq-dev/moq#10625](https://github.com/moq-dev/moq/pull/10625):
- Instructions and `Nightly (Rust supplemental benchmarks)`: `moq-mux`'s `parameter_sets` bench panicked on
  `distinct[4096]` (`Annexb(ParameterSetId(8))`) once [moq-dev/moq#10499](https://github.com/moq-dev/moq/pull/10499)
  bounded PPS ids at 255. The panic stopped the `extra` group before its paired comparison, so 12-03's hls, e2ee,
  and decode-clock children got no verdict this night.
- `Nightly (OBS)`: two `moq-source-test` audio cases waited for a consumer that, since
  [moq-dev/moq#10576](https://github.com/moq-dev/moq/pull/10576) joins at the live edge, opens only after the
  first group they had not yet written.

New children:
- Gate's `check py` on a read-only cache (fixed in [moq-dev/moq#11612](https://github.com/moq-dev/moq/pull/11612)): repeated 12-03's
  `not writeable` rmeta, exposed by [moq-dev/moq#9760](https://github.com/moq-dev/moq/pull/9760) moving Gate to
  a hosted runner. Gate is a release-check member, but it stays in m3 under the 2026-12-03 rule.
- kuic's 256-stream cells in `Nightly (Rust shared bench targets)`: the receive cells (+21% to +23%)
  were accepted on [moq-dev/moq#11495](https://github.com/moq-dev/moq/pull/11495) as the cost of
  [moq-dev/moq#10378](https://github.com/moq-dev/moq/pull/10378)'s leases, which copy received bytes
  out of the shared receive batch. `group_churn/subs_256/churn_16` (+11.5%) did not reproduce in paired runs.
- [A JS relay copy refills what it evicted](https://github.com/moq-dev/moq/pull/11944): Interop's
  `relay_fill_javascript` lite-07 `evicted by the copy`, new in `caebaed0d3..848dc39221`.

Owned elsewhere:
- `Nightly (OBS TSan)`: the cache probe got six B2 `503 SlowDown`s before any test ran:
  [the typed throttled verdict](/quest/0.22.0/ci/mbx-doctor-throttled.md).
- Interop's lite-07 stream-credit cells: [stream-credit fetches](https://github.com/moq-dev/moq/pull/11742).

Dropped as a one-night failure (re-check if it repeats): `platform / macOS`'s `just swift check`, where
uniffi-bindgen's `cargo metadata` could not resolve `static.crates.io`. Passing `--metadata-no-deps` to
`sh/swift/check.sh` and `sh/kt/generate.sh` would keep it off the network if it recurs.

Triaged 2026-12-05 (agent, scheduled /quest-plan run), from Nightly
[47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240) (`8cdf41b658`), Instructions
[47539295349](https://github.com/moq-dev/moq/actions/runs/47539295349) (`8cdf41b658`), and scheduled Interop
[47378674576](https://github.com/moq-dev/moq/actions/runs/47378674576) (`80db6dacda`, 12-04) and
[47544385080](https://github.com/moq-dev/moq/actions/runs/47544385080) (`4225487400`, 12-05). TS, Smoke, and Video
passed on 12-05. This builds on the 12-04 triage in [moq-dev/moq#10626](https://github.com/moq-dev/moq/pull/10626).
Decided 2026-12-05 (maintainer, [moq-dev/moq#10741](https://github.com/moq-dev/moq/pull/10741)):
✅ land the children below as written in m3 (rejected: fuzz-fill-history to m0; dropping the bench children).

Owned by open PRs:
- Instructions and `Nightly (Rust supplemental benchmarks)`'s `extra` group: the `parameter_sets` PPS panic, and
  `Nightly (OBS)` and `Nightly (OBS TSan)`: the two `moq-source-test` audio cases (TSan failed on those tests this
  time, not on B2 throttling). Both fixed by [moq-dev/moq#10625](https://github.com/moq-dev/moq/pull/10625).
- `Gate`'s `check py`, and Interop's Python cells on 12-04 and 12-05 (`python client unavailable: wheel build
  failed`), which failed on the same `rmeta ... is not writeable` inside maturin's `uniffi-bindgen` run: the
  gate-py-readonly quest planned in [moq-dev/moq#10626](https://github.com/moq-dev/moq/pull/10626).
- Interop's `relay_fill_javascript` lite-07 `evicted by the copy`, both nights: the relay-fill-js-evict quest in
  [moq-dev/moq#10626](https://github.com/moq-dev/moq/pull/10626).

New children:
- `Fuzz (session_lite)`: a long max-age subscription costs work linear in history (fixed by
  [moq-dev/moq#11486](https://github.com/moq-dev/moq/pull/11486)). Latent (12-04's head is as slow); a
  stalled lite-05 peer with a max age of 60 s or more had the relay refetch every owed group the cache let go,
  each time it did, so the cost grew faster than quadratically with retained groups.
- `Tests (test drill-sensitivity)`: the backpressure drill misses subscriber-leaks-broadcasts (fixed by [moq-dev/moq#11057](https://github.com/moq-dev/moq/pull/11057)),
  bisected to [moq-dev/moq#10595](https://github.com/moq-dev/moq/pull/10595).
- `Nightly (Rust benchmark tests)`: an ordered reader waits on an unresolved group
  in `benchmark_receive_windows`, a flake that reproduces locally at 0 to 80% depending on the commit
  (fixed by [moq-dev/moq#11489](https://github.com/moq-dev/moq/pull/11489)).
- `Nightly (Relay session benchmarks)`: `ietf-relay-delivery` (accepted and quest deleted 2026-12-07 by maintainer: IETF draft-22 only),
  four `moq-transport-22` cells +10.5% to +16.6%; suspect [moq-dev/moq#10632](https://github.com/moq-dev/moq/pull/10632).
- `Nightly (Rust supplemental benchmarks)` (now `Rust standalone benchmarks`): moq-auth's key lookup, +14.5% (fixed by [moq-dev/moq#11054](https://github.com/moq-dev/moq/pull/11054)).
- `Nightly (Rust shared bench targets)`: moq-uring's `worker_turns/sockets-1/8`, +17.7% (accepted as noise by [moq-dev/moq#11497](https://github.com/moq-dev/moq/pull/11497): no hot-path change in the window, +4.9% median inside a −7% to +11% paired spread locally, unchanged in the 12-08 nightly), and
  `mux-cmaf-import` (accepted and quest deleted 2026-12-07 by maintainer as unconfirmed noise), +13.6% with one flat round.
Fixed in [moq-dev/moq#10742](https://github.com/moq-dev/moq/pull/10742): Interop's `js-peers`
`stream_limits::javascript_over_websocket`, failing `unroutable` since
[moq-dev/moq#10595](https://github.com/moq-dev/moq/pull/10595) made lite-07 the default: the fixture's relay origin
left `proxy` off, so it never sent the JS reader the route it learned from the JS publisher.

Owned elsewhere: Interop's lite-07 stream-credit cells, both nights:
[stream-credit fetches](https://github.com/moq-dev/moq/pull/11742).

Dropped as one-night infrastructure failures (re-check if one repeats): `quic-interop / kuic and ngtcp2`, whose
hosted runner received a shutdown signal 50 minutes into a 120-minute job after every cell it reached passed. 12-04's
`platform / macOS` DNS failure did not repeat.

Triaged 2026-12-06 (agent, scheduled /quest-plan run unattended; recommendations for review), from Nightly
[47670396955](https://github.com/moq-dev/moq/actions/runs/47670396955) (`20ac31bc18`), scheduled TS
[47674897164](https://github.com/moq-dev/moq/actions/runs/47674897164) and Interop
[47675535883](https://github.com/moq-dev/moq/actions/runs/47675535883) (`2dd4f87fa0`). Instructions, Smoke, and
Video passed on 12-06. Passed since 12-05: `Nightly (Rust benchmark tests)`, `Nightly (Rust shared bench targets)`,
`Nightly (OBS)`, `Nightly (OBS TSan)`, `Fuzz (session_lite)`, and every quic-interop leg.
Decided 2026-12-08 (maintainer, [moq-dev/moq#10815](https://github.com/moq-dev/moq/pull/10815#issuecomment-7523483633)):
✅ land both new quests below as written (rejected: dropping the relay join quest; also filing the TS timeout). The
decision named m3; the agent placed them in `0.22.0` on 12-11 because
[moq-dev/moq#11268](https://github.com/moq-dev/moq/pull/11268) has since parked legacy m3 and puts new quests in the
versioned milestones, where `0.22.0` holds regressions and velocity work.

Fixed in [moq-dev/moq#10808](https://github.com/moq-dev/moq/pull/10808):
- `Nightly (Python audit)`: 30 advisories against `filelock` 4.2.4, pulled in by `pip-audit`'s
  `cachecontrol[filecache]`. The lockfile takes 4.3.3.
- `Nightly (Rust bench targets)`: `group_flights` panicked with `Stream(Cancel)` because its fixture dropped the
  `track::Producer`, which since [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) stops the track.

New quests:
- `Nightly (Relay session benchmarks)`: a lite-06 viewer's join through eight relays, +13.2% on the ARM runner.
  [moq-dev/moq#11500](https://github.com/moq-dev/moq/pull/11500) traced it to the `Closest` correctness fix
  [moq-dev/moq#10735](https://github.com/moq-dev/moq/pull/10735) and deleted the quest: the cost left on `main`
  is about 1% (swole: within noise), accepted as the price of that fix.
- `Nightly (Rust supplemental benchmarks)`: all 9 `hls/include/master` cells rose 68.7% to 82.4%.
  [moq-dev/moq#11828](https://github.com/moq-dev/moq/pull/11828) restores the sibling check before
  polling for closure, which [moq-dev/moq#10737](https://github.com/moq-dev/moq/pull/10737) moved after the poll.
  That job's `parameter_sets` comparison was unavailable because its 12-05 base still carried the PPS panic that
  [moq-dev/moq#10625](https://github.com/moq-dev/moq/pull/10625) fixed; the next base has the fix.

Owned elsewhere:
- `Gate`'s `check py` and Interop's Python cells (`wheel build failed` on the same `not writeable` rmeta): the
  gate-py-readonly quest in [moq-dev/moq#10626](https://github.com/moq-dev/moq/pull/10626), still open.
- Interop's `relay_fill_javascript` lite-07 `evicted by the copy`: the relay-fill-js-evict quest in
  [moq-dev/moq#10626](https://github.com/moq-dev/moq/pull/10626).
- Interop's lite-07 stream-credit cells: [stream-credit fetches](https://github.com/moq-dev/moq/pull/11742).
- `Nightly (Mesh replay (4 relays))` and `Tests (rs render-sw)`: the cache probe failed on B2's `503 SlowDown`
  before any test ran: [the typed throttled verdict](/quest/0.22.0/ci/mbx-doctor-throttled.md).

Fixed on `main` since: `Tests (test drill-sensitivity)`'s fills-never-asked and subscriber-leaks-broadcasts, by
[moq-dev/moq#11055](https://github.com/moq-dev/moq/pull/11055) and [moq-dev/moq#11057](https://github.com/moq-dev/moq/pull/11057).

Dropped as a one-night failure (re-check if it repeats): TS was cancelled at its 60-minute job limit while
`just rs ts-recovery` ran. Its first build step (`ts-controls`) took 10.5 minutes, against 51 seconds on 12-05,
because the remote cache had no prior build: [moq-dev/moq#10805](https://github.com/moq-dev/moq/pull/10805) set the
shared 0.22.0 version on every crate. The test steps took their usual time, and a warm run takes 50 to 53 of its
60 minutes.

Triaged 2026-12-12 (maintainer, `/quest-plan`), Nightly
[49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) (`c75d6e17d4`, 30 of 198 jobs failed) and
scheduled TS [49041014884](https://github.com/moq-dev/moq/actions/runs/49041014884):

Release-gating blockers filed in `quest/0/`:
- Windows `just` action missing `unzip` (fixed by the install-action bump to v2.91.1): culprit [moq-dev/moq#11379](https://github.com/moq-dev/moq/pull/11379), breaking 8 jobs (`platform / Windows`, `libmoq`, `moq-cli`, `moq-relay`, `Release FFI / Shared moq-ffi`, `Release FFI / C++ native input`, `Release FFI / Release Go FFI / Package`, `Release FFI / Release Kotlin FFI / Package`).
- ARM `vst3.rs` clippy casts and `test_plugins` fixture (fixed by [moq-dev/moq#11518](https://github.com/moq-dev/moq/pull/11518)): culprit [moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026), breaking `Gate`, `features / Features (rs features lint)`, and `features / Features (rs features test)` (leaving 11,944/14,881 tests unexecuted).
- `api-diff` failure on `@moq/net` (fixed; `consumeBroadcast` becomes required in [0.23](/quest/0.23/js-session-consume-broadcast-required.md)): breaking `api-diff / Public API` on `@moq/net`'s `Connection.Session.consumeBroadcast`. The `moq-net` and `moq-tokio` failures were re-exports from other crates, which `sh/api-diff/reexports.py` now verifies against their released shapes; `ClaimShape` and `fuzz::evict` sit behind the private `_fuzz` feature.
- `Media (firefox player)` audio sample-rate change stall (fixed by [moq-dev/moq#11512](https://github.com/moq-dev/moq/pull/11512), which fixed the Chromium input-rate Opus pre-skip): `audioContext: "suspended"` in `audio-format`.
- `TS long recovery` `export error: Lag` panic (fixed by [moq-dev/moq#11509](https://github.com/moq-dev/moq/pull/11509) and [moq-dev/moq#11511](https://github.com/moq-dev/moq/pull/11511)): consecutive scheduled `ts.yml` failures on `long_faults_hold_their_latency` plus missing `Upload failure artifacts` path.

The `media-firefox` lifecycle log (lines 710–711) shows the Chromium publisher rejecting the 24 kHz track before listing it.
Its 156 samples of pre-skip equal 312 at 48 kHz. With no audio config, the stalled player suspends its idle graph
(`js/watch/src/audio/decoder.ts`, `#idle` and `#runEnabled`).
`just test media --media-engines firefox --media-cases audio-format` reproduced the failure on main.
On [moq-dev/moq#11512](https://github.com/moq-dev/moq/pull/11512), Firefox followed the new 24 kHz track within the same four-second window and passed the playback check.

Owned elsewhere:
- `platform / macOS`: failed in `Rust cache` on B2 `503 Service Unavailable (SlowDown)`: [mbx-doctor-throttled](/quest/0.22.0/ci/mbx-doctor-throttled.md).

Signal-only failures in run `49036477014` (not release blockers; separated by [the workflow split](https://github.com/moq-dev/moq/pull/11622)):
- 8 benchmark jobs (`Rust bench targets`, `Rust shared bench targets`, `Relay session benchmarks`, `Rust benchmark tests`, `moq-net session benchmarks`, `moq-net track benchmarks`, `Rust supplemental benchmarks`, `Binding benchmark runners`), partially covered by open children in this epic and B2/release-build issues; re-triage after the `kio` release warning and `nightly-split-signal` land.
- 5 `quic-interop` peers (`kuic`, `ngtcp2`, `quiche`, `quic-go`, `quinn`): [restored the pinned runner from a public fork](https://github.com/moq-dev/moq/pull/11646).
- 2 time-based audits (`Nightly (Audit)` and `Nightly (Go audit)`).

Triaged 2026-12-16 (agent, unattended `/quest-start`), from Nightly
[49861876376](https://github.com/moq-dev/moq/actions/runs/49861876376) (`5408ebc82e`, 10 of 131 jobs failed),
[49703796608](https://github.com/moq-dev/moq/actions/runs/49703796608) (`ab6280a1b8`), and Instructions
[49864756678](https://github.com/moq-dev/moq/actions/runs/49864756678) (`9007cad76f`). TS and Video passed on 12-16;
`features / Features (rs features lint)`, red 12-13 to 12-16 on a private doc link, passed after
[moq-dev/moq#12127](https://github.com/moq-dev/moq/pull/12127). The members are not all green, so this README stays.
All ten failed jobs and Instructions are release-check members ([release checks](/quest/0.22.0/ci/release-checks.md)
counts every `Tests` lane but the weekly ones), including the sweep lane that fails by design.

Filed (no owner):
- `platform / Windows` and `Release FFI / C++ native input (x86_64-pc-windows-msvc)`: MSVC `C1128` on the generated
  `moq.cpp` in `moq-c`, which needs `/bigobj` ([moq-dev/moq#12363](https://github.com/moq-dev/moq/issues/12363)).
- Instructions: `metrics.json` is 1,067,845 bytes, over the 1 MiB cap, since
  [moq-dev/moq#11733](https://github.com/moq-dev/moq/pull/11733) added the track benchmarks
  ([moq-dev/moq#12364](https://github.com/moq-dev/moq/issues/12364)).
- `features / Features (rs features isolated)`: moq-net's isolated test build lacks tokio `macros`
  ([moq-dev/moq#12365](https://github.com/moq-dev/moq/issues/12365)).
- `Tests (rs tsan media)`: moq-ffi's test binary cannot load `libstdc++.so.6`
  ([moq-dev/moq#12366](https://github.com/moq-dev/moq/issues/12366)).
- `Tests (rs tsan relay)`: four loopback tests missed their 10 s deadlines together, with no TSan report
  ([moq-dev/moq#12367](https://github.com/moq-dev/moq/issues/12367)).
- `Tests (test soak)`: the zero-limit slope check reads bounded `worker_tasks` churn as growth
  ([moq-dev/moq#12368](https://github.com/moq-dev/moq/issues/12368)).

Owned elsewhere:
- `Tests (rs sweep)`: the lane widened by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648) fails by
  design until [sim sweep findings](/quest/0.22.0/sim-sweep-findings/README.md) land; `quic_sim::one_relay` was
  added to [moq-dev/moq#12052](https://github.com/moq-dev/moq/issues/12052).
- `Tests (rs quic-sim)`: `competing_cubic`, [moq-dev/moq#12060](https://github.com/moq-dev/moq/issues/12060) and
  its quest.
- `x11 / SHM and GetImage`: the unfulfilled `large_enum_variant` expectation on `PipelinedState`, changed to `allow`
  by [moq-dev/moq#12254](https://github.com/moq-dev/moq/pull/12254).
- `Media (Firefox player and publisher)`: the channel-count switch left 20.3 ms of silence
  ([audio gap report](https://github.com/moq-dev/moq/issues/12273)).

Rechecked the first scheduled runs after [the December 3 change](https://github.com/moq-dev/moq/pull/10386).
On December 4, [Nightly](https://github.com/moq-dev/moq/actions/runs/47365344448) passed
`rs features test` and Gate's `test js`. The macOS DNS and `check py` failures are detailed above.
[TS](https://github.com/moq-dev/moq/actions/runs/47377602237) passed long recovery and congested path.

On December 20, [Instructions](https://github.com/moq-dev/moq/actions/runs/50629354437),
[TS](https://github.com/moq-dev/moq/actions/runs/50634415786) and
[Video](https://github.com/moq-dev/moq/actions/runs/50636117076) passed.
[Nightly](https://github.com/moq-dev/moq/actions/runs/50628006375) had 112 passes, 27 skips,
no cancellations and six release-check failures.

- Gate passed `check py`, but [WatchingLiveAliases](https://github.com/moq-dev/moq/issues/12659)
  timed out in `test js` after 5.13 s.
- [Firefox publishing to Chromium](https://github.com/moq-dev/moq/issues/12776) left 29 ms of silence
  on a channel-count change after [the switch fix](https://github.com/moq-dev/moq/pull/12555).
- `rs sweep` still failed in `cross_identity` and `subscribe_ranges`, among others.
- [Media TSan](https://github.com/moq-dev/moq/issues/12773) reported a worker thread leak in
  `a_minted_identity_pins_request_and_follow`. Two other moq-ffi tests timed out.
- [Relay TSan](https://github.com/moq-dev/moq/issues/12775) timed out waiting for `from-dialer`
  despite [serial execution](https://github.com/moq-dev/moq/pull/12564).
- [macOS](https://github.com/moq-dev/moq/issues/12774) failed during Rust cache setup because
  the runner's Cargo home did not exist.

## Waiting

- moq-dev/moq: Recheck scheduled results on `main` after the five issue-tracked failures above clear.
  Resume when the latest executed result for each release-check member passes, carrying forward
  earlier results for skipped members. Never dispatch Nightly.

## Required

- [Sim sweep findings](/quest/0.22.0/sim-sweep-findings/README.md) - clear the scheduled sweep failures.
