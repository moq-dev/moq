# Release performance comparison

## 0.22.x audit (2026-12-20)

From [moq-dev/moq#12746](https://github.com/moq-dev/moq/pull/12746), comparing
`main` at `e2d3444b40` with `origin/release` at `e26c130011` (code
`7e4dd98109`). Every number is from a fresh run.

**Instructions** (`azure-x64`, swole `0.2.0` on both sides, 1,797 benches):
60 rose more than 1% and 24 fell. The largest rise was +5.9%. All are flat
per-operation costs, each paying for a feature:

- `claims::token_moving` up to +5.9% and auth retirement +2 to 6%:
  `auth::map::Map` ([moq-dev/moq#12701](https://github.com/moq-dev/moq/pull/12701)
  cut idle session auth heap by 59%). `retirement::route_only` +5.7% is the
  origin's `RouteEntry` insert. `claims::limit` fell 14% and `grant` fell 6%.
- `backing` and `evicted` are +5 to 8% in estimated cycles at equal
  instructions. Simulated L1i misses doubled (code layout); the relay rows
  below show no matching wall-clock cost.

**Relay** (`azure-arm`, quic and ws, load 9 to 30): RSS was 1 to 6% lower on
`main` in every workload. Delivery, loss, and p99 latency were unchanged. In 3
rounds, CPU per frame looked higher for `ws/fanout` (+20.5%), `ws/chat`
(+9.7%), and `quic/chat` (+3.2%). None held over 6 alternating rounds
(-9.9%, -2.8%, and -5.3%, every sign varying), so there is nothing to count.

**Browser** (`azure-arm`, `bun bench/browser/micro.ts --bench frames`, 3
rounds): every row's change from `release` falls inside the `aa` spread. Each
round ran `current` second. `aa` is the same tree and read 2 to 14% faster
than `current`, and within 1% of `release` on the lite rows. IETF
`16,1200,50` was 28% faster.

**kuic** against `708a56dd79` (before
[moq-dev/moq#10378](https://github.com/moq-dev/moq/pull/10378)), counted at
`fadaccd590`: `receive` median +0% (max +7.3%) and `streams` median +1%.
`group_churn` rose 10 to 13% in `recv::Stream::poll_lease` (lease receive),
and `send_priority` rose 7 to 8% in per-path `transmit_on`. Both are accepted.
Between `main` and `release`, kuic moved by under 1%. The hardware pass
against `origin/release` still needs the quiet measurement host.

### 0.22.0 recheck

The `0.22.0` cut `925010b252` against the release it replaced, `d9b8f66b6c`.

- Rust benchmarks: the pre-cut side's Criterion benches cannot be counted
  through swole, and `just bench` at the cut compares only swole targets, so
  instructions cannot be paired across the cut.
- Relay: `just bench-relay d9b8f66b6c "quic ws"` on `azure-arm` (64 cores, shared
  runtime, load 9 to 16, 3 alternating rounds). The cut's harness ran
  unchanged except for one setting: `public = "**"` for the pre-cut relay,
  which rejects `""`. 0.22.0 rejects `"**"`. Against the pre-cut relay,
  0.22.0 used more relay CPU per frame in every pair: `chat` +43% (quic and
  ws), `fanout` +154% on quic and +128% on ws. In return it lost no groups
  where the pre-cut relay lost 12 to 14% over each run, and p99 latency fell
  15 to 30%. `video` used 21% less CPU per frame, and the pre-cut relay
  delivered more frames than were offered (1,020 to 1,056/s against 960).
  RSS fell 15% in quic `chat`. The CPU matches, without a profile here, the cost
  the cut accepted for forwarding drops and filling gaps (see
  [Relay CPU](#relay-cpu-2026-11-16)): contention on the track lock, which
  grows with workers. On 32 cores it read +8.7% and +18.8%. Here, with 64
  shared-runtime workers, it is far larger. `main` and `release` still carry
  it (they are at parity above). [Writer-side TrackLog and SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md)
  now owns it (superseding the deleted `relay-track-lock.md`).
- Nightly [45242597151](https://github.com/moq-dev/moq/actions/runs/45242597151)
  (`628ff8199` to `b29b90be2`): the 11 Rust export regressions (+12 to 28.5%)
  come from [moq-dev/moq#9089](https://github.com/moq-dev/moq/pull/9089). It
  froze the bench clock, so a slow host's export no longer skips its work. That
  is a measurement change. The rest come from the consumer rewrite for Max Age
  staleness in [moq-dev/moq#9409](https://github.com/moq-dev/moq/pull/9409).
  The six relay session rows (+12 to 23%) fall in the same feature batch
  ([moq-dev/moq#9406](https://github.com/moq-dev/moq/pull/9406),
  [#9409](https://github.com/moq-dev/moq/pull/9409),
  [#9446](https://github.com/moq-dev/moq/pull/9446)). They are attributed by
  source only; the old commits cannot be profiled with today's harness.
- Nightly [45459585582](https://github.com/moq-dev/moq/actions/runs/45459585582):
  `fetch_frames` and `fetch_range` (+5 to 7%) bisect to
  [moq-dev/moq#9422](https://github.com/moq-dev/moq/pull/9422), a correctness
  fix: a pool held over capacity still serves its live edges. lite-07 has
  since replaced FETCH with bounded subscriptions, whose cost is accepted
  under [lite-07 bounded reads](#lite-07-bounded-reads-2026-12-13).
  `dash_projects` is noise. Video-reorder `flat` +11% was the flat bail-out,
  since fixed: `flat` used to export nothing (about 394k instructions) and now
  costs what `pyramid` does
  ([moq-dev/moq#12265](https://github.com/moq-dev/moq/pull/12265),
  [#12531](https://github.com/moq-dev/moq/pull/12531)).

## lite-07 bounded reads (2026-12-13)

Decided 2026-12-13 (maintainer, on
[moq-dev/moq#11571](https://github.com/moq-dev/moq/pull/11571#issuecomment-7679452616)):
the accepted cost of reading one held group per request in `fetch_range`
is 548k to 1.12M instructions per group across relay topologies. The two
historical lite-06 FETCH samples below cost 455k and 643k. The maintainer
rejected specializing the shared cursor for one exact position and
redesigning it.

- **Protocol cost, accepted.** lite-07 has no FETCH: it asks for a held group
  with a `SUBSCRIBE` bounded to it, so each hop opens a bidi stream for the
  request and a uni stream for the group, four on a cold relay miss. lite-06's
  FETCH carried the group inline on its one bidi stream. No cursor work removes
  that floor, and lite-06 FETCH no longer exists to pair against.
- **Amortized by spans.** `session_delivery_fetch_range` and
  `session_delivery_fetch_frames` read one group per request, the shape lite-07
  doesn't amortize. `session_delivery_fetch_span` reads the same bursts through
  one bounded subscription each: at 16 groups a group costs 195k to 375k, below
  lite-06 FETCH's per-group cost.
- **Accidental cost, deferred.** The shared setup and lock-pass wins found
  while measuring (coalescing `TrackRun::poll_track`'s passes, registering drop
  and miss state lazily, and counting admission once at setup) are superseded by
  [writer-side TrackLog and SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md),
  since every subscription pays them.

Swole sim instructions per group read (round total over viewers times burst),
lite-07 relay backend at
[06312c8703](https://github.com/moq-dev/moq/commit/06312c8703853ecac34633956180dc33d1ea3829)
with the [session benchmark changes from moq-dev/moq#11625](https://github.com/moq-dev/moq/pull/11625)
applied. The base revision alone has no span benchmark. The lite-06 column is
[moq-dev/moq#11571](https://github.com/moq-dev/moq/pull/11571)'s historical
sweep on
[35e6841f4f](https://github.com/moq-dev/moq/commit/35e6841f4fdd52d025490d7e8a2d0af40609c7f2).

| Shape (publishers / viewers / burst) | `fetch_range` | `fetch_span` | lite-06 FETCH |
| --- | ---: | ---: | ---: |
| 1 / 1 / burst 2 | 1,005,716 | 703,299 | |
| 1 / 1 / burst 16 | 1,026,737 | 355,456 | |
| 1 / 16 / burst 2 | 575,546 | 396,472 | |
| 1 / 16 / burst 16 | 547,951 | 195,581 | |
| 16 / 1 / burst 2 | 1,008,574 | 703,048 | |
| 16 / 1 / burst 16 | 1,028,068 | 354,430 | |
| 16 / 16 / burst 2 | 1,108,020 | 801,145 | 642,866 |
| 16 / 16 / burst 16 | 1,115,044 | 374,500 | |

| `fetch_frames` (publishers / viewers / frames) | lite-07 | lite-06 FETCH |
| --- | ---: | ---: |
| 1 / 1 / 4 | 1,007,113 | 454,553 |
| 1 / 1 / 256 | 7,199,447 | |
| 1 / 16 / 4 | 611,495 | |
| 1 / 16 / 256 | 3,808,019 | |
| 4 / 1 / 4 | 1,007,700 | |
| 4 / 1 / 256 | 7,197,012 | |
| 4 / 16 / 4 | 718,338 | |
| 4 / 16 / 256 | 4,498,699 | |

Rerun on an x86_64 Linux host (swole's simulator fingerprints only x86_64):

```sh
mkdir -p .tmp
run_swole() { quest gate nix develop --command nix run --inputs-from . swole -- "$@" -- -p moq-relay --features test-support --bench session; }
run_swole list | grep 'fetch_.*lite-07' >.tmp/rows
run_swole sim --benchmarks .tmp/rows --report .tmp/sweep.json
```

## Chat startup loss (2026-11-27)

The groups `main` lost while `chat`'s 2,000 viewers joined were two things:
groups the generator counted lost though they arrived, and the relay falling
behind its UDP socket. Neither is drop forwarding: the `Old` drops the relay
sends a joining viewer name only groups from before it joined, which the
generator never counted.

- **Late groups counted lost, fixed.** The generator settled a gap once two
  newer groups arrived, and a later arrival never undid it. During the ramp
  single groups reached every viewer about 0.5 s behind their neighbours,
  inside the 2 s that players wait. One `main` round counted 11.7% lost with
  every group delivered. The generator had read in arrival order and kept its
  own gap ledger since before the ordered reader reported what it gave up
  ([moq-dev/moq#8910](https://github.com/moq-dev/moq/pull/8910)). It now reads
  each track in key order as a player does, waiting `--max-delay` for a
  missing group, and counts the group numbers skipped between those it
  reaches.
- **Relay receive backlog, real.** In the rounds that went wrong the relay's
  UDP receive queue reached the 16 MiB buffer and the kernel dropped
  datagrams. The publisher's groups reached the relay 2.0 to 2.7 s after the
  publisher opened their streams. The relay used less CPU in those rounds (1.9
  to 2.8 cores) than in clean ones (4.1 to 4.2), so it stops draining its one
  socket rather than running out of CPU.
  See the [dedicated I/O comparison](#dedicated-quic-io-2026-12-16) below.

Read in key order, the backlog mostly shows as late groups and a lower
delivered rate rather than as `loss_pct`. QUIC retransmits what the kernel
dropped, so the groups still arrive, up to 4.5 s late, and a viewer that
joins during the backlog starts later and expects fewer groups. Ten
alternating rounds of quic `chat` on `fedora` (32 CPUs, shared), `release` at
[e3064ac47a](https://github.com/moq-dev/moq/commit/e3064ac47a), `main` at
[f24ac5065e](https://github.com/moq-dev/moq/commit/f24ac5065e) with this
generator, on the default shared runtime:

| | release | main |
| --- | ---: | ---: |
| rounds whose relay receive queue dropped datagrams | 0 of 10 | 7 of 10 |
| rounds delivering under 19k of the offered 20k frames/s | 0 | 6 (5.5k to 15.8k) |
| latency p99 | 2.0 to 2.5 s | 1.5 to 4.5 s |
| latency p50 | 2.0 s | 27 ms to 2.0 s |
| `loss_pct` | 1.2% to 6.1% | 0 in 8 rounds, 2.1% and 4.1% |

`release`'s loss and 2 s p50 are the ordered reader against a relay that
predates drop forwarding
([moq-dev/moq#5691](https://github.com/moq-dev/moq/pull/5691)): without word
of which groups it will never get, the reader waits out its budget, and the
groups it gives up are startup groups (numbers 2 to 28) that landed after it
passed them. Its arrival-order read had received them all. So compare the two
by delivered rate and latency, not `loss_pct`.

Earlier rounds with the arrival-order generator showed the same split: the
queue filled in 8 of 14 `main` rounds and 1 of 13 `release` rounds. With 8
QUIC shards (`tokio-workers`, one socket each) neither relay queued more than
131 KiB or lost a group in four rounds, but at load 15, so that does not yet
separate the socket from the host. Per-group timings came from a scratch probe
logging each publisher stream open, relay header decode, viewer arrival, and
received drop; it did not land.

### Dedicated QUIC I/O (2026-12-16)

After [the track lock change](https://github.com/moq-dev/moq/pull/11546),
[dedicated I/O](https://github.com/moq-dev/moq/pull/11540) kept the shared
socket draining. Release overflowed in all ten rounds. The candidate and
noq had zero kernel drops. All 2,000 viewers joined every round, and the
candidate lost no groups. Its worst delivery exceeded noq's worst. Its
worst lifetime p99, CPU and peak RSS stayed below release.

| Metric | [Release](https://github.com/moq-dev/moq/commit/2942b7c20060b27a5e0f656adf91bffb8229f75e) | Candidate vs release | [noq](https://github.com/moq-dev/moq/commit/e3064ac47aabac97360a8242e369e78372e8a3d3) | Candidate vs noq |
|---|---:|---:|---:|---:|
| Total kernel UDP drops | 202,422 | 0 | 0 | 0 |
| Peak queue, kB | 16,777 (16,619–16,777) | 592 (276–700) | 8,346 (3,098–12,905) | 413 (136–1,357) |
| Frames/s | 14,855 (12,720–16,500) | 19,893 (19,588–20,262) | 19,462 (18,611–20,395) | 19,941 (19,764–20,090) |
| Lifetime p99, ms | 2,520 (2,209–2,574) | 1,788 (1,729–1,806) | excluded | 1,781 (1,732–1,809) |
| CPU cores | 0.935 (0.931–0.939) | 0.913 (0.903–0.928) | 0.921 (0.837–0.926) | 0.911 (0.886–0.927) |
| CPU µs/frame | 62.8 (56.7–73.7) | 45.9 (45.2–46.8) | 47.2 (42.7–49.5) | 45.7 (44.3–46.9) |
| Peak RSS, MiB | 591.2 (582.1–603.8) | 534.4 (519.4–540.3) | 607.1 (580.7–637.3) | 530.5 (513.4–545.1) |

Median (range) for ten alternating pairs per baseline on aarch64 Linux.
Interleave the two comparisons each round. Pin each release-profile relay
to CPU 10 with `TOKIO_WORKER_THREADS=64`. Run the same unpinned
[generator](https://github.com/moq-dev/moq/commit/0d960c539d95a2492be5aecf953afaa092db6292)
against both baselines and the
[candidate](https://github.com/moq-dev/moq/commit/efa4bd4921fa1e16244395676b6dab1b16f9c18e).
Use `bench/relay.sh`'s `chat` cell with
`--connect https://127.0.0.1:$port --connect-websocket-enabled=false`,
2,001 connections, 2 s ramp, 10 Hz, 300 B, 500 ms samples for 10 s.
Use `public = "**"` on noq. Read cumulative socket drops, peak queue and
peak RSS over the whole host log, including the ramp. CPU and throughput
cover the final five seconds. The kernel granted 16 MiB. The generator
dropped no datagrams. Noq negotiated lite-06 and predates drop forwarding,
so exclude its loss and p99. Release and candidate negotiated lite-07.

## Relay memory (2026-11-16)

The 2026-11-05 pairing below recorded relay RSS but never reported it: `chat`,
with 2,001 connections, used 17% more on `main`. The cause was the relay's own
per-connection task, and [moq-dev/moq#8943](https://github.com/moq-dev/moq/pull/8943)
fixed it; `main` now uses less memory than `release` in every workload. The
comparison reports `rss_bytes` beside CPU from now on.

Five alternating rounds of `just bench-relay origin/release quic` on
`fedora` (32 CPUs, shared: the 1-minute load read 13 to 26 at each
snapshot), `release` at
[ca3b801a6c](https://github.com/moq-dev/moq/commit/ca3b801a6c), `main` at
[6488ce6b87](https://github.com/moq-dev/moq/commit/6488ce6b87), median peak
relay RSS with its range:

| Workload | release | main | Change | main with the fix | Change |
| --- | --- | --- | --- | --- | --- |
| `chat` | 427.0 MiB | 495.6 MiB | +16.1% (+14.1 to +29.4) | 392.1 MiB | -7.2% (-13.4 to -6.8) |
| `fanout` | 37.2 MiB | 41.1 MiB | +10.3% (+5.5 to +23.5) | 37.4 MiB | -2.7% (-5.2 to +4.0) |
| `video` | 30.5 MiB | 29.1 MiB | -3.5% (-14.1 to +0.7) | 27.4 MiB | -6.0% (-13.2 to -0.4) |

Each fix column is its own five-round run against `release`. `chat` RSS
before the fix was +35 KiB per connection, as the audit found (+37).

A jemalloc heap profile of `chat` on both sides
(`just bench-profile heap chat 8 tokio-workers origin/release`) attributes
the retained heap at the end of the steady window, by the innermost crate
that allocated it, in KiB per connection (main minus release):

| Owner | main | main with the fix |
| --- | --- | --- |
| relay (`moq-relay`'s per-connection tasks) | +65.3 | -13.1 |
| origin (`moq_net::model`) | +12.4 | +9.7 |
| session (`moq_net` protocol, `kio`) | -1.3 | +1.9 |
| transport (QUIC, TLS, the Tokio driver) | -38.3 | -38.6 |
| total | +38.8 | -39.2 |

- **Relay, fixed.** `Connection::run` passed its startup future by value
  through `Lifecycle::start`, `Lifecycle::run` and `Lifecycle::isolate`, and
  an async fn keeps its arguments for its whole life. So the connection's
  task held 44.8 KiB (startup's largest state, twice) and a box beside it
  held 20.4 KiB more, until the connection closed; serving needs 6.2 KiB.
  Boxing the startup future before the task is built frees it once the
  session starts, and building the supervision with combinators instead of
  an async block drops its second copy of the session's state. The task is
  now 1.4 KiB plus the 6.2 KiB supervision (`-Zprint-type-sizes`).
  Holding startup's state for the session's life is as old as the task
  (`release`'s holds about 27 KiB);
  [moq-dev/moq#5761](https://github.com/moq-dev/moq/pull/5761) moved its box
  behind by-value arguments, which put a second copy in the task itself.
- **Transport, a saving.** The in-tree QUIC stack holds about 38 KiB less
  per connection than `noq` did.
- **Origin, accepted.** About 10 KiB per connection, one reader each in
  `chat`, spread across bookkeeping `release` lacks. The largest, 4 KiB, is the record of what a reader was
  told about each group ([moq-dev/moq#8440](https://github.com/moq-dev/moq/pull/8440));
  the one-delivery record ([moq-dev/moq#5446](https://github.com/moq-dev/moq/pull/5446)),
  demand preferences ([moq-dev/moq#5670](https://github.com/moq-dev/moq/pull/5670))
  and routes are each about 1 KiB. Both records are billed to the cache
  pool, so a peer cannot grow them past it.

The same pairing measured `chat` and `fanout` relay CPU per delivered frame
+43% and +35% on `main` (every pair slower), the opposite of the 2026-11-05
result; [Relay CPU](#relay-cpu-2026-11-16) explains it. The run directories
stayed in the measuring checkout's disposable `.tmp/bench`; the numbers above
are the record.

## Relay track contention (2026-12-13)

[Track lock passes](https://github.com/moq-dev/moq/pull/11546) measured
[the implementation](https://github.com/moq-dev/moq/commit/0cb3afa97f7b8f1d098e607dbab97253494e30f4)
against [pinned main](https://github.com/moq-dev/moq/commit/66c787556e0236b95a304892c6ccc78f18f448ef)
on the same 64-core aarch64 host. Each cell gives the median per delivered
frame on main → implementation over five alternating QUIC pairs. The
relay used CPUs 0–15 and the generator 16–31. The PR records the sampling
method, ranges and reproduction commands.

| Workload | Workers | Futex instructions (k) | Total instructions (k) | Relay CPU (µs) |
| --- | ---: | ---: | ---: | ---: |
| chat | 2 | 0.87 → 0.95 | 158.55 → 158.07 | 58.23 → 57.63 |
| chat | 8 | 14.86 → 12.02 | 204.44 → 198.48 | 97.20 → 90.40 |
| chat | 16 | 36.30 → 28.34 | 253.68 → 243.08 | 182.41 → 148.28 |
| fanout | 2 | 1.18 → 1.33 | 162.95 → 161.79 | 56.97 → 57.10 |
| fanout | 8 | 13.50 → 10.48 | 217.08 → 211.03 | 111.32 → 89.99 |
| fanout | 16 | 27.59 → 19.08 | 268.18 → 251.13 | 161.80 → 142.23 |

The [maintainer decision](https://github.com/moq-dev/moq/pull/11546#issuecomment-7679693069)
uses [release](https://github.com/moq-dev/moq/commit/f8e55106298772b88e8f2634a81054f53f9613a1)
as the CPU ceiling. In direct two-worker pairs CPU fell from 75.65 to
54.54 µs for chat and 78.11 to 59.27 µs for fanout. At 8 and 16 workers,
the highest implementation result was below the lowest release result
in the earlier sweep. These worker-specific comparisons use task-clock
in the counter window. The shared-runtime November results below used
different revisions and hardware.

At two workers futex work rose in three of five pairs in each workload.
At 16 it fell by 22% and 31% respectively by median. Single-thread
`just bench-fanout` used about 5.8% fewer model instructions per group and
1% fewer through the session at 64 and 512 subscribers.
[Writer-side TrackLog and SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md)
supersedes the former track-lock quest and carries the remaining lock and setup work.

## Relay CPU (2026-11-16)

`main`'s extra relay CPU in `chat` and `fanout` is work under a track's
shared state lock, and contention for it. Every subscriber of a track wakes on
each group at once, and on each pass over the track the relay's publisher
forwards drops ([moq-dev/moq#5691](https://github.com/moq-dev/moq/pull/5691))
and judges misses for fills
([moq-dev/moq#6171](https://github.com/moq-dev/moq/pull/6171)) for that
subscriber, taking the track lock several times. `release` has neither, so its
readers rarely meet on the lock. The contention grows with the workers that
meet there, so the gap depends on the host: the 2026-11-05 pairing ran on 8
pinned CPUs, this one on 32.

[moq-dev/moq#8867](https://github.com/moq-dev/moq/pull/8867) added one more
lock per drop poll, reading the revision that says whether a stale run
received from upstream may be gone even when the reader held none;
[moq-dev/moq#8979](https://github.com/moq-dev/moq/pull/8979) skips that read
when nothing was received. The cut accepted the remaining cost of forwarding
drops and filling gaps. [Track lock passes](https://github.com/moq-dev/moq/pull/11546)
measures the remaining contention against a fixed revision of `main` after
both features shipped.

All runs on `fedora` (32 CPUs, shared: one-minute load 24 to 66), `release`
at [ca3b801a6c](https://github.com/moq-dev/moq/commit/ca3b801a6c), `main`
at [ba9c4c6533](https://github.com/moq-dev/moq/commit/ba9c4c6533). By owner,
in instructions per delivered frame
(`just bench-profile instructions <workload> 8 tokio-workers`, relay on CPUs
0-7, three alternating rounds; `chat` at load 27 to 35, `fanout` 25 to 60):

| Owner | `chat` release | `chat` main | `fanout` release | `fanout` main |
| --- | ---: | ---: | ---: | ---: |
| transport (QUIC, TLS, sockets) | 79.1k | 49.8k | 77.9k | 51.0k |
| session (`moq_net` protocol, `kio`) | 57.7k | 49.5k | 64.8k | 66.1k |
| origin (`moq_net::model`) | 26.3k | 88.5k | 29.2k | 102.4k |
| total | 163.2k | 187.8k (+15%) | 171.9k | 219.4k (+28%) |

- **The lock.** In `chat`, futex syscalls rose from 2.4k to 19.7k
  instructions per frame and user-side lock and unlock from 32.4k to 39.6k,
  the whole net growth; cycles per frame rose 25%. In `fanout`, futex rose
  from 12.6k to 33.8k and lock and unlock from 35.0k to 46.7k, most of it.
  On `main`, nearly every contended acquire is the track's (`TrackState`),
  from the drop poll, its miss judgement, the drift edge, and the read path.
- **The passes.** Each subscriber's track side runs three passes per group
  (its arrival, the pass after serving it, its finish), forwarding drops five
  times and judging misses six (callgrind, `just bench-fanout`, `session` at
  512 subscribers). The forward-drop path is 56k instructions per frame in
  `chat` and 65k in `fanout`, 30% of `main`'s relay in each.
- **Workers.** Futex instructions per frame in `chat` on `main` were 3.2k at
  2 workers and 8.7k at 8 in one run (load 31 to 66), against 2.3k for
  `release` at both.

With the fix, alternating rounds of the same count:

| | release | main | main with the fix |
| --- | ---: | ---: | ---: |
| `chat` instructions per frame (4 rounds, load 24 to 53) | 161.2k | 164.8k | 164.0k |
| `chat` futex instructions per frame | 2.3k | 8.5k | 4.7k |
| `fanout` instructions per frame (3 rounds, load 25 to 60) | 170.7k | 219.7k | 218.7k |
| `fanout` futex instructions per frame | 12.6k | 33.8k | 32.9k |

The fix halves `chat`'s futex cost and barely moves `fanout`'s, whose 64
subscribers per track contend in the passes themselves.

Median relay CPU per delivered frame from `just bench-relay <base> quic`
(the default shared runtime), with the range of paired changes:

| Workload | main to the fix (5 rounds) | release to the fix (5 rounds) |
| --- | --- | --- |
| `chat` | -11.5% (-31.8 to +1.6) | +8.7% (-5.3 to +25.3) |
| `fanout` | +4.1% (-10.1 to +18.5) | +18.8% (-6.8 to +38.2) |
| `video` | 0.0% (-14.3 to +17.3) | -15.2% (-36.3 to -12.5) |

Four of five `chat` pairs read the fix lower than `main`; the first column
also kept the spare chunk of sent packets below, about 0.4% of a `chat`
frame. Against `release`, two of the fix's `chat` rounds delivered below the
offered 20,000 frames/s in the window; the three at the offered rate read
+8.7%, +22.1%, and +25.3%. The fix lost 0.3% to 1.1% of `chat`'s groups
over each run's lifetime, all during the startup ramp, and `release` none.
Earlier runs in the same session saw `main` lose up to 11.9% there, with the
window still draining the backlog, which read the largest CPU per frame of
any pair. [Chat startup loss](#chat-startup-loss-2026-11-27) explains that loss.

The transport lead was measured and not taken. A connection with every packet
acknowledged before it sends the next frees its 8 KiB chunk of sent packets
and allocates another per packet
([moq-dev/moq#6936](https://github.com/moq-dev/moq/pull/6936)). Keeping one
spare chunk cut that from 803 to 200 instructions per packet (jemalloc),
about 0.4% of a `chat` frame, but holds 8 KiB on every idle connection (16
MiB across `chat`'s 2,001), so the memory finding above outweighs it.

## Final relay pairing (2026-11-05)

The remaining fanout check passes: main uses less relay CPU in all seven
alternating pairs, with a median change of -17.6% (MAD 3.6 percentage points,
range -27.5% to -13.1%). The high-CPU mode from October did not recur.
The earlier intentional feature costs below remain accepted; no behavior was
changed to obtain this result, and nothing was backported to release.

[Machine-readable evidence](https://github.com/moq-dev/moq/blob/cb98f74a00/.github/release-perf.json) retains metadata, workload
configurations, execution order, all 42 cell summaries, and the comparator's
three reports. The source was [56d7989c78](https://github.com/moq-dev/moq/commit/56d7989c78a107e0cb72487c43006495005c27a3),
paired against release [dc3478a863](https://github.com/moq-dev/moq/commit/dc3478a863d8aab42afaae8d40c3b84794ae4a4b).
Raw logs, process samples and the harness snapshot were captured in the measuring
checkout's disposable `.tmp/bench/run.87XzvK`; they are not durably retained.
The linked JSON is the portable evidence.

The established harness ran on `desktop`, pinned to its eight performance
CPUs (0-7), under the host benchmark lock and `quest gate`. Both sides used
the release profile, default features and the same current generator and
sampler. The host was shared, not idle: `/proc/loadavg` at entry was
`10.84 10.75 12.09`. Four additional manual snapshots taken alongside the run
had 1-minute values of 11.09, 6.39, 4.89 and 8.47 (range 4.89 to 11.09).
They are not aligned to individual cells and do not establish that each
measurement window was quiet. All snapshots are retained in the evidence.
The CPU sign holds in every pair despite that changing load.

Reproduce from the recorded main source in a detached checkout. The clean
environment avoids inheriting obsolete variables from a session opened before
the shell fix; the recorded revision already includes that fix:

```bash
git switch --detach 56d7989c78a107e0cb72487c43006495005c27a3
nix develop --ignore-environment --keep HOME --keep USER --keep XDG_RUNTIME_DIR \
  --command quest gate bash -c \
  'BENCH_ARTIFACTS="$PWD/.tmp/bench" BENCH_RUNTIME_ROUNDS=7 just bench-relay dc3478a863d8aab42afaae8d40c3b84794ae4a4b quic'
```

The first attempts failed before measurements because `MOQ_QUEST` reached
the load generator. [moq-dev/moq#7979](https://github.com/moq-dev/moq/pull/7979)
fixed the shell; the successful run uses that fix without changing the
binary's environment validation.

| Round | Release CPU (cores) | Main CPU (cores) | Change |
|---|---|---|---|
| 1 | 0.04789 | 0.03989 | -16.7% |
| 2 | 0.04595 | 0.03992 | -13.1% |
| 3 | 0.04595 | 0.03329 | -27.5% |
| 4 | 0.04197 | 0.03326 | -20.7% |
| 5 | 0.04592 | 0.03785 | -17.6% |
| 6 | 0.04608 | 0.03603 | -21.8% |
| 7 | 0.04407 | 0.03790 | -14.0% |

Both sides delivered about 640 frames/s: paired throughput deltas ranged
from -0.042% to +0.020%. Lifetime p99 latency differed by -0.28% to +1.21%.
Lifetime loss varied in both directions; the evidence retains every value,
and no loss improvement is claimed. CPU and throughput use the harness's
aligned final five-second windows; latency and loss are lifetime statistics.
Video and chat controls also used less relay CPU in every pair (median
-26.8% and -27.6%). Video delivery varied, so this is not a normalized video
efficiency claim. The browser and sparse rows were already settled and were
not repeated.

## Accepted decisions and earlier measurements

Decided 2026-10-21, when planning from a paired comparison of `release`
(`0c56e5b4e`, which included the bench backport
[moq-dev/moq#6103](https://github.com/moq-dev/moq/pull/6103)) against `main`
(`8b0d9952f`). The run used 811 paired Criterion cases, three alternating
confirmation rounds for the largest moves, JS on bun, and the relay load
harness. It ran on a shared 8-core host, so a small wall-time change may be
noise.

- The epic gated this cut because `main` must not ship slower than `release`
  without a decision. It completed on 2026-11-05; see Final relay pairing.
- In scope: the five cases that held through confirmation, plus the large
  screen-only moves. The screen-only moves are re-measured with callgrind
  instruction counts, and any that hold are fixed.
- Only accidental cost is fixed. Cost from an intended feature is accepted,
  and the reason is recorded here.
- The IETF `/fetch` rows of `session_delivery_group_cost` are accepted and
  dropped from release pairing. They measure different work on each branch:
  release's bare track handle opened a live SUBSCRIBE, while main sends a real
  FETCH per viewer ([moq-dev/moq#5820](https://github.com/moq-dev/moq/pull/5820) made
  handles lazy, and [moq-dev/moq#4974](https://github.com/moq-dev/moq/pull/4974) added
  fetch-only demand). The lite `/fetch` cost was real: a relay sent one
  upstream FETCH per group, but revived the parked logical track for every
  viewer's FETCH. [moq-dev/moq#6286](https://github.com/moq-dev/moq/pull/6286) serves a
  whole cached group from the parked copy instead, cutting 12 to 19% of the
  instructions per viewer where viewers share a group. The rest of the gap to
  a viewer that holds a query is accepted: each viewer's own fetch of a group
  it lacks revives its logical track, so the open group keeps its route and
  fails over mid-read, and its copy releases the route's demand once idle.
- `stats/session-report` is accepted at O(live sessions), after a cheap fix.
  Per-label payload bytes ([moq-dev/moq#5731](https://github.com/moq-dev/moq/pull/5731))
  match payload billing per label, such as per signing key. After removing
  redundant row locking and live-session CAS, three alternating measurements
  give 52.2 us for 10,000 sessions without wires and 388.4 us with one real
  transport wire each. A once-per-second drain uses about 0.04% of a core
  with those wires; the earlier under-0.01% estimate omitted their walk.
  This remaining per-session and per-connection sampling is accepted. Deleting
  per-label bytes was rejected.
- `track_gc/idle` is accepted at about 20 ns, flat across track counts, after
  [moq-dev/moq#6291](https://github.com/moq-dev/moq/pull/6291) skipped the clock read
  with no wall deadline and reused the bench's waiter (36.7 ns before). The
  remaining ~8 ns over release's 11.6 ns is the lock and driver registration
  that the wall-clock aging from
  [moq-dev/moq#5548](https://github.com/moq-dev/moq/pull/5548) needs. An earliest-deadline
  atomic cannot prove a replacement driver is registered, and a lock-free
  notification primitive is not worth ~8 ns.
- `track_gap_flush` is accepted at O(log gaps + retired entries) per shared
  successor, after [moq-dev/moq#6287](https://github.com/moq-dev/moq/pull/6287) indexed
  the gap ledger and retired a shared verdict's gaps with one split. Each
  retired entry must be freed exactly once, so the batch is already amortized
  optimal; a representation that hides that reclamation would widen scope for
  no measured benefit. Sparse arrivals cost O(log gaps) amortized, and at 4096
  gaps flush, read, and expiry instructions fell 80 to 95%.
- The mux exports' and Annex B import's fixed cost per broadcast is accepted.
  It publishes required output: a per-track timeline and an immediately
  completed catalog record. Their cold DEFLATE state is most of it (81% of a
  one-frame import's instructions are its zero-fill), and the encoders already
  build that state lazily on first use. It is paid once per broadcast: the
  import ratio falls from 3.97x at one frame to 1.49x at 64. TS export's
  growth with track count is its T-STD schedule (see the final run).
- The model's remaining per-group and per-frame cost is accepted, after
  [moq-dev/moq#6294](https://github.com/moq-dev/moq/pull/6294) cut the
  accidental part (a second track upgrade per first frame, a 128-bit division
  per buffered datagram on join, and draining empty waiter lists on every
  write). What remains pays for features: the arrival stamp each frame reads
  from the clock ([moq-dev/moq#6249](https://github.com/moq-dev/moq/pull/6249)), largest
  notifications ([moq-dev/moq#5725](https://github.com/moq-dev/moq/pull/5725)), the
  rewind check and starts index each first frame fills
  ([moq-dev/moq#5803](https://github.com/moq-dev/moq/pull/5803),
  [moq-dev/moq#6074](https://github.com/moq-dev/moq/pull/6074)), indexed expiry wakes,
  the bounded wall-clock expiry scan per append, and a subscriber's ranges and
  datagram max delay ([moq-dev/moq#5195](https://github.com/moq-dev/moq/pull/5195)).
  None of it grows with the sweeps. `track_stamp_groups/sparse` stays highest
  at 4.4x, because release's first frame skipped nearly all of that work.
- Session delivery is accepted at 1.28x to 1.77x in instructions. It is the
  per-group and per-frame cost above on every hop, measured through the
  flow-controlled mock transport
  ([moq-dev/moq#5530](https://github.com/moq-dev/moq/pull/5530)) that release's harness
  lacked.

### Release as a baseline

`release` lacks many of the features the backported benches exercise:
per-reader delivery records, wall-clock aging, the gap ledger, rewind checks,
and epochs. So a ratio against `release` shows where to look, not what to fix.
Main's own sweeps over a size parameter are the better regression signal: a
cost that grows with the sweep is accidental, while a flat per-operation cost
usually pays for a feature.

### Confirmed (three rounds, ratio is main / release)

| Bench | release | main | Ratio | Owner |
|---|---|---|---|---|
| `track_gap_flush/4096` | 5.7 us | 551 us | 96x | accepted (above) |
| `track_gap_flush/512` | 1.8 us | 48 us | 27x | accepted (above) |
| `track_gap_flush/64` | 1.5 us | 6.2 us | 4.1x | accepted (above) |
| `stats/session-report/1000x10` | 11.0 us | 86.8 us | 7.9x | accepted (above) |
| `track_gc/idle/16384` | 11.6 ns | 73.7 ns | 6.3x | accepted (above) |
| `origin/resume_overlap/sequence/1r_64g_32c` | 93 us | 426 us | 4.6x | fixed in [moq-dev/moq#6292](https://github.com/moq-dev/moq/pull/6292) |
| `session_delivery_group_cost/moq-transport-22/.../viewers=64/.../fetch` | 1.19 ms | 3.86 ms | 3.2x | accepted (above) |
| `group_write_frames/single/8192` | 424 us | 486 us | 1.17x | accepted (above) |

Main is much faster on subscriber churn, joins, range demand, and idle
sessions (by 100x to 3000x). The relay load test used 21% less CPU on video
and 12% less on fanout, with the same delivery.

### Screen only, re-measured

Re-measured on 2026-10-22 with callgrind instructions per operation, release
rebuilt under main's dev shell with fat LTO. Ratios are main over release;
the moq-net and kio rows include the fixes above.

| Bench | Screen | Instructions | Owner |
|---|---|---|---|
| `container-export/ts/4x1`, `mkv/4x1` | 4.7x, 3.9x | 1.70x, 1.59x | accepted (above) |
| `annexb-import`, 1 and 64 frames | median 2.1x | 3.97x, 1.49x | accepted (above) |
| `track_stamp_groups/append/64`, `sparse/64` | median 2.7x | 2.21x, 4.43x | accepted (above) |
| `track_parallel_write/1` | 1.6x | 1.99x | accepted (above) |
| `track_fanout_frame/1` | 1.42x | 1.86x | accepted (above) |
| `track_empty_run/{fresh/1,stale/8}/512` | median 1.36x | 1.53x | accepted (above) |
| `track_datagram_subscriber_join/0d/1`, `64d/64` | median 2.3x | 2.12x, 3.55x | accepted (above) |
| `track_sparse_read/timed/4096` | 4.3x | | fixed in [moq-dev/moq#6287](https://github.com/moq-dev/moq/pull/6287), regressed again (final run) |
| `origin/announce_duplicate`, `1d_1s` to `240d_240s` | 4.3x | 1.06x to 1.16x | noise |
| `session_delivery_{relays,paced,scale}` | 1.43x to 1.56x | 1.28x to 1.77x | accepted (above) |
| moq-stats `aggregate`, live=16, departed=4096 | 2.1x | 1.05x | noise |
| kio `contended_{notify,log}`, 16 threads | 4x to 5x | wall 1.04x to 1.15x | noise |
| JS `net/bench/frames.ts` on bun | 1.2x to 2.2x | | accepted (below) |

The kio contention benches spin across threads, so instructions don't measure
them; the row is the least loaded of three alternating wall-time rounds, and
later rounds swung both ways.

JS `net/bench/frames.ts` on bun had lite rows at 1.2 to 1.3x and IETF rows at
1.3 to 2.2x. Fixed in Chromium:
[moq-dev/moq#6296](https://github.com/moq-dev/moq/pull/6296) removed a retained-history
scan, and [moq-dev/moq#6479](https://github.com/moq-dev/moq/pull/6479) stopped
releasing a finished stream's reader lock, which built a `TypeError` per
group stream. Every row then sits within the A/A spread of release.
The group write/read microbench stays 3 to 12% above release against an
A/A of 3 to 8% on the same host. Decided 2026-10-23 (maintainer): browser
parity accepted on this evidence; the 2026-10-25 run confirmed it.

### Final run (2026-10-25)

`release` (`3db33f6715`) against `main` (`018f1c46e5`): 1,019 paired
Criterion cases, three relay load pairings, and nine Chromium frame rounds
with an A/A pair, at host load 20 to 60. Each slower case was re-run in
alternating rounds and counted in callgrind instructions.

Fixed in [moq-dev/moq#6784](https://github.com/moq-dev/moq/pull/6784):

- The MKV and FLV exports rebuilt the jitter clock's expected track set on
  every frame; they now set it once per catalog update.
  `container-export/mkv/16x64` went from 27.1M to 17.6M instructions (2.27x to
  1.47x release, flat across the sweep), `flv/16x64` 14.5M to 12.9M.
- The TS export and its T-STD schedule hash PIDs with FxHash:
  `container-export/ts/16x64` 30.8M to 25.5M (2.70x to 2.24x).
- Benches that broke since release now run: the moq-mux catalog bench caps its
  renditions, the relay auth bench reads its observed state directly, moq-stats
  `producer_tick` skips tiers above one at 50,000 paths, and `bench/run.sh`
  skips targets that are not Criterion.

Accepted, flat per operation:

- e2ee `protect` is 1.5x release on grouped frames and 1.21x on datagrams. The
  crypto is unchanged; the rest is the per-group model cost accepted above.
  Both branches expand the AES-GCM key on every frame, about a quarter of
  `protect`, which the [performance audit](/quest/0.24/audit-perf.md) owns.
- gst `moqsink/eos` is +12% instructions per event, from
  [moq-dev/moq#5512](https://github.com/moq-dev/moq/pull/5512) and the gstreamer-rs 0.25
  bump in [moq-dev/moq#6169](https://github.com/moq-dev/moq/pull/6169).
- `group_write_frames` (1.67x) and `track_stamp_groups/sparse` (1.48x, down
  from 4.4x) are the per-frame and per-group costs accepted above, as are the
  session join, burst, and delivery families (1.2x to 1.76x).
  `session_dash_relays` is the same per-track cost: 1.50x instructions at 768
  tracks over 2 or 3 relays, and 0.63x over 33 relays, so it falls with relay
  count. The import fixed costs above (`annexb-import`, `cmaf-import` at one
  frame) and the IETF `/fetch` delivery rows also reappear unchanged.
- The TS export still grows with track count (1.50x at `1x1` to 2.24x at
  `16x64`). The T-STD schedule scans and sorts every queued unit per PCR slot,
  which the [performance audit](/quest/0.24/audit-perf.md) owns.

Noise: `frame_recv/upfront/size=262144/streams=64` is 3 to 4x in wall time at
0.96x instructions. Its 1.6M page faults (against 192k) are glibc returning
the freed 256 KiB buffers between iterations; with
`GLIBC_TUNABLES=glibc.malloc.mmap_threshold=1048576:glibc.malloc.trim_threshold=1073741824`
both sides fault 4.6k times and time the same, and the relay runs jemalloc.
`session_idle` IETF at 1024 sessions, `origin/resume_overlap`,
`origin/retire`, `origin/reprice_duplicate` (0.55x instructions), kio
`contended_notify`, and moq-stats `producer/merge` are at parity in
alternating rounds or instructions.

Relay load: video used 7.8% less relay CPU with the same delivery. Fanout used
16.4% more, but its paired deltas were -1.5%, +16.4%, and +26.1% (MAD 9.7%)
at load 25, and the 2026-10-21 run measured 12% less, so it needs a quiet
re-run. Browser frames: lite rows 1.09 to 1.14x and IETF 0.95x, the same as
`main` at the 2026-10-23 decision (1.13x lite).

Decided 2026-10-25 (maintainer), in
[moq-dev/moq#6784](https://github.com/moq-dev/moq/pull/6784):

- The sparse read slope from
  [dynamic range requests](https://github.com/moq-dev/moq/pull/6171) blocks
  the cut; [moq-dev/moq#6921](https://github.com/moq-dev/moq/pull/6921)
  flattened it.
- The TS schedule's growth is left to the
  [performance audit](/quest/0.24/audit-perf.md); it does not block the cut.
- ✅ Completed 2026-11-05 (see Final relay pairing): re-run the relay fanout pairing on a
  quiet host, recording `/proc/loadavg`, with
  `BENCH_ARTIFACTS=<scratch> just bench origin/release` (it also re-checks
  the sparse rows). Fix it if the relay
  CPU still rises with consistent sign; otherwise this epic is done.

### Re-run (2026-10-30)

`release` (`de0a2b0534`) against `main` (`7c8e255304`). The host was shared
with other agents: 1-minute load 11 to 29 on 24 cores. Rather than the full
`just bench origin/release`, this run paired only the relay workloads (the
tail of `bench/run.sh`, seven alternating rounds) and `track_sparse_read`
(three alternating rounds). Release's `track` bench has no `async` feature, so
`run.sh --criterion` cannot build both sides with one set of arguments.

Relay fanout is bimodal on `main`. Release's relay used 0.062 to 0.082 cores
in all seven rounds. Main's used 0.062 to 0.072 in three rounds and 0.157 to
0.241 in four, with the same delivery (640 frames/s, p99 within 2%). The
comparator calls the sign mixed (paired deltas -15% to +218%, median +119%),
but the high runs share a mechanism. In them, 21 to 24 Tokio workers are busy
and the relay makes 9,400 to 12,600 voluntary context switches/s, against 2
to 6 busy workers and 400 to 1,300 switches/s otherwise. Release never
exceeded 4 busy workers or 2,800 switches/s. Eight CPU-profiled runs of
`main` reproduced it in five. In a high run, 54% of samples end in a syscall
(3 of 227 in a low run). Most are futex waits on the track's shared
`kio::Lock`, taken by every subscriber's `read` in
`poll_recv_next → poll_peek_group` and
`poll_forward_drop → poll_drop`, plus the wakes that follow. When the 64
subscriber tasks land on many workers, every frame makes them contend that
one lock; packed onto a few workers, they never contend. Video used 9.7% less
CPU (MAD 7.1%), with 1.4% more frames delivered.

`track_sparse_read/timed` is flat now that
[moq-dev/moq#6921](https://github.com/moq-dev/moq/pull/6921) has landed:
release 2.42, 2.49, 2.64 us and main 5.33, 5.98, 6.42 us at 16, 256, 4096
gaps (medians of three rounds). From 16 to 4096 gaps, main grows 20% and
release 9%. The 2.2 to 2.4x gap is per iteration, not per gap. Each iteration
creates, writes, finishes, and receives two groups, so this is the per-group
model cost accepted above.

Decided 2026-10-30 (maintainer), in
[moq-dev/moq#7299](https://github.com/moq-dev/moq/pull/7299):

- The sparse rows are accepted as that per-group model cost.
- The fanout mode is accidental and is fixed before the cut, in
  [moq-dev/moq#7493](https://github.com/moq-dev/moq/pull/7493).

That fix cut the shared track lock from about 155 acquisitions per delivered
group to 34 (release takes 31), counted on one worker. Most were the
logical-track reader re-reading every copy's end, the retention edge, and a
probe's fills on each of several reads per wake, plus a whole track walk on
every group machine's wake. Its own pairing, 14 alternating rounds at load 7
to 28, found no high-mode round on either side: relay CPU 0.066 to 0.090 cores
against release's 0.062 to 0.104, with mixed-sign paired deltas inside
release's own spread, and 5 to 36% fewer user-space instructions than release
in every round. The remaining re-pair completed on 2026-11-05 (see Final relay
pairing), with the shared host load disclosed.

Decided 2026-11-01 (maintainer), in
[moq-dev/moq#7493](https://github.com/moq-dev/moq/pull/7493): ✅ the new
`session_fanout_threads` Criterion case joins the release pairing through a
bench-only backport to `release`, merged in
[moq-dev/moq#7698](https://github.com/moq-dev/moq/pull/7698). Bench-only
backports are allowed from now on.

Decided 2026-11-03 (maintainer), in
[moq-dev/moq#7605](https://github.com/moq-dev/moq/pull/7605): these flat
per-group costs of the relay's chat fan-out are accepted as the features they
pay for. Each is instructions per delivered group at 512 subscribers through
the track model, counted by `just bench-fanout` against the merge's parent:

- Per-reader ranges and time anchors
  ([moq-dev/moq#5929](https://github.com/moq-dev/moq/pull/5929)): +902 when
  it landed. moq-dev/moq#7605 took back 351 of the window reads it and
  [moq-dev/moq#7542](https://github.com/moq-dev/moq/pull/7542) left on every
  peek; what remains reads each reader's window and drift edge.
- A subscriber reads only its ranges' frames
  ([moq-dev/moq#6129](https://github.com/moq-dev/moq/pull/6129)): +183.
- Public ingest ([moq-dev/moq#6111](https://github.com/moq-dev/moq/pull/6111)):
  +200.
- Compressed tracks ([moq-dev/moq#5928](https://github.com/moq-dev/moq/pull/5928)):
  +33.
- Closing the relay demand gaps
  ([moq-dev/moq#7052](https://github.com/moq-dev/moq/pull/7052)): +365.
- Bounded reads end through routes
  ([moq-dev/moq#7625](https://github.com/moq-dev/moq/pull/7625)): +275, and
  +450 per group through the in-process session.

The first four were counted with frame pointers forced and the last two
without, so compare each only with its own parent. None grows with
subscribers.

Re-measured on `main` with the probe fast path, as that decision asked, and
accepted under it (see the
[report](/.github/relay-cpu-bisect.md#the-ranged-reads-session-cost-on-main)),
per delivered group at 512 subscribers through the in-process session:

- Filling linearly in range count and span
  ([moq-dev/moq#6995](https://github.com/moq-dev/moq/pull/6995)): +3,288
  when it landed, mostly the live index's walk, which the drift edge reads on
  every poll. The fast path never reached it; walking it through one branch
  took back 891 (session) and 270 (model). What remains looks up the live
  groups apart from fetched backfill, which keeps backfill out of every
  search for live content.
- Layered windows
  ([moq-dev/moq#7542](https://github.com/moq-dev/moq/pull/7542)): +3,049
  when it landed, the window queries `runs::Layered::first` and `last`. They
  cost 2,117 on `main`, about 40 queries per delivery at about 50
  instructions each: per-reader windows answered by search, not a walk.

In-tree qmux ([moq-dev/moq#6231](https://github.com/moq-dev/moq/pull/6231))
and receive leases ([moq-dev/moq#5878](https://github.com/moq-dev/moq/pull/5878))
add no measurable relay cost on chat over io\_uring, each against its parent
on the quiet test host, so neither needs accepting.

Public ingest ([moq-dev/moq#6111](https://github.com/moq-dev/moq/pull/6111))
cost the relay +10.5k per frame on chat over io\_uring, far above the model's
+200, because each viewer's read now reaches a group before its first frame.
Decided 2026-11-05 (maintainer): cut what a live read pays for nothing.
[moq-dev/moq#7874](https://github.com/moq-dev/moq/pull/7874) took 3,729 per
delivered group off the in-process session at 512 subscribers (110,581 to
106,852, -3.4%): a blocked read asks the reader's budget only once a group
landed above it, and the forward-drop poll skips judging copies with nothing
to report and re-probing right after a receive. What remains of each viewer's
live read is accepted, per delivered group through the session (see the
[report](/.github/relay-cpu-bisect.md#public-ingests-per-viewer-read-on-main)):

- The forward-drop poll's probe, about 3.5k over three polls a group, and the
  receive's, about 3.5k over three: each wake of the track side checks for
  groups the reader missed before taking or parking.
- The expiry checks of a read blocked before its group's first frame and of a
  group waiting for stream credit, 0.9k: each parks on the next landing so a
  stalled group expires.

## Related

- [Performance audit](/quest/0.24/audit-perf.md) - compares nightly to nightly; this report compares main to release
