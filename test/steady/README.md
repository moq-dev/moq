# Steady broadcast memory

One live broadcast through the TS passthrough chain, run until warm-up is long
past, failing when any process's memory keeps growing:

```text
ffmpeg (live, every frame an IDR) | moq import ts --passthrough -> moq-relay
    -> moq export ts --passthrough > /dev/null
```

The passthrough cuts a group at each random access point, so 60 frames a second
is 60 groups a second: ten minutes of the run is ten hours of a broadcast that
cuts a group a second. Growth that scales with groups shows in minutes.

## Running

```bash
just test steady
just test steady --version moq-lite-06 --seconds 1200 --fps 120
just test steady --semantic [--revision-period 25]
```

It runs the chain over lite-07, then again over lite-06, which clients still
negotiate by default; `--version` picks one.

`--semantic` runs the demultiplexing chain instead:

```text
ffmpeg (live, every frame an IDR, with AAC) | revise.py | moq import ts -> moq-relay
    -> moq export ts > /dev/null
```

Every 10 s of program clock (`--revision-period`), [`revise.py`](revise.py) moves the PMT to its next
version, which lists an empty asynchronous KLV stream or drops it again, and the
SDT to its next, which renames the service. The import's per-stream state, the
catalog, and the export's PSI therefore turn over all run long. The source's
multiplex is CBR (2 Mb/s, the video 1.2 Mb/s with CBR HRD), because the export of a
VBR one with a group per frame misses a decode deadline about 24 s in
([#12391](https://github.com/moq-dev/moq/issues/12391)). It runs lite-07 twice: on
`jemalloc`, judged as below, then on the system allocator (`--allocator system`),
judged on VmRSS.

It builds `moq-relay` and `moq-cli` with the `jemalloc` feature under the
`profiling` cargo profile, release code with line tables so heap dumps name
their stacks. `STEADY_PROFILE` picks another profile, and `RELAY_BIN` and
`MOQ_BIN` point at prebuilt binaries instead, which must have that feature (or none,
with `--allocator system`); since they carry one allocator, a semantic run given them
needs `--allocator`. A
failing run keeps its run directory; a passing run deletes it unless
`HARNESS_KEEP=1`.

## What it judges

Every `--interval` seconds, [`lib/growth.py`](../lib/growth.py) reads each
process's VmRSS and sends it SIGUSR1, which a `jemalloc` build answers by
logging its exact allocated and resident bytes (`moq_tokio::jemalloc`) and
dumping a heap profile. After `--warmup`, it fits each process's slope with the
Theil-Sen estimator, the median slope between every pair of samples, which
in-flight media swinging between samples barely moves. A process fails when its
allocated bytes grow faster than 32 bytes a group; the import must keep reading
and the export keep writing, so a stalled chain is no pass. Resident bytes and
VmRSS are recorded but not judged (see Sizing).

A system-allocator run has no heap to report, so `growth.py sample --rss-only`
skips the signal and its VmRSS is judged instead, at `PER_GROUP_RSS` bytes a group.
That catches growth that jemalloc's arenas would hide, and growth in the allocator
itself, at the cost of a looser bound.

A failing run's directory holds `samples.jsonl`, `report.json`, each process's
log, and `heap/<process>.<pid>.<seq>.i<n>.heap`. Diff the first dump after
warm-up against the last to see which stacks grew:

```bash
jeprof --text --base heap/relay.<pid>.<a>.heap bin/moq-relay heap/relay.<pid>.<b>.heap
```

## Sizing

Measured on 2026-11-25 with the `profiling` build, over moq-lite-07 at 60
groups a second. A seeded leak (the record fold from before
[moq-dev/moq#9579](https://github.com/moq-dev/moq/pull/9579)) was compared
with the fixed build. Each figure is the Theil-Sen slope of allocated bytes,
divided by the group rate:

| Window (s) | Fixed, worst process | Seeded leak, mildest process |
| ---------- | -------------------- | ---------------------------- |
| 180-600    | +22.7 B/group        | +75.1 B/group                |
| 300-900    | +9.3 B/group         | +73.0 B/group                |
| 600-1200   | +10.8 B/group        | +75.7 B/group                |
| 2400-3300  | +0.5 B/group         | (not run)                    |

The import's heap still climbs for its first ten minutes, so the shortest run
that keeps at least a twofold margin on both sides is 900 s judged after
300 s, failing at 32 B/group. Over an hour the fixed build levels off in
every process. Resident bytes and VmRSS can't separate the two at this length:
the leak's VmRSS slope ran +9 to +59 B/group over 300-900 s, while the fixed
relay's swung to +140 B/group over 180-600 s.

Over lite-06, measured on 2026-12-01 at 60 groups a second, every process
levels off too (300-900 s: import +14.6, relay -7.2, export -2.9 B/group).
Lite-06 has no `SUBSCRIBE_SKIP`, so the keys between groups arrive as drops,
which the export still reports as "media skipped upstream" on every group:
each group holds one durationless picture, so the reader has no step to prove
the boundary with. Lite-07 declares those keys skipped and logs none.

### Semantic chain

Measured on 2026-12-17 with the `profiling` build over lite-07, at 60 video
groups a second plus AAC's ten. Slopes run from 300 s to 900 s, per video group:

| Revision period | Allocator | import | relay | export |
| --------------- | --------- | ------ | ----- | ------ |
| 10 s            | jemalloc, allocated | +4.3 B | +53 B | +7.5 B |
| 10 s            | system, VmRSS       | +9.6 B | +58 B | +90 B  |
| 25 s            | jemalloc, allocated | +9.7 B | +24 B | +11 B  |
| 25 s            | system, VmRSS       | +9.9 B | +51 B | +29 B  |

The relay keeps about 31 KB for every revision: its heap slope is flat with no
revisions and five times steeper at a 2 s period
([#12394](https://github.com/moq-dev/moq/issues/12394)). Until that is fixed, the
weekly run revises every 25 s (`--revision-period 25`), where the relay's slope
sits under its 32 B bound with little margin. A 10 s period still reproduces the
leak locally.

`PER_GROUP_RSS` is 256 B a group, 2.8 times the worst system-allocator slope
above. One run cannot show how far VmRSS swings, and on jemalloc the passthrough
relay's VmRSS swung to +140 B/group over 180-600 s. So this bound catches only
gross growth, such as allocator fragmentation that jemalloc hides; the jemalloc
run is the precise one.
