# Relay workloads

The TOML files here contain only traffic shape. The harness supplies the
temporary relay URL, TLS settings, startup ramp, run duration, reporting
interval, and output paths so every runtime receives the same load.

- `video`: light many-to-many video traffic.
- `fanout`: light one-to-many traffic.
- `video-heavy`: multicore many-to-many video traffic.
- `fanout-heavy`: multicore one-to-many traffic near saturation.
- `chat`: one broadcast to 2,000 viewers, one small message per group.
- `idle`: 2,000 connections and no traffic, for `bench-profile heap` alone.
- `audio` and `audio-fanout`: small, 50 fps audio-shaped frames; `bench-audio`
  sweeps grouping and load shape through command-line overrides.

`moq-bench --fanout` names the one broadcast every other connection watches, so the
fan-out workloads scale viewers alone. Load over both axes comes from `churn`
(`publishers` and `connections`) and the `video` workloads (`broadcasts` and
`subscribe` per connection).

## Running

Run the local relay workloads:

```bash
nix develop --command just bench-relay
```

## Churn

Run the opt-in churn sweep or profile its 32-publisher, 128-viewer case locally.

```bash
BENCH_WORKLOAD=churn nix develop --command just bench-relay "" quic
BENCH_WORKLOAD=churn nix develop --command just bench-relay origin/main quic
nix develop --command just bench-profile "cpu lock heap" churn 4
```

The sweep crosses 8 and 32 publishers with 32 and 128 viewers. Each class gets
half the viewers, assigned by seeded Zipf rank. Media broadcasts carry audio
and video. Chat sends eight single-frame groups every 200 ms. Publishers rotate
to fresh names on staggered schedules. Viewers leave for 200 ms and rejoin.
Chat readers fetch missed groups within each generation and fail on an
unrecoverable gap. The summary counts delivered `messages` and
`groups_recovered` (including cache hits). Media keyframes supply latency.

In `summary.json`, `ramp` counts confirmed loss through the sample opening the
throughput window. `steady` counts subsequent confirmations through its end.
Each reports groups lost, groups expected and the loss percentage. The table's
`loss_pct` still covers the whole run.

## Audio grouping

Measure 50 fps audio at per-packet, 100 and 200 ms grouping, plus 400 fps
(2.5 ms packets) at per-packet and the 20 ms default. Frames are 200 bytes:

```bash
nix develop --command just bench-audio
```

This sweeps room connections (16, 32) and subscriptions per connection (2, 8)
independently, plus one publisher serving 64 and 200 subscribers. It uses the
normal relay sampler. Run it locally when changing grouping or relay load;
its measurements are not a nightly series. Each shape reports delivered frames,
p99 latency, relay CPU and RSS; the group-size suffix is the number of frames
after the keyframe (0, 4, 9), so each group carries 1, 5 or 10 frames. These
synthetic payloads measure group overhead; they do not measure codec loss
concealment. Latency is cumulative keyframe delivery latency: p50 stays within a
few milliseconds, while p99 pools each subscriber's first, older group with
later keyframes, so it grows with the span.

The 100 ms default (`moq_mux::container::Join::DEFAULT`) was weighed against
200 ms in [moq-dev/moq#11028](https://github.com/moq-dev/moq/pull/11028), two
runs per arm on one Linux host:

| shape (50 fps) | 100 ms CPU / RSS | 200 ms CPU / RSS | p99 ms, 100 / 200 |
| --- | --- | --- | --- |
| room 32 x 8 | 0.66-0.88 cores / 63-64 MiB | 0.70-0.72 cores / 56 MiB | 1927-1945 / 2033-2054 |
| fanout 201 | 0.72-0.74 cores / 61-64 MiB | 0.59-0.63 cores / 60-67 MiB | 1642-1654 / 1717 |

200 ms saves about 12% RSS in the room; room CPU overlaps between runs, while
fanout CPU fell about 15% in both runs (two runs per arm can't establish that it
repeats). The p99 rises by about the extra span, and `just test audio-quality`
(both arms through the container importers) showed no consistent difference
outside run-to-run noise.
That is not a clear win over 100 ms, which stays the default because a lost group
then fits within what a player conceals.

## Comparing revisions and transports

Compare the relay workloads with another revision:

```bash
nix develop --command just bench-relay origin/main
```

The relay workloads run `video` over QUIC, then `chat` (per-message cost) and
`fanout` (per-byte cost) over each transport in turn: QUIC (`https://`), and qmux
over `ws://`, `wss://`, `tcp://`, and `tls://`. The second argument narrows the
transports, for example to compare only WebSocket against a base:

```bash
nix develop --command just bench-relay origin/main ws
```

Linux suites retain one `/proc/loadavg` snapshot before builds and measurements;
this is host context, not a claim that every measurement window was quiet.

Every relay serves QUIC and plain WebSocket on its port; `wss://`, `tcp://`, and
`tls://` get their own listener on the port two above it. A base revision must
accept the listener a case needs, so pass the transports it has: a relay without
`listen.tcp.tls` refuses the `tls` cases. Until a release includes
`listen.tcp.tls`, compare against it without them:

```bash
nix develop --command just bench-relay origin/release "quic ws wss tcp"
```

Beside relay CPU in cores, each case
reports CPU microseconds per delivered frame, cores per delivered Gbps, and the
relay's peak RSS over the window; base comparisons pair those too. Only `chat`,
with 2,001 connections, shows a per-connection memory change.

## Runtimes

Compare one multi-threaded Tokio runtime with the same number of independent
Tokio/epoll and io\_uring workers:

```bash
nix develop --command just bench-runtime
nix develop --command just bench-runtime 5 16
```

Runtime comparison requires Linux because io\_uring and relay process metrics
come from Linux interfaces. The default worker count is the number of logical
CPUs the run may use.

Set both CPU sets to keep the load generator off the relay's cores, with at
least one relay CPU per worker. Otherwise groups skipped by a starved generator
read as relay loss:

```bash
BENCH_RELAY_CPUS=0-7 BENCH_GENERATOR_CPUS=8-31 nix develop --command just bench-runtime 5 8
```

## QUIC shards

Sweep the relay's QUIC shard count against the connection count, for the
room (`video`: every connection publishes and subscribes) and `fanout` (one
publisher, the rest subscribers) workloads:

```bash
nix develop --command just bench-shard
nix develop --command just bench-shard "0 1 8 24" "64 512"
```

Zero shards uses one Tokio worker per usable CPU plus one QUIC I/O thread.
Other counts select that many unpinned Tokio workers. The table reports CPU per
connection, so a steering, dispatch, or per-shard cost that grows with either
axis reads as a slope. Linux only, since nothing else steers a reuseport
group. Run the sweep locally when changing relay sharding; its measurements
are not a nightly series. `sock-drops` and `gen-drops` are the datagrams the
kernel dropped over the measured window at the relay's and the generator's
own UDP sockets because a receive queue was full, from the sampler's
`udp_drops` (see `rs/moq-bench/README.md`). Every relay summary carries them
with the granted receive buffer and the peak queued bytes. A nonzero
`sock-drops` is local starvation; loss with zero drops happened elsewhere.

## Measurement

The runtime matrix rotates execution order between rounds, then reports the
median throughput, loss, latency, CPU split, context switches, RSS, and thread
count. Compare CPU only when delivered throughput and loss are equivalent. A
runtime that falls behind can use less CPU simply because it completed less
work.

Benchmark output is informational and machine-specific. Crashes, zero delivery,
and invalid samples still fail the command.

On a hybrid CPU the same case measures far apart on performance and efficiency
cores, so `run.sh` pins itself, and every build and benchmark process it starts,
to the performance cores wherever the kernel lists them
(`/sys/devices/cpu_core/cpus` on Intel hybrid parts), within the CPUs it was
already allowed, so an outer `taskset` or cpuset still narrows it. The run prints the pinned cores beside its result and records
them as `affinity` in the metadata. A CPU with one core type runs unpinned.

BASE comparisons run paired rounds (default three, `BENCH_RUNTIME_ROUNDS`),
alternating base/current order. Startup remains outside the final five-second
throughput window. `BENCH_ARTIFACTS` chooses the evidence parent (default
the current worktree's `.tmp/bench`), which must be outside the repository,
or git-ignored and outside `bench/`; each invocation retains a new run directory even on failure.
It contains raw load/host JSONL, process diagnostics,
execution order, source revision and tracked dirty patch, tool/build/machine
metadata, workload files, complete stdout/stderr, and a separate copy of untracked
source files. The retained path is printed at the end, including on failure.
Choose an evidence parent outside disposable worktrees when the report must survive
worktree removal.

Each comparison reports the median of the paired percentage deltas, their median
absolute deviation and range, and flags fewer than three observations or a sign
that varies across pairs. MAD is descriptive dispersion, not a confidence
interval; three rounds cannot establish a small improvement. Timing remains
informational. The table shows lifetime loss and latency. Steady loss, throughput
and CPU use the same load-window boundaries. On Linux, one host sampler observes
both the relay and the generator, then stops the generator after the measurement
ends. CPU counters are linearly interpolated between the surrounding 500 ms
samples; this is a sampled estimate, not an exact accounting boundary. Raw
per-thread samples and CPU rates for threads present at both boundaries are
retained; short-lived threads remain represented in process CPU totals.

Generator CPU is reported beside relay CPU because sharing a loopback host can
hide a relay improvement behind generator saturation. CPU efficiency remains
withheld until offered load and delivery/loss are comparable. Zero-baseline
metrics retain absolute deltas when their percentage ratio is undefined.
