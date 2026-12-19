# Mixed live and bulk cache

Bulk 1:1 byte streams share a relay chain's cache pool with a 4K live fanout,
once with an ample edge pool and once with a pool tighter than the live tails it
holds, to show the tiered live-group cache keeps live media serving:

```text
moq-bench (live fanout, 3 origin viewers) ─┐
moq-bench (bulk publishers)                ├─> origin relay ─> edge relay ─┬─> moq-bench (3 live viewers)
                                           │                               ├─> moq-bench (late live joiners)
                                           │                               └─> moq-bench (one reader per bulk track)
```

## Running

```bash
just test mixed-cache
just test mixed-cache --scenario tight --tight 16MiB --seconds 90
```

Every process is pinned to `MIXED_CPUS` (cores `0-7` by default) so the run
leaves the rest of a shared host alone. It builds `moq-relay` and `moq-bench`
under `MIXED_PROFILE` (`release`), or takes `RELAY_BIN` and `BENCH_BIN`. Each
run writes its directory under `.tmp/harness/` with every log, the bench JSONL,
the relays' sampled cache gauges (`metrics.jsonl`), and `report.json`. A failing
run keeps it; a passing one deletes it unless run with `HARNESS_KEEP=1`:

```bash
HARNESS_KEEP=1 just test mixed-cache
```

## The workload

- **Live**: one `moq-bench --fanout` broadcast at 60 fps of 42 kB frames
  (about 20 Mbit/s) in two-second groups, read by three viewers on the origin and
  three on the edge from the start, and by eight late joiners on the edge that
  arrive one by one after warm-up, each landing somewhere different in a group.
- **Bulk**: four tracks of 64 KiB frames in 32 MiB groups at 160 fps (about
  84 Mbit/s each), each read by exactly one subscriber on the edge, standing in
  for TCP over `moq-socket` until that exists.
- **Pools**: the origin always has 4 GiB. The edge has 4 GiB in the `ample` run
  and 24 MiB in the `tight` run, below the live tails it holds: one 5 MB live
  group plus four bulk groups of up to 32 MiB each.

## What it reports

Each bench process dials from a port the run reserved for it (`roles.json`), which names its
sessions in the relays' logs. Per scenario, `report.json` holds:

- **Viewers** (`live.origin`, `live.edge`, `live.joiners`) and **bulk**, from `moq-bench`'s
  JSONL and its `moq_bench::arrivals` debug lines: whether every subscription read a whole
  group at once (`ready`) and the fewest established from then until shutdown
  (`established_min`), groups lost over the whole run, groups given up or failed before a
  subscription's first frame (`lost_before_first_frame`), stalls (gaps over 100 ms between
  two frames of one subscription) after warm-up, or from its first frame for a joiner, and
  every subscription's time to first frame (`first_frame_ms`) and the group it came from
  (`first_groups`). For the steady viewers it also holds nearest-rank latency percentiles,
  and for them and bulk the receive rate after warm-up.
- **Pools**: each relay's mean and peak cache `used` (MiB) and `pinned` (bytes) and its
  capacity, from `/metrics`, and its media rates (`subscriber` taken in from upstream,
  `publisher` sent on).
- **Relay events** (`edge`, `origin`), from the relays' `moq_net::cache` debug events:
  - `boards`, by bench process: shed frames a reader boarded (`board_wait` asking a flight,
    `board_flight` and `board_copy` riding one already there, `board_none` finding none),
    `warm_starts` (boarding where a warm head ends), `reflights` (a flight shed a frame its
    rider had yet to take), `shed_unread` (a cached copy shed a frame mid-group its reader had
    yet to take), flights started or joined, and `refresh_requests`.
  - `joiner_first_start`: how each joiner session started the first group the relay served it,
    which it reads first since `moq-bench` reads in key order: `cache` from a cached copy
    whole, `warm` boarding where a kept warm head ended, or `frame N` boarding a flight at
    frame N (frame 0 once the warm head was gone too). `joiner_first_groups` holds those
    groups, which must match the joiners' `first_groups`.
  - `shed_mib`, by the kind of track the relay served from each cache account to a bench
    process (`live` or `bulk`, else `unknown`, such as the origin's bulk tracks, which only the
    edge reads): what debt payments freed, by tier (Tier 3 what every
    reader took, Tier 2 what only the fastest took, `cold` whole groups, `flights` a flight's
    front, `warm` warm heads), and `pool_mib_at_unread_shed`, the pool's median usage when a
    payment shed Tier 2 or a flight's front.

Every viewer reads with a four-second budget: a viewer starts up to its budget behind
live, at the start of a group up to two seconds older still, so a two-second budget can skip
a group during its own catch-up, which says nothing about the cache. The bulk reader's
budget outlasts the run, as a byte stream never skips. A lost group is therefore one the
relay failed. The run fails when a measurement is missing, a bench process never establishes
every subscription or one drops before shutdown, any viewer, joiner, or bulk reader loses a
group or gives one up before its first frame, a joiner never sees a frame or its first frame
takes longer than the two-second group it joined, or the joiners' first groups do not match
the groups the edge first served them. It does not judge the shed tiers: under the tight pool
the live track sheds unread bytes (below), which [#11121](https://github.com/moq-dev/moq/issues/11121)
owns.
`moq-bench` tracks never opt into refresh, so refresh requests stay zero here.

## Measured

On 2026-12-16, on `azure-x64` pinned to eight cores, 60 s per scenario judged after 15 s:

| | ample (4 GiB edge) | tight (24 MiB edge) |
| --- | --- | --- |
| Groups lost (origin viewers, edge viewers, joiners, bulk) | 0, 0, 0, 0 | 0, 0, 0, 0 |
| Groups lost before a first frame, subscriptions dropped | 0, 0 | 0, 0 |
| Stalls over 100 ms (all viewers, bulk) | 0, 0 | 0, 0 |
| Live latency p99 (origin, edge) | 3, 5 ms | 4, 5 ms |
| First frame: origin viewers, edge viewers | 2, 16-60 ms | 1-3, 10-65 ms |
| First frame: joiners (median, max) | 31.5, 38 ms | 18.5, 27 ms |
| Joiners' first group: cached copy, warm head's end, flight from frame 0 | 8, 0, 0 | 0, 7, 1 |
| Bulk receive rate | 335.5 Mbit/s | 335.5 Mbit/s |
| Edge pool used (mean, peak), pinned peak | 1495, 2206 MiB, 8 KiB | 23.6, 25.0 MiB, 72 KiB |
| Origin pool used (mean), pinned | 1565 MiB, 270 MiB | 1409 MiB, 270 MiB |
| Edge media taken from upstream | 355.0 Mbit/s | 381.8 Mbit/s |
| Edge shed, bulk tracks: Tier 3, Tier 2, cold, flights | none | 2121, 7.5, 213, 24.9 MiB |
| Edge shed, live track: Tier 3, Tier 2, cold, flights | none | 82.3, 7.2, 33.1, 126.7 MiB |
| Joiners' flights started, re-flights | 0, 0 | 91, 68 |
| Unread frames a cached copy shed mid-group (edge viewers, joiners) | 0, 0 | 13, 16 |

Under the tight pool the edge held its 24 MiB target, pinning at most 72 KiB (an in-flight
frame or two). Bulk kept its full rate, mostly by shedding what its reader took (Tier 3). No
viewer or bulk reader lost a group or stalled, and every joiner saw its first frame within
27 ms: seven boarded a flight where the kept warm head of their first group ended, and one
boarded one from frame 0 once Tier 1 had dropped that group's warm head too. With the ample
pool every joiner read its first group whole from the cache. The origin's 270 MiB pinned is the
five-second floor it keeps behind each track its clients publish (about 340 Mbit/s for 5 s).

Live groups still lost bytes their readers had yet to take, though no viewer saw it as a
loss or a stall:

- **Cross-track inversion.** Pool debt is charged to each track by what it writes, and each
  track pays from its own groups (`rs/moq-net/src/model/cache.rs`, module docs). With the pool
  at its 24 MiB target (its median at those payments), the live track paid part of its share
  from Tier 2 (7.2 MiB) and cached copies shed frames mid-group a viewer had yet to read, 29
  times in the run, so the viewer boarded a flight the others then shared. The bulk tracks, at
  the same pool level, shed 2.1 GiB of Tier 3. This is the inversion
  [moq-dev/moq#11121](https://github.com/moq-dev/moq/issues/11121) owns.
- **Re-flights.** A flight fills from the origin at network speed, faster than its rider
  reads, and the flight's own writes owe the debt. With little else on the live track left to
  shed, it pays from the flight's front (127 MiB) before the rider takes it, so the rider
  boards another flight for the same frames: 68 of the 91 flights the joiners started. With
  the joiners' ordinary catch-up flights, the edge took 27 Mbit/s (8%) more from upstream
  than with the ample pool ([moq-dev/moq#12374](https://github.com/moq-dev/moq/issues/12374)).
