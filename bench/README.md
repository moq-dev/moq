# Benchmarks

This directory contains repository-level benchmark orchestration. Rust
microbenchmarks stay beside their crates under `rs/*/benches`, while the
`moq-bench` load generator and host sampler stay in `rs/moq-bench`.

`run.sh` owns builds, comparison rounds, and reporting. `relay.sh` owns the
temporary relay lifecycle and load execution shared by each comparison mode.
A temporary relay is ready only once its PID owns both the TCP listener and UDP
socket on its assigned port, plus the stream listener a `wss`, `tcp`, or `tls`
case dials. `lsof`, included in the Nix shell, verifies
ownership. A collision uses the existing startup attempts; exhausted attempts
fail with the relay log before any load starts.

Every session from `run.sh`, `browser/run.sh`, `local.py`, or `just bench` (so
every root `just bench*` recipe) holds the host's benchmark lock, `/tmp/moq-bench.lock`,
from the end of its argument checks until it exits, across all checkouts and
agents. A second session waits, printing the holder's PID, start time,
directory, and command; the file holds that record. `lock.sh COMMAND` holds it
for any other measurement. The kernel releases it once the session and every
process it started exit. It serializes benchmarks only: builds and tests from
other agents still run, so pick a quiet host and check the load each run
records. Bench a host as one Unix user: Linux's `fs.protected_regular` keeps a
second user from opening a lock file the first one created, whatever its mode,
and `xtask harness lock` refuses a link in the lock file's place.

## Commands

[swole](https://github.com/kixel-ai/swole) times the Cargo bench targets under
`rs/*/benches`, written with its `#[bench]` harness, each benchmark in its own
process, alone or paired with a base commit's build:

```bash
nix develop --command nix run .#swole -- bench -- -p moq-net --features _fuzz --bench varint
nix develop --command nix run .#swole -- bench origin/main -- -p moq-net --features _fuzz --bench varint
```

`just bench` runs the same command under the benchmark lock, passing its
arguments through. Without Cargo arguments, `bench/targets.py` selects every bench
target in the workspace by name, with the features each requires, from both sides'
manifests when there is a base, so a target only the base has reads as removed:
Cargo's own defaults would leave out `moq-gst` (outside the default members) and
every target behind `required-features`, most of moq-net's among them. The Weekly groups split the same targets into jobs:
`BENCH_BASE=<commit> just gh nightly <group>` pairs one group with a commit. A
benchmark is named by its file, module, function, and argument, such as
`rs/moq-net/benches/varint.rs::lite_varint::encode[Video/moq-lite-07]`; `--benchmarks <file>` times
only those a file names, one a line, and `--report <file>` writes every measure
as JSON. A paired run builds the base in a worktree under `~/.cache/swole`,
kept warm for the next run, then takes samples of both sides in alternating
pairs, so load common to a pair cancels in its ratio. It prints each side's
median time per call and the change (head/base) with a 95% interval; a
benchmark only one side has is timed alone as added or removed. Times compare
only on one kind of host: each report names the host's fingerprint. `cargo
bench` alone runs each benchmark once, as a check.

Run the local relay workloads:

```bash
nix develop --command just bench-relay
```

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

Measure small-group session cost over independent publisher and viewer counts,
for SUBSCRIBE and FETCH. `session_delivery_scale` (whole groups) and
`session_delivery_paced` (frame by frame) count delivered frames, so a time per
frame that climbs along either axis is a cost growing faster than the traffic:

```bash
nix develop --command just bench -- -p moq-net --features _fuzz --bench session
```

Run the same session scenarios through relay admission, auth, cluster routing,
and stats over the in-memory transport:

```bash
nix develop --command just bench -- -p moq-relay --features test-support --bench session
```

The relay and model targets share shapes and complete-payload assertions, and
their file names tell their results apart; the model-only idle case needs its server
session handle and is not registered by the relay target. Relay fixtures enable
stats and admit all benchmark paths using embedded auth. The dash viewer gets a
peer grant to discover hidden stats routes on protocols without hidden opt-in. The announcement limit
uses the existing peer limit so the large broadcast sweeps exercise routing
rather than ordinary-client admission caps. These settings are benchmark-only.
The relay target has its own Weekly leg.

`relay_join_audience` joins 1, 8, or 32 viewers together on a track 1, 100, 500, or 2,000
others already watch, over moq-lite-07, with nothing written meanwhile: a slope over the
audience is work a join wakes every viewer for. It runs only through the relay.

Timing excludes setup and cache-clock advancement; swole reports the user and
system CPU time beside each time. Constrained
cases hold data after the first transport write and release it only after a
write actually blocks; Lite FETCH uses a bidi response, while IETF FETCH and
SUBSCRIBE use uni data streams. No sleep supplies backpressure. Every case
checks complete payload delivery. Compare paired runs with identical settings
and disclose host load.

Measure datagram delivery the same way, over publishers and viewers, payload
size, and cadence (datagrams per track between reads):

```bash
nix develop --command just bench -- -p moq-net --features _fuzz --bench session
```

Throughput counts delivered datagrams. Every one must arrive with its sequence
and payload; the memory transport loses none at these cadences, so a drop fails
instead of looking cheaper. swole reports each case's allocations and allocated
bytes per call and per delivered item, beside its time or instruction count;
the cache tick runs between calls, outside them. Every task runs on the bench's
one thread. The relay target runs the same shapes as its
`session_delivery_datagram`.

Real QUIC adds congestion control and the sender's datagram queue. This sends
datagrams below and above a bufferbloated bottleneck to a loopback viewer and a
throttled one:

```bash
nix develop --command just rs test -p moq-tokio --release -E 'test(benchmark_datagram_delivery)' --run-ignored only --success-output immediate
```

It reports offered and lost datagrams, bottleneck queue drops, QUIC DATAGRAM frames
that delivered no datagram, reordered arrivals and append-to-receive latency per viewer, and fails if the loopback
viewer loses any. It runs weekly.

Native transport allocation cost is measured through moq-net's real poll interface,
including QUIC opens, writes, receive leases and FINs, on long-lived loopback connections:

```bash
nix develop --command just bench -- -p moq-tokio --bench fanout
```

swole counts each call's allocations and allocated bytes beside its time; setup
and teardown stay outside them. All QUIC tasks run on the benchmark's
current-thread runtime. Payload size and streams per batch vary independently.
Every delivered payload is compared byte for byte. It runs weekly.

moq-tokio's `Client` and `Server` dial and accept end to end on kio's simulator, each call
one seeded run over simulated hosts with no sockets or host clock:

```bash
nix develop --command just bench -- -p moq-tokio --bench tokio_connect
```

`accept` sweeps concurrent handshakes from separate clients into one server;
`happy_eyeballs` sweeps addresses per dial, every one but the last blackholed, and checks
the race starts the last attempt on its stagger; `goaway` redirects a publisher serving
live tracks to a second server, swept over tracks, and waits for the first to drain.
Every session closes before the call returns, so `retained_bytes` reads what a
closed session leaks. It runs weekly.

A relay crashing under a fleet of reconnecting clients runs on the same simulator,
the relay and every client on its own host:

```bash
nix develop --command just bench -- -p moq-relay --features test-support --bench relay_reconnect_burst
```

Each client publishes a broadcast over a 1 Mbit/s access link whose bottleneck queue
is shallow (5 ms, so back-to-back full datagrams tail-drop) or deep (500 ms, so it queues
whole). The fleet joins spread over one PING interval and serves past the healthy
bar, then the relay crashes and a fresh one with the same identity takes its
address a second later. Set `RECONNECT_BURST_OUTAGE_MS=0` for immediate return.
`idle` crashes silently with the default per-process
reset key, so clients wait out their idle timeout; `close` closes every connection
on the way down, so the fleet learns at once and only redial jitter spreads the
herd, while redials landing in the outage wait on QUIC's handshake retransmission.
Shared `listen.reset.secret` restart behavior is covered by the reset-secret integration tests.
This benchmark keeps its reconnect sweep on the default per-process reset key.
A call ends once the new relay serves every client's broadcast at once, and
reports, in simulated time, `detect_ms` (crash to the last client noticing),
`recovery_ms` (the longest any client took from noticing to serving again),
`total_ms`, `peak_handshakes_10ms`, `handshakes` (each timed as its MoQ setup
request arrives, before admission), and `queue_drops`, which change with `Backoff`
defaults or redial jitter. Its time covers only the crash to full recovery.
Fleets of 100, 1,000 and 10,000 clients run by default, a 10,000-client call
taking about half a minute and 4 GiB; `RECONNECT_BURST_CLIENTS=100` picks fleets.
Weekly pairs the 100-client fleet in `rust-relay` and times the larger two alone
in `rust-relay-burst`, since they would not fit the hour twice. A seed replays
every simulated measure exactly; `KIO_SIM_SEED` picks another.

Relays serve on simulated QUIC hosts the same way, each call one seeded run whose access
links queue until they drop rather than losing packets at random:

```bash
nix develop --command just bench -- -p moq-relay --features test-support --bench relay_sim
```

`slow_viewer_isolation` sweeps viewers (8, 32, 64) by the share on a bufferbloated link
below the stream's rate (0, 25, 50%), and fails unless every fast viewer reads every group
whole; it records fast viewers' delivery latency and slow viewers' skipped and evicted groups.
`cluster_failover` runs an edge -> core -> edge cluster whose edges also dial a costlier
backup core over 1 MB/s links behind 250 ms queues, sweeps active subscriptions (10, 100, 500)
by how the primary leaves (its link to the viewer's edge cut, or a `GOAWAY` drain, whose
routes must move before its deadline), and fails unless every broadcast's route moves to the
backup and every subscription reads every group from the first one it receives after the cut; it records
the longest gap, the groups lost, and as `retransmit_bytes` the STREAM payload bytes every
endpoint sent again from the cut until the tracks end, whether declared lost or resent by a
probe timeout into the dead path (kuic's private `_retransmits` counter, so framing and
other frames are excluded). A probe that finds new data pending carries that instead, so a
busy connection resends little.
`mixed_priority` sends high-priority control groups (20, 100 Hz) and telemetry datagrams
beside bulk video over a link at 90% or 150% of the video's rate that goes dark for a second,
and fails unless every control group arrives; it records control latency, stalls, video
skips, and datagrams lost after the telemetry subscription was answered. `join_ramp` joins a viewer per broadcast to every one of its
tracks at once, sweeping broadcasts (10, 50, 100) and subscriptions per connection (4, 20, 40)
around 50 x 20. A subscription owes every group from the live floor its join resolved to, and
the run fails if one published more than a second after the subscription was requested is
lost; losses within that second are its `skipped_groups`. `listed_ranges` sweeps the ranges one
viewer's subscription lists (1, 10, 100, and the most `limits.client.ranges` allows) by what
they ask for (history on a live track, history once it ended, or live joins), beside a viewer
at the live edge, and fails unless every group they name arrives. Each case runs one
seed, `KIO_SIM_SEED` or the first default, since queueing alone draws nothing from it, and
returns the relays' state, so `retained_bytes` reads what they hold once the run ends. It runs
weekly in its own leg on x86-64, timing its head alone, since a paired run of calls this long
outgrows the hour. It stays out of the nightly instruction count for the same reason; count it
locally with `nix run .#swole -- sim -- -p moq-relay --features test-support --bench relay_sim`.

The ingest and egress gateways each publish or serve through one origin, run weekly in
`rust-gateways`, and fail unless every track carries every group byte for byte from the one
each copy joined at; a live export joins at the latest group, which `joined_late_groups` counts:

```bash
nix develop --command just bench -- -p moq-srt --bench srt_gateway
nix develop --command just bench -- -p moq-rtmp --bench rtmp_gateway
nix develop --command just bench -- -p moq-rtsp --bench rtsp_ingest
```

`srt_ingest` and `srt_egress` run SRT callers against one listener on the seeded simulated
UDP network (moq-srt's private `_sim` feature), sweeping streams (1, 8, 32) by a clean link or
one bufferbloated to 1.5x the clip's rate, plain or encrypted, and record the packets SRT
retransmitted and dropped. `rtmp_ingest` sweeps publishers (1, 8, 32) by audio-only or HD
streams, and `rtmp_play` broadcasts (1, 4) by players each (1, 16, 64), over in-memory pipes on
the simulated clock, recording delivery latency. `rtsp_ingest` pulls cameras (1, 8, 32) by
delta frame size (1, 4, 16 KB) over loopback from moq-rtsp's scripted cameras, on a manual
clock that skips the pull's sender-report wait.

The HLS exporter fans out the same way, in one process with no HTTP server, comparing every
response with the reference segment or playlist:

```bash
nix develop --command just bench -- -p moq-hls --bench hls_export
```

`segment_coalesce` holds every request until all have joined, then sweeps waiters (1, 16, 128) by
the groups in a segment (1, 20, 100) and by the renditions requested at once (1, 4, 16), and fails
unless each rendition fetches and muxes its segment once. `playlist_master_fanout` and
`playlist_media_fanout` sweep the same waiters by renditions. Each counts responses.

The io\_uring `web_headers` target varies stalled partial headers independently of ready uni/bi
streams. The shared integration test also completes every fragmented header and checks its payload
and FIN, so a busy peer cannot hide a parser or stream-credit failure behind fast ready streams. It
runs in the weekly io\_uring leg:

```bash
nix develop --command just bench -- -p moq-uring --bench web_headers
```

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

The qmux micro-bench isolates the transport from the relay. It connects
client/server pairs over loopback TCP, each echoing one message at a time on one
stream so messages are never coalesced, swept over transport, session count, and
message size. A message up to about 16 KB, qmux's default maximum record size,
crosses as one record; a larger one is split. It reports process CPU per message
and per Gbps, so it also runs under `perf`; build it with the profiling profile
and frame pointers to attribute that CPU:

```bash
nix develop --command cargo run --release --manifest-path rs/qmux/Cargo.toml --example bench
nix develop --command cargo run --release --manifest-path rs/qmux/Cargo.toml --example bench -- --transport ws,wss --sessions 1,256 --size 300
RUSTFLAGS="-C force-frame-pointers=yes" nix develop --command cargo build --profile profiling --manifest-path rs/qmux/Cargo.toml --example bench
perf record -F 999 --call-graph fp -- target/profiling/examples/bench --transport ws --sessions 16 --size 1024
```

Both ends share one current-thread runtime, so its CPU covers sending and
receiving alike. It is a local profiling tool rather than a nightly series: the
`moq-net` session bench owns qmux's series.

Measure qmux receive ownership at the relay client defaults (4 MiB connection,
1 MiB stream, 4 MiB send):

```bash
nix develop --command just bench -- --manifest-path "$PWD/rs/qmux/Cargo.toml" --bench receive
```

`qmux_receive` sweeps TCP and WebSocket framing, every qmux version, 1/8/64
sessions, and 1/8 streams per session. Both endpoints run on one thread over
bounded in-memory byte pipes; this isolates framing and receive ownership from
TLS, kernel sockets, and congestion. Each stream holds an unread 512 KiB lease,
so eight together fill the connection window. The untimed output reports live
requested heap bytes, including both endpoints, their tasks, the pipes, stream
tables and receive backings, per session. The shared source payload and runtime
are excluded. This measures retained allocations, not RSS; allocator counters
also run during timing. Every call reads and checks all payload bytes, returns
lease credit, and fills each stream again. Throughput counts delivered payload
once. Weekly's standalone Rust benchmark leg records the series and keeps the
memory output with its raw results. The broader MoQ session transport
and version sweep remains in [its quest](/quest/parked/bench-transport-sweep.md).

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

`moq-uring`'s `worker_turns` target also measures QUIC request/reply on one
worker, sweeping 1 or 16 connections against 64 B or 256 KiB replies. It
records the worker's turns, passes, enters and received datagrams per round as
swole counters (`worker_turns`, `worker_passes`, `worker_enters`,
`worker_rx_datagrams`), which swole reports beside each time. The weekly `rust-shared` group runs these cases.

```bash
nix develop --command just bench -- -p moq-uring --bench worker_turns
```

The same target measures `moq-uring`'s actual `Local` thread guard separately
from I/O. This compares the same constant-returning transport method directly and through
`Local`. It isolates the thread guard; it does not attribute runtime workload CPU
to that check or disable the production safety guard.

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

Profile the relay under a workload, in one or more capture modes: `lock`
(worker mutex waits by stack), `cpu` (CPU stacks of every relay thread),
or `heap` (jemalloc retained heap and allocation churn):

```bash
nix develop --command just bench-profile lock
nix develop --command just bench-profile "cpu heap" fanout-heavy "4 16"
nix develop --command just bench-profile "cpu heap" audio "4 16" io-uring-workers
nix develop --command just bench-profile cpu chat 4 io-uring-workers origin/main
nix develop --command just bench-profile cpu chat 4 tokio-workers "" ws
```

This is an on-demand diagnostic, with captures kept in the local run directory.
It builds the relay with `[profile.profiling]` and frame pointers, then runs
the workload over the selected transport (`quic` by default, or `ws`, `wss`,
`tcp`, or `tls`) on the selected runtime (`tokio-workers` by default, or
`io-uring-workers`) at each count twice per mode: an unprofiled control, then a
profiled run, so the throughput and CPU difference shows the profiler's overhead. Each mode captures only the relay process, never the load
generator, during the profiled run's 5 s steady window, the same window as the
summary's throughput. Linux only. Both runtimes use the runtime comparison's
feature build; io\_uring uses its kernel support check too. Readiness verifies the
selected backend and exact worker count from the relay's actual thread names,
retained as `runtime.json`, before the generator starts.

The optional final argument selects a base revision. The current harness builds
it in a temporary worktree and drives both revisions with the current generator,
sampler, workload and capture settings. This also works when the base's own
profiling harness has no runtime selector. Results live under `relay/base/` and
`relay/current/`, with one unprofiled control per revision, worker count and mode.

### Lock wait

During the profiled run's steady window, `perf record` samples every
worker switch-out (the `context-switches` event with a period of 1) with a
DWARF-unwound stack, plus each switch-in, so every off-CPU interval has an
exact duration. glibc's `syscall` wrapper keeps no frame pointer, so
frame-pointer unwinding alone would drop the contended lock; without
frame pointers in the relay, perf's DWARF unwinder stops at the first relay
frame. Both are needed. An interval counts as a mutex wait only when the worker is blocked in
the futex under parking_lot's `RawMutex::lock_slow` (`kio::Lock`) or std's
`Mutex::lock_contended`. Condvar,
allocator and parking waits are counted separately, and spinning is excluded.
CPU runs from each switch-in to the sampled switch-out, where the next wait
begins, clipped to the same recorded window as waits.
`/proc` schedstat only identifies workers that slept throughout: a silent worker
whose counter advanced is ambiguous and refused. A worker with switch records
but no sampled switch-out is refused too. `lock.json` version 4 uses this
recorded CPU denominator; wait/CPU can exceed one.
The relay's shared Tokio runtime (`tokio-rt-worker`, which its blocking pool shares, and
`moq-tokio`) and main thread (`moq-relay`) are captured beside the QUIC workers. The table's wait
covers them all. The runtime's threads come and go, so one that exits or is barely seen in the
window is listed under `ambiguous` instead of refused, and the table says how many it left out.
Switch records that stop alternating refuse the capture on any thread.
`lock/mutex.folded` holds the blocking stacks, weighted by microseconds
waited, in flamegraph folded format.

On an arm64 host with SVE, perf's DWARF unwinding requests the SVE `VG`
register, which the kernel refuses for a software event, so the lock recording
fails to open; profile lock waits on x86.

### CPU

`perf record` samples every relay thread with the `cpu-clock` event at 999 Hz,
unwinding by frame pointer. Kernel time stays in the profile as a `[kernel]`
leaf under the user stack that entered it, so `sendmsg` and `recvmsg` cost
lands on its caller; kernel frames themselves are discarded. A frameless libc
leaf (`memcpy`, the syscall wrappers) hides only its direct caller.
`cpu/cpu.folded` holds the stacks in flamegraph folded format, each rooted at
the thread's role (`kuic-0..N` fold into `kuic`). `cpu/cpu.json`
counts samples per thread; its `sampled_cores` should track the host sampler's
relay CPU, which shows the capture saw the whole process. A capture without
resolved MoQ frames is refused.

The lock and CPU modes sample in kernel context, and per-thread ring buffers exceed
the unprivileged locked-memory limit, so the recipe refuses before building
until `perf_event_paranoid` is -1. A recording that still drops events is
refused rather than reported.

```bash
sudo sysctl -w kernel.perf_event_paranoid=-1
```

Profile on the maintainer's 24-core `desktop` workstation only while it is quiet,
with no other agents running and load near zero, since other work on the
host shows up as lock waits and CPU the relay did not cause.

### Instructions

Count instructions and cycles (user and kernel) per delivered frame, with
fixed-period instruction stacks for source attribution:

```bash
BENCH_RELAY_CPUS=4-7 BENCH_GENERATOR_CPUS=0-3 BENCH_RUNTIME_ROUNDS=5 \
  BENCH_INSTRUCTION_PERIOD=10000019 \
  nix develop --command just bench-profile instructions chat 4 io-uring-workers cdff3c8f95
BENCH_RELAY_CPUS=4-7 BENCH_GENERATOR_CPUS=0-3 \
  nix develop --command just bench-profile instructions video 4 tokio-workers cdff3c8f95
# A bisect step: every listed base and the current tree, rotated in each round.
BENCH_RELAY_CPUS=4-7 BENCH_GENERATOR_CPUS=0-3 BENCH_GENERATOR=21d6da9fc1 \
  nix develop --command just bench-profile instructions chat 4 io-uring-workers "fe722cec9f 2d73eea67d e84ffb3de3"
```

Choose disjoint allowed CPU sets, with at least one relay CPU per worker.
Hybrid CPUs require performance cores, and count their `cpu_core` events.
The relay and generator keep these affinities for every revision. Instructions
mode runs alone. It accepts `perf_event_paranoid=1` or lower and probes the
requested counters and recording buffers before building. Each CPU gets up
to 64 data pages plus a metadata page within the host's perf and locked
memory budgets.

Each base builds into its own target under `target/bench/revisions/<sha>`,
from a detached worktree at `.tmp/bench-revisions/<sha>` that later runs keep
using, so a later run reuses that build without a compiler cache. The revisions build side by side on every allowed
CPU, since fat LTO links on one thread, `BENCH_BUILD_JOBS` (default 4) at a
time: each link takes gigabytes, so lower it on a host with little memory.
Every round measures each base and the
current tree back to back, rotating which goes first, for
`BENCH_RUNTIME_ROUNDS` rounds (default 3). The revisions are each other's
control, so there is no unprofiled run per revision. One generator drives them
all: the current tree's, unless `BENCH_GENERATOR` names a revision. Hold it
fixed across a bisect's runs, so client changes (flow control, subscription
options) can't move what an old relay spends per frame.

The run ends with each revision's median and range at each worker count in
`instructions-summary.json`, including the groups the generator confirmed lost
between the reports bracketing each counter window and the host's highest
one-minute load during it. Admission only waits for room when the run starts,
so judge cells by the load they actually ran under.

After seven seconds of warmup, acknowledged perf enable/disable commands bound
five seconds of relay counters. `instructions/instructions.json` records both
acknowledgement brackets, their uncertainty, and the delivered frames linearly
interpolated between the generator's surrounding 500 ms reports at those same
boundaries. This is a sampled delivery estimate, not exact frame accounting.
Missing, uncounted, or multiplexed counters and unbracketed delivery fail the run.
Lost or throttled instruction samples also fail. Inspect the host's sample-rate
limit and buffers before choosing a larger fixed period for the whole comparison;
some sample-rate limits throttle on every interrupt, regardless of the period.
On the profiling host, a 1,000 Hz limit throttled every sample even at a period
of 10,000,019. Temporarily raising `kernel.perf_event_max_sample_rate` to 100,000
allowed complete captures. Save and restore the original setting around the
whole gated run; the driver records the observed limit and changes no sysctls.
The host sampler lasts nineteen seconds, so delivery reports bracket both edges
of the counter window and cover the sampling window after it. The normal
`summary.json` still describes its own final throughput window; use
`instructions.json` for instruction comparisons.

`BENCH_INSTRUCTION_PERIOD` defaults to 1,000,003 retired instructions per
sample. The fixed-period recording covers the five seconds after the counter
window, not the window itself, so sampling interrupts, which run as the relay's
kernel instructions, stay out of the counts. `instructions.folded` weights each
stack by that period; scale stacks to a frame by their share of samples.
`perf.data`, raw `stat.json`, `perf.log`, thread names, CPU sets, and delivery
reports remain with the evidence. Both counters and samples cover only the
relay. The default report skips inline expansion to keep worker sweeps fast.
To expand inline frames later, run this from the repository root with
`cell` set to the workload directory containing `load.jsonl`. Keep the
profiled binary available for symbol lookup. This rewrites the folded stacks
and report and preserves the raw recording.

```bash
nix develop --command python3 bench/instructions.py report "$cell/instructions" "$cell/load.jsonl" --inline
```

Compare equivalent delivery and loss. Instructions reduce frequency noise, but
not batching: a relay contending with other host work handles more frames per
wakeup, so each frame costs fewer instructions. On the profiling host, cells
measured under a one-minute load above about 9 read 5-20% low, so compare
cells from quiet stretches within one run. Pinning does not remove interference
from other host work.

### kuic

[kuic landing count](/.github/workflows/kuic-landing.yml) runs after each
affected squash lands on `main`. It compares the landing with its first parent,
posts increases and moved controls on the PR, and includes SwoleSim's function
deltas for control misses. A maintainer with push access can accept an increase
in a PR comment or review with a line like
`kuic-accept: sent_packets.rs::typical_connection +42`. Copy the exact row
from the report. The largest such allowance covers that row alone, in absolute
instructions. A decrease on an untouched control still fails.

For the push head, `quest land` reads `result.json` from the hosted reporter's
`kuic-landing` artifact. It files a release blocker in `quest/0/` for an
unaccepted control movement or a failed measurement. Earlier affected commits
in a multi-commit push get PR reports but need manual filing.

The policy is one exact instruction-count rule for every kuic change. PRs count
against their merge-base with `main`, and the landing workflow counts each
affected squash against its first parent. Batch counts skip landings already
judged by that workflow. Hardware counters, timing, code size, and relay rounds
are separate comparison work for the nightly series, pre-release audits, or an
on-demand investigation, rather than a per-PR gate.

Batch counts use the landing PR's moq-bot comment
`<!-- kuic-landing SHA RESULT -->` with the full squash SHA. Skip `passed`
and `accepted`. Skip `regression` only once the linked run ID appears in the
landing filer's `quest/0/` history on main, even if the quest was later deleted.
A missing result or `failed` count still needs measuring. For local inspection,
add `--landing-report /tmp/kuic.json` to the count command and run
`python3 bench/kuic_landing.py report --dry-run /tmp/kuic.json` at the same commit.
The dry run ignores GitHub allowances.

`rs/kuic/AGENTS.md` asks every PR changing code kuic can run per packet to
count instructions against its merge-base with `main` (`count`, on any x86-64
Linux host swole's `sim` runs on). Hardware benchmarks (`compare`: code size,
perf counters, swole timing, and paired QUIC relay rounds) are not required
per PR. A nightly kuic hardware series is planned (`quest/m4/perf/kuic-series.md`);
until that dedicated runner is active, pre-release runs (`RELEASE.md`) provide
kuic's hardware coverage. Pass `--hardware` on nightly and pre-release runs so
hardware sampling is never skipped when counts and `.text` are unchanged; keep
plain `compare` for conditional on-demand investigations:

```bash
nix develop --command just bench-kuic count                                     # per-PR instruction count and bounds
nix develop --command just bench-kuic compare --hardware --base origin/release  # pre-release hardware comparison
nix develop --command just bench-kuic compare --hardware --base <commit>        # planned nightly hardware run
nix develop --command just bench-kuic compare --base <commit>                   # conditional on-demand investigation
```

It prints the Markdown a PR pastes under `## Validation`: both commits, the
host, each row that moved, and the figures below. It exits 1 when a figure is
outside its bound, and 2, with the cause and no table, when it refuses a number.

1. **Instructions**, always: `sh/rs/instructions.sh compare <base> --package
   kuic` counts every row of the `endpoint`, `receive`, `sent_packets`, and
   `streams` targets under SwoleSim, without `mbx`. A row has no bound
   against its base: the table marks each row that rose, for the PR to
   explain (`rs/kuic/AGENTS.md`), and fails none of them. A row of a bench that runs no connection code
   (`schedule/*`, `sent_packets/*`) may not move at all unless the change
   touched the sources it measures or what builds every bench (`Cargo.lock`,
   the root or kuic's `Cargo.toml`, the toolchain, `.cargo/config.toml`,
   `flake.lock`, `flake.nix`, `rs/kio/`, `rs/kongest/`, `rs/moq-crypto/`,
   `rs/workspace-hack/`, or `sh/rs/instructions.sh`). Head commits that touch only `rs/*/benches/` are
   first applied to the base, so rows they add count on both sides; when they
   do not apply or do not build there, those rows show as head only and
   nothing judges them. A `*_negotiated` row counts a connection that
   negotiated multipath at a limit of one path, and a `*_negotiated4` row at a
   limit of four, both on the many-path route with one path open, and a
   `*_negotiated4_backup` row at a limit of four with a second path open as an
   idle backup. They are counted against the merge-base like every other row,
   with no budget against the one-path route, as is any row that negotiates
   an opt-in extension: a rise is marked for the PR to explain, so an
   extension's cost never blocks a one-path win. A second table
   shows each beside the one-path row of its workload at the head, the row
   named without the suffix, for information only.
   `KUIC_BENCH_MAX_PATHS=server:1` (or `client:1`) gives every other row's
   server (or client) a path limit, so a count shows multipath advertised by
   one end costing a connection that stays on the one-path route nothing;
   `1` negotiates it on every row, which `bench/kuic.py` refuses, since no
   one-path row is then left to count.
2. **Code size** (`compare`): each side's benches build natively from a
   worktree of its own into `target/kuic-perf-base` or `target/kuic-perf-head`
   (under `CARGO_TARGET_DIR` if set), symbols kept, and the table compares each
   binary's `.text`.
3. **Hardware** (`compare`), when a count or `.text` moved, or with
   `--hardware`, from a committed head. `compare` holds the benchmark lock from
   its first build. Every run is pinned to one CPU
   (`--cpu`; by default an isolated CPU if the host sets any aside, else the
   last of the fastest core type, never CPU 0), and its SMT siblings get no
   work. It copies each side's binaries `--copies` times (default 3), so the
   kernel places each copy's pages anew. For `receive_lease`'s large read,
   `send_write_counted`, the 64-byte `send_write_size` write, and the plaintext
   handshake's targets (`receive`, `streams`, `endpoint`), it runs every copy
   under `perf stat` `--repetitions` times (default 10), rotating which copy
   goes first. swole's harness runs no single row outside swole
   ([kixel-ai/swole#276](https://github.com/kixel-ai/swole/issues/276)), so each
   run calls every row of its target once after its setup, and its count
   compares only as a ratio between copies. Across the change that added the
   `*_negotiated` rows ([moq-dev/moq#11208](https://github.com/moq-dev/moq/pull/11208)),
   such as a pre-release pass against a release without it, only the head
   runs them, so those ratios compare a different mix of rows there. That yields user-space cycles
   and AMD's instruction-cache refills (`ic_cache_fill_l2` plus
   `ic_cache_fill_sys`) per instruction, with branch misses,
   `stalled-cycles-frontend`, and `iTLB-load-misses` reported but not judged.
   Then `swole bench` times each of those rows and `connection_blocked`
   paired, the counted base against the head, and a row misses when swole's
   verdict, which flags a change whose interval lies past 2%, is `slower`. Last, `bench/run.sh <base>` over QUIC runs
   the paired relay rounds, then `bench/run.sh <head>` runs them again
   with the head's commit on both sides as their A/A. A figure's A/A is the
   wider spread between the copies of one side; the head's median over its
   copies may not exceed the base's by more than that. A relay case misses
   when every pair finds it slower in CPU per frame, by more than its A/A's
   widest pair.
4. **Attribution**, on a miss: for each bench with a missed count,
   `sh/rs/instructions.sh inspect` profiles its worst row on both sides and
   lists which of the row's hottest functions moved; stderr has the source
   lines and assembly that did. `nm` lists the functions whose size
   moved.

It refuses rather than reports when a build could reuse another tree's
artifacts (a `RUSTC_WRAPPER`), when either side does not build, when a step it
runs fails, when the CPU
lacks AMD's refill events, or when `perf` multiplexed an event (free a counter:
the NMI watchdog holds one). It also refuses when repetitions of one binary
spread more than 3% (0.6% on a quiet host), or copies of one side more than 15%
(placement alone moved them up to 9% in cycles and 12% in refills). Those mean
the host was not quiet, and it names how busy the pinned CPU's SMT sibling was.
The hardware pass needs a quiet measurement host and takes about 15 minutes,
plus the relay rounds.

### Fan-out

Relay instruction counts move with host load (see Instructions above), which
hides steps of a few percent. `just bench-fanout` counts the chat fan-out
without a relay process or sockets, so the counts are the code's alone:

```bash
nix develop --command just bench-fanout origin/main
nix develop --command just bench-fanout "" "model" "1 512"
```

Each scenario runs every subscriber count on one thread. `model` and `session`
run by default:

- `model`: one finished group a cycle through the track model, which every
  subscriber takes before parking again, as moq-net's `track_fanout_group`
  bench does. It builds against every revision since
  [moq-dev/moq#8961](https://github.com/moq-dev/moq/pull/8961) started groups at a
  timestamp; an older revision reports it unsupported.
- `session`: one publisher session into a relay origin and one viewer session
  out of it per subscriber, over `transport::memory`, on one current-thread
  runtime. It counts the publisher, relay, and viewer sessions together, but no
  QUIC: in-tree qmux, receive leases, and crypto only show in relay counts. It
  builds against every revision since
  [moq-dev/moq#9386](https://github.com/moq-dev/moq/pull/9386) made `proxy` an
  `origin::Config` field, which its relay origin sets; an older revision reports it
  unsupported.
- `group`, on request: every subscriber drains one finished 512-frame group in
  object batches through the relay's private reader, as moq-net's
  `group_relay_objects/plain/512/*` bench does, so that bench's cost is counted
  without its wall-clock noise. Revisions before the `fuzz::ObjectBatch` helper
  report unsupported; historical frame-batch counts remain in the bisect report.

Each `bench/fanout/<scenario>` crate builds against each base's and the current
tree's own crates and lock, with a feature selecting the group-write API that
revision's moq-net has, `BENCH_BUILD_JOBS` at a time, into
`target/bench/fanout/`, or
`BENCH_FANOUT_TARGET` where a build cache might evict that during a long sweep. Each
count pins the harness to one CPU (`BENCH_FANOUT_CPU`, by default the last
allowed one) and takes its user instructions from `perf stat` for a run of
zero cycles and one of many; the difference over the groups delivered is
`fanout-summary.json`. Each process draws its own hash seeds, which move a
count by up to about 0.5%, so each is the median of three. `BENCH_FANOUT_CALLGRIND=1`, with `valgrind` on `PATH`, also keeps
callgrind outputs of both runs under `fanout/<revision>/<scenario>/callgrind/`;
`python3 bench/fanout.py functions ZERO FULL UNITS` ranks functions by
instructions per group, and `python3 bench/fanout.py compare BASE CURRENT
SUBSCRIBERS` ranks what moved between two revisions' `callgrind/` directories. `BENCH_FANOUT_VERSION` picks the session's protocol
version (default `moq-lite-07`; `moq-lite-06` runs too).

### Heap

The heap mode builds the relay with `moq-relay/jemalloc` (the other modes keep
the default allocator) and starts it with jemalloc profiling active from
startup, accumulating allocations, at one sample per 64 KiB allocated. Once
the relay has installed its SIGUSR1 handler, `rs/moq-tokio/src/jemalloc.rs`
dumps a snapshot on each signal: `before` the load connects, `steady-start` and
`steady-end` around the steady window, and `teardown` once the relay's internal
`/sessions` list is empty after the generator closed its sessions (refused if
that takes over 15 s). `jeprof`, from the dev shell, symbolizes them:

- `heap/heap.json`: retained bytes at each snapshot, and allocation churn
  (bytes and allocations per second) between the two steady snapshots.
- `heap/churn.folded`: what the steady window allocated, by stack.
- `heap/retained.folded`: what the heap held at `steady-end`.
- `heap/teardown.folded`: what the load left behind after teardown, net of
  `before`; a leak candidate when it grows.

All are jemalloc's sampled estimates. A run without resolved MoQ frames in its
churn is refused.

The `idle` workload, for this mode only, reports what each connection costs the
relay before it carries anything:

```bash
nix develop --command just bench-profile heap idle 4
```

It dials 2,000 connections over 10 s that neither publish nor subscribe, then
measures once their count has held for 15 s: RSS is flat within 3 s of the last
connect, and the rest outlasts the relay's 10 s idle timeout. The control and the profiled run
each write `idle.json`; both must find the relay's `/sessions` list holding
exactly as many connections as the generator counts, and divide by that. Each
figure is the growth since a baseline taken before dialing:

- `control-RSS/c`: resident bytes per connection without heap profiling, the
  number to quote. `profiled-RSS/c` adds jemalloc's sampling records.
- `heap/c`: sampled heap per connection, also `heap_bytes_per_connection` in
  `heap.json`. It repeats more closely than RSS, so compare this one first.
- `heap/growth.folded`: that growth by stack, sampled every 4 KiB. Divide a
  stack by `connections` for its bytes per connection.

An idle relay may allocate nothing in the steady window, so this workload needs
resolved MoQ frames in the growth instead of the churn.

## Workloads

The `workloads/` TOML files contain only traffic shape. The harness supplies the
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

Each wrapper carries a runner of the binding benchmark, which measures what the
binding adds over Rust: `just go bench`, `just py bench`, `just kt bench`,
`just cpp bench`, and `just swift bench` (macOS), beside the
Rust baselines in `rs/moq-ffi/src/bench.rs`. Every runner runs the same
in-process rounds with no network: each publisher writes one group from the
driving thread while every subscriber reads it on its own task, and a round
waits for every subscriber. It sweeps frame sizes from 100 B to 1 MiB at one
publisher and subscriber, then 1/4 publishers by 1/4 subscribers at 1 KiB, and
times two sync calls (`sequence`, `info`). Each case reports delivered MB/s and
process CPU (user + system, every thread) per MB into
`$MOQ_BENCH_DIR/<runner>.json`. `MOQ_BENCH_SECONDS` sets each case's time
budget (default 1); every received frame is checked byte for byte.

MoQ's Weekly workflow runs these binding runners at a token budget as unmeasured
smoke checks so they keep working here: `just gh nightly bindings` on Linux, and
`just swift bench` in a separate macOS job. Binding overhead is no longer
measured against these runners in rust2 (its UniFFI fork and `just bench-ffi`
harness were retired); [rust2](https://github.com/kixel-ai/rust2/blob/main/bench/ffi/README.md)
now measures `rust2-ffi` bindings with `just ffi bench` against its own exporter
stand-in.

## Headless JS packages

Run these Bun benchmarks individually or together with the other CSV runners
in `just gh nightly js`. Each checks its results outside the timed section.

- `just js room-bench` measures delivery to 4, 16, or 64 listening participants.
  Over one simulated second a speaker publishes 1, 4, or 16 presence updates
  and chat messages each. Each tick also times one guest joining and leaving.
- `just js auth-bench` measures signing, verification, and path authorization
  with HS256, ES256, and EdDSA. The active key is last among 1, 16, or 256 keys.
  The requested path falls under the last of 1, 16, or 64 grants.
- `just js stats-bench` measures a prefix reader decoding and merging a burst
  of 1, 4, or 16 updates across 64, 512, or 4096 broadcasts. Each update
  increments one broadcast's byte count. Encoding runs outside the timer.

## Browser

Measure the JS transport, CMAF, and publish/watch paths in a real browser over
real WebTransport, against a temporary relay:

```bash
nix develop --command just bench-browser
nix develop --command just bench-browser origin/main
nix develop --command just bench-browser --smoke
```

`bench/browser/run.sh` bundles one set of pages per variant: `current`, `aa` (an
identical second bundle, so the A/A spread shows the noise floor), `copy` (one
extra copy of every received stream chunk injected into `@moq/net`, the control
that shows the suite can see a copy-heavy change), and `base` when a revision is
given. Each variant resolves `@moq/*` from its own checkout. Variants alternate
within each round, with the starting variant rotated, after one warmup round
(`--rounds`, `--warmup`, `--scenarios transport,cmaf,media,racing,stats`).

- `transport`: a publisher page writes 160 B through 1 MiB frames, a consumer page
  subscribes and reads them all. Connection setup and fixture generation stay
  outside the timed interval, which starts at SUBSCRIBE.
- `cmaf`: CMAF fragment decode of fixed audio (50 x 160 B) and video
  (a 64 KiB keyframe and 29 x 4 KiB) fixtures. Fixture loading stays outside
  the timed interval; no encoding or network runs in that interval.
- `media`: `@moq/publish` encodes a scrolling 1280x720 canvas at 30 fps (H.264,
  2.5 Mb/s, 1 s keyframes) and `@moq/watch` plays it on a 2D canvas. After a
  warmup, a 10 s window reports published, received, decoded and presented frame
  rates, decode backlog, frames decoded but never painted, decoder queue depth,
  long tasks, and the watcher's heap slope. Frame counters are read at the
  window's edges, so decoded-but-unpainted can be off by a frame or two; decoder
  queue depth (mean, and maximum within the window) comes from a thin
  `VideoDecoder` wrapper present in every pass.
- `racing`: one page dials `Connection.connect` repeatedly, closing each session
  before the next, to measure what the WebSocket fallback's win history keeps and
  what it saves. Each URL's reconnects dial in order. From a 16 URL x 4 reconnect
  x 256 character base, dialed one at a time, the sweep varies one axis at a
  time: 1 and 128 URLs, 1 and 16 reconnects, 64 and 2048 characters, and a query
  rotated on every reconnect, as a refreshed token would be. The 128 URL shape
  dials 8 URLs at once to finish; the browser opens one WebSocket to an address
  at a time, so only its retention compares. Modes refuse WebTransport so
  WebSocket wins (`websocket`, and `alternate` with its own fallback URL), leave
  it open (`webtransport`, and `disabled` without a fallback), or refuse only each
  URL's first dial and then race twice more with it open (`sticky`). The refusal
  throws from the page's `WebTransport` constructor, as a blocked network fails,
  so the first fallback waits 200 ms. A WebSocket win skips that wait for the
  same host and port for five minutes or until QUIC wins. Each sample reports dial latency per
  reconnect and the WebSocket win fraction. After the pool's linger and a forced
  collection, a heap snapshot counts the flat strings still holding the run's URL
  marker, with their V8 object bytes and characters. A forced arm's winner is
  checked; an open race's is only reported.
- `stats`: one page holds `Moq.Connection` handles open while they do nothing
  else, to measure local send-rate sampling. Distinct reconnect loops (1, 4, 16)
  cross reservations held on each (0, 1, 4); receive-only playback of a 30 fps
  track, pooled connections inside the linger window after their last handle
  closed, four identical pooled handles (one connection, the control) and qmux
  complete the sweep. After a settle, a 2 s window (1.2 s for linger) reports
  `getStats` calls and `setTimeout` calls per second, main-thread and process
  CPU, and how many reservations hold a send-rate slice. `stats resume` releases
  and re-takes a reservation ten times, 500 ms apart, timing its first slice.
  Shipping Chromium has no `WebTransport.getStats()`, so this scenario runs in a
  second browser with `--enable-blink-features=WebTransportStats`; its `absent`
  shapes delete the method again, as shipping Chromium and Safari present it. The
  `copy` control does not run here: nothing receives stream chunks in bulk.

Costs are split by where they run. Main-thread CPU is CDP `TaskDuration` in
thread ticks; process CPU is each page's renderer (every thread, including
software decode) plus the browser's shared network service process, where
WebTransport and QUIC run, and the GPU and browser processes. Separate passes
keep instrumentation out of timed samples: a traced pass retains a gzipped Chrome
trace per workload and reports GC pauses and reclaimed JS heap; a counted pass
wraps typed-array constructors, `set` and `slice` to report JS-visible bytes
copied and allocated per payload byte during delivery, with connection setup
subtracted (for `stats`, V8's sampling heap profiler reports every byte the
window allocated, collected or not); a probed pass reads each presented
frame's painted id back to report frame delay percentiles. The `stats` call
counters are one increment per call and run in every pass. Native copies inside
WebTransport and WebCodecs are unavailable, and the report says so.

Chromium runs headless with `--disable-gpu`, so decode and rendering are
software on every host, and with background throttling disabled. A page that is
not visible fails the run. `report.json` keeps every raw sample with host load,
the browser version, flags and per-page environment, source revisions, a
per-variant summary, and paired per-round deltas against `current` with their
range and whether the sign held. The pairs are `current` against `base`, and each
control (`aa`, `copy`) against `current`. `BROWSER_BIN` runs an identified local
browser instead of Playwright's Chromium.

Read process CPU with its granularity in mind: Chromium reports it in 10 ms ticks,
so a sub-second transport sample carries a few percent of quantization; main-thread
CPU has microsecond resolution. The renderer's process CPU minus its main thread
is mostly software decode, compositing, and GC helper threads. On a shared host the
A/A spread is wide, so a single extra copy shows reliably in the counted pass, not
in timing; compare timing only across a change larger than the `aa` range.

Every transport frame carries its index and a patterned payload: timed passes
check sampled bytes, the counted pass checks every byte, and frame counts and an
order-independent digest must match, so skipped work cannot read as a speedup.
CMAF output is decoded and checked byte for byte in a separate call after each
phase's CPU and trace snapshots.
Crashes, wrong bytes, missing frames, a window that presents nothing, a racing
dial that fails or a forced racing arm won by the other transport, a stats
window whose reservations hold more or fewer send-rate slices than the transport
can give (every one over WebTransport with `getStats()`, none over qmux or
without it), a resume cycle that never gets its slice, or an unavailable CPU
clock fail the run; timing never does. Weekly runs
`--smoke`, whose racing sweep runs every mode and a rotated query at 4 URLs x 2
reconnects x 64 characters, and keeps its run directory as the `bench-browser`
artifact. `consoles.jsonl` beside `report.json` retains page console messages and
uncaught errors, including failed setup and samples. Each entry identifies its
page, role, variant, workload, round and pass; `time` is Unix milliseconds.
Console levels do not change the benchmark's existing failure checks.

The in-memory frame, retained-history, gap ledger, bandwidth allocation, cached-group
replay, resume-history, buffered-group, and peer grant paths also run directly in Chromium:

```bash
nix develop --command bun bench/browser/micro.ts --bench frames --out .tmp/frames.json base=/path/to/release current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench drift --out .tmp/drift.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench ledger --out .tmp/ledger.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench bandwidth --out .tmp/bandwidth.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench replay --out .tmp/replay.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench resume-history --out .tmp/resume-history.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench buffered --out .tmp/buffered.json before=/path/to/main current=. aa=.
```

Each variant uses its own workspace source and a persistent, cross-origin isolated
page, so `performance.now()` resolves 5 µs rather than 100 µs, with one full
warmup before three alternating measured rounds. `aa` must bundle identically to
`current`. The JSON preserves every CSV sample and the browser version. Replay
and resume-history also record each variant's main-thread GC count, pause and
reclaimed heap and the rows from one traced run after the timed rounds. `frames`
runs the checkout's existing `js/net/bench/frames.ts`; `drift` uses the same fixture
against every checkout, sweeping retained groups, publishers, and readers. Replay
and group setup stay outside drift timing; each parked read checks its live
payload. `ledger` uses one fixture against every checkout's internal ledger, sweeping
ascending, descending, shuffled, and rolling-expiration arrivals over the retained
gap count. It includes each arrival's expiration and coverage checks. `bandwidth`
uses one fixture against every checkout's allocator, sweeping connections,
reservations, priority tiers, idle reservations and observers. It times an estimate
change, a demand change and a ceiling change until the allocator republishes, and a
peek of every reservation, checking every grant against a reference division. Its
Rust counterpart is `just bench -- -p moq-net --features _fuzz --bench bandwidth`, and
`BANDWIDTH_COUNTS=<iterations> cargo bench -p moq-net --features _fuzz --bench bandwidth`
prints allocations and wakes per operation instead of timing.
The drift sweep includes untimed controls and timed groups whose timestamps
never decrease, independently varying publisher and reader counts and retained history.
Its `time_mode` column is 0 for untimed, 1 for millisecond timestamps, and 2
for mixed millisecond/microsecond timestamps, which exercise exact cross-scale
comparison.

`buffered` drives every checkout's `@moq/hang` container consumer with one fixture,
sweeping buffered groups against frames per group, then publishers against players.
`steady` reads each frame as it lands (its `ns_per_op` is the frame delay);
`lookahead` and `sparse` decode every group before draining them, in order or
shuffled with a missing sequence between groups; `burst` times only the arrival
that skips every buffered group once the max delay drops to zero, per skipped group.
Each case checks its exact buffered ranges, timestamp order and payloads, and that
skipped groups are closed; `gaps` and `warnings` must match between variants.

`replay` sweeps retained groups (64, 512, 2048) against subscribers (1, 8) for
monotonic, reverse, and shuffled arrivals. `join` rows time each subscriber
joining the cache and replaying every retained group; `append` rows time each of
64 arrivals fanned into every subscriber's unread backlog, landing inside the
backlog for reverse and shuffled orders. `max_us` is the slowest single operation,
the longest the event loop was held. An untimed pass first prints each shape's
`Array.prototype.sort` calls, elements and comparator visits, ahead of the timing
header so the weekly report keeps only timings as series. Every subscriber then
drains, requiring each sequence once, ascending, with its payload. Each shape then
closes its readers and track and advances its own manual clock past cache expiry,
outside timing, so completed shapes cannot accumulate through prune timers.

`resume-history` moves long-lived logical fronts across lite sessions over the
in-memory transport, make-before-break as a session draining after GOAWAY does.
It sweeps fronts, names read per route, and route count, with `stable` names
(the same ones on every route) against `churn` (new names first answered by each
route), each read by info lookup, fetch, or subscription and then closed. Once a
manual clock ages out every cache, asynchronous major collections from Chromium's
exposed `gc` run without stack heap pointers, so dead stack slots cannot pin a route
even under tracing. Chromium compiles on the main thread here
(`--no-concurrent-recompilation`): a queued background optimization job holds its
closure's context strongly, so a cold run would otherwise keep a route a hot closure
captured until the job landed. Weak references count the retired routes' sessions, transports,
broadcast handles, and delivered payload buffers still reachable. These counts are exact,
so any nonzero one in a timed or traced pass fails the run once every sample is
written, leaving a retaining `before` revision's counts in the JSON. A concluded control must release everything,
or the fixture fails. `size_bytes` is the JS heap the fronts and their serving
route hold, from Chromium's precise memory info; `serve_us` and
`read_us` include no setup. Bun's collector scans its
stack conservatively, so the fixture refuses to run there.

The browser smoke lane preserves one measured round of all seven fixtures, and drift,
ledger, bandwidth, replay and buffered also run in the weekly JS benchmark leg. Timing is
observational, with the A/A spread showing the host's noise floor.

## Prefix and container coverage

Rust bench coverage includes `moq-net`'s `prefixes` (collecting a peer
grant's prefixes and comparing them with the previous grant, swept over encoded
size up to a whole `AUTH_OK`) and `moq-mux`'s
`containers` (CMAF and Annex-B import/export). Container cases vary frame count
and payload size; CMAF also varies track count, with rates in frames.
Fixture generation, publisher setup and destruction stay outside timing.
Weekly times `prefixes` in the `rust-bench` group and `containers` in `rust-shared`.

## Media path copies

`moq-mux`'s `media_paths` target shows how often each media path buffers a payload: LOC
encode and decode, FLV, H.265 and AV1 import, MPEG-TS passthrough, and MKV export.

```bash
nix develop --command just bench -- -p moq-mux --bench media_paths
nix develop --command nix run .#swole -- sim origin/main -- -p moq-mux --bench media_paths
```

Throughput counts payload bytes (the whole file for FLV audio and TS), so at 64 KiB frames,
where fixed costs vanish, `alloc_bytes/byte` reads as how many times a path allocates for each
payload. Copies into a buffer it reuses show only in instructions. `sim` on x86-64 Linux gives
both exactly; `bench` counts no allocations on ARM Linux. Frames are captures from the
repository's fixtures, plus the same frames or synthetic H.264 padded to 4 and 64 KiB, and every
setup checks the path's whole output. Weekly times it in `rust-extra`.

## Auth verification

`moq-auth`'s `verify` target measures what `moq auth serve` spends on one JWT:

```bash
nix develop --command just bench -- --manifest-path "$PWD/rs/moq-auth/Cargo.toml" --bench verify
```

`decide` runs `Policy::decide` end to end for every supported algorithm against a
key file, a key directory and a one-key set, rereading and importing the key as the
server does per request. `stage` times each part alone: the async file read beside a
blocking one, key and set parsing, header decoding, `kid` lookup, import, and
verification with a fresh (`verify_cold`) or already used (`verify_warm`) key. `set`
sweeps the set size (1, 16, 256) against a first, last or missing `kid`; `refuse`
covers expired, forged, unknown-`kid`, `kid`-less and malformed tokens. `clients`
runs 1, 16 or 64 concurrent requests on a four-worker runtime against one key, a
16-key directory or a 16-key set, plus a refusal burst and a key replaced and
removed by atomic rename during the requests. `sessions` times a `connect` and `end` while the
server's session limits count 0, 1024 or 16384 other live sessions. `http` is one
HS256 or ES256 `connect` as a relay sends it, a `POST /` over loopback TCP, which
puts the verification in scale.

Validity checks read a manual clock, so every run decides alike. Set
`VERIFY_FIXTURE` to a directory to reuse its keys and tokens across runs. It runs
weekly in the `rust-standalone` group.

## Weekly trends

<https://git.moq.dev/bench/> is one static table of every weekly series,
linked from the [reports](https://git.moq.dev/) root with every other
report. Each row shows the newest value, its baseline, the change, and a
sparkline of the last 30 points. The baseline is the median of the
previous 7 points. A change beyond both 10% of the baseline and 3 times those
points' median absolute deviation is flagged, so each series' own noise sets its
bar: red is worse and green is better, by the series' direction (time, CPU,
instructions, size, and ratios lower; throughput higher). Flagged rows open at the top, worst
first; everything else sits in a collapsed section per source, behind a text
filter. A series with fewer than 8 points is grey.

A failed or cancelled source records no point, so its section is grey and
marked stale with the date and commit of its last measurement; it is never
flagged as a new result. A series missing from its source's newest run was
retired and leaves the table. Re-runs of the same commit collapse to the latest
point.

The Weekly workflow keeps history in the public `pages-moq-dev` Backblaze B2
bucket (`sh/gh/pages-bucket.sh`) as `bench/history.json`: each recorded commit
once, by ID, and each series' values across the commits it spans. The publisher
runs only on `main`, serializes history writes, renders the table from that
history even when every source failed, and deploys the site explicitly by the
uploaded artifact's ID, so re-running its job in place deploys that attempt's upload.

The table includes these measurements:

- Each Rust bench target's benchmarks, timed by swole: the median wall-clock
  nanoseconds per call at this commit (a self-timed benchmark's is the
  duration it returns, which kuic's `receive` and `receive_bursts` targets
  measure as the server's thread CPU), named `rust/<label>/<benchmark>`, such
  as `rust/net/rs/moq-net/benches/varint.rs::lite_varint::encode[Video/moq-lite-07]`. The label is
  the group's swole run, so a workspace of its own (`qmux`, `auth`) stays
  apart. A label that times no benchmark at this commit fails its group. The
  paired comparison below assesses a change.
- The CSV tables the JS benchmarks and the Rust benchmark tests print. A header
  line names the columns; the time columns (`ns`, `us`, `ms`, and their
  per-operation variants such as `ns_per_frame` or `plain_ns_per_read`),
  `size_bytes`, `peak_bytes`, `wire_bytes`, `retained_bytes`, `announce_streams`, `mib_per_s`, and `*_packets` and `*_messages`
  columns are measurements, and every other column is a workload dimension in each series
  name, so print outcomes only in measured columns. The Rust benchmark tests
  (`just gh nightly rust-test` and `rust-test-apps`) run in release builds, one at a time, under
  nextest's `bench` profile, which keeps each test's output in a JUnit report;
  their series are named by package and test path, such as
  `rust-test/kongest/gcc/bench/benchmark_per_packet`. A test with no runnable
  path prints only `# benchmark skipped: REASON`; the report omits that capability
  skip while rejecting an empty table or missing measurements.
- Shipping sizes, in bytes: the release artifacts and JS
  bundles the [size report](../sh/size/README.md) measures, imported from the latest completed measurement
  at its original commit, even when its growth check fails. Release build times stay out.
- Video quality, from the [video-quality harness](../test/video-quality/README.md):
  each row's mean and minimum VMAF (unit `vmaf`, higher is better) and its worst
  GoP pop ratio (`x`, lower is better), recorded even when a budget breach fails the job.

Hosted runners vary across nights, so a trend flag prompts a look at the paired
comparison rather than proving a regression.
Malformed, empty, nonfinite, or duplicate measurements fail validation. The
weekly artifacts retain the reports, raw JS output, nextest JUnit reports, and
each swole run's `--report` JSON, with every measure it took (CPU time, page
faults, context switches, and the perf counters the runner allows), for 45 days. Relay load, audio
quality, and the binding runners (unmeasured smoke checks, above) do not enter the
table.

Render the table from the published history:

```bash
mkdir -p .tmp/pages
bucket=https://f005.backblazeb2.com/file/pages-moq-dev
curl -fsSo .tmp/pages/history.json "$bucket/bench/history.json"
curl -fsSo .tmp/pages/paired.json "$bucket/site/bench/paired.json"
nix develop --command just gh benchmark-report index .tmp/pages/history.json .tmp/pages/bench --paired .tmp/pages/paired.json
```

Then open `.tmp/pages/bench/index.html`. Without `--commit`, the newest
recorded commit counts as current. Reproduce the measurements locally:

```bash
nix develop --command just gh nightly rust-bench
nix develop --command just gh nightly js
```

These write `target/bench/nightly/{rust-bench,js}/report.json`, and each Rust
label's swole report under `swole/`. For a focused Rust run through the same
report:

```bash
mkdir -p .tmp/prefixes/swole
nix develop --command just bench --report .tmp/prefixes/swole/prefixes.json -- -p moq-net --bench prefixes
nix develop --command just gh benchmark-report rust .tmp/prefixes .tmp/prefixes/report.json
```

A new source uploads a `bench-*` artifact containing `report.json`, a nonempty
JSON array of `{ "name": "case/dimensions", "unit": "ns", "value": 123 }`,
and `outcome.json` containing `{ "status": "success" }`. Names must be unique
within a source; dimensions belong in the name. Supported units are `ns`, `us`,
`µs`, `ms`, `s`, `ms/MB`, `x`, `bytes`, `B`, `MiB`, `packets`, `messages`, `streams`,
`instructions`, `MB/s`, `MiB/s`, `B/s`, `ops/s`, `frames/s`, `frames`, and `vmaf`. Optional `range` and `extra` fields retain uncertainty
and context. Validate and combine sources into one night's `report.json` with
`just gh benchmark-report prepare INPUT_DIRECTORY OUTPUT_DIRECTORY`; extending
the table requires no new renderer or history file. A source's `paired.json`, as
`just gh benchmark-report rust` writes for a paired run, joins the paired comparison.

### Paired comparison

Weekly's Rust bench groups (`rust-bench`, `rust-session`, `rust-track`,
`rust-shared`, `rust-relay`, `rust-gateways`, `rust-extra`, `rust-standalone` and `rust-uring`;
`rust-relay-burst` is timed alone, as its reconnect-burst section says)
run `swole bench` paired with the last
scheduled commit that ran that group, on the same runner, so week-to-week runner
variance drops out. swole builds the base in its own worktree, then times each
benchmark both sides have in two processes alive together, alternating which
side samples first in each pair. A change is the median of the pairs' ratios
(head/base) with a 95% interval from the order statistics around it. A
benchmark whose whole interval is more than 10% slower is a regression and
fails its job after the upload, so the Alert workflow reports the failed Weekly run;
one whose whole interval is more than 10% faster is listed as faster, and the
rest as unchanged. Coarse or mixed timing windows can withhold a directional verdict as
`unresolved`, with a reason such as `mixed_window` or `short_per_call_window`. Such a row is
reported for visibility and does not fail the gate. A benchmark only one side has is reported as new or
removed, as is every benchmark of a base target from before swole's harness
written with Criterion, which swole times as none. A base target that runs
neither harness, such as one with a plain `main`, fails its pair. When a pair
fails, as when the base cannot build or run, its head is timed alone: the run
keeps its trend points, the comparison lists those benchmarks as unpaired, and
the gate fails the job after the upload. A head that fails alone too fails the
job without a report.

swole refuses a harness that speaks another protocol, so a base that pins another
`swole` is paired as a commit holding that base with this commit's `swole`
(`bench/swole_base.py`), as `just bench <base>` does too. The comparison still
names the base, while swole's own report and output name that commit. When such a pair fails and the base's benchmarks compile with their own
`swole` but not with this commit's, the comparison lists them as mismatched, a
pair skipped for a `swole` version mismatch, instead of unpaired.

Pairing cancels load common to both samples of a pair, but not load that slows
one side more, which a hosted runner's neighbors can; the 10% bar leaves room
for that until A/A runs on the hosted runner measure how far it reaches.

The table page shows the latest comparison above the trend: regressions,
faster benchmarks, those measured on one side only, and the rest.
`bench/paired.json` on the site holds every benchmark. A dispatched Weekly run's
`bench-base` input compares against another revision in `main`'s history (the
job refuses any other, since it holds an OIDC token); its own commit on `main`
gives an A/A run.

Reproduce a paired group locally against any revision; `previous-nightly`
uses `gh` to find the last scheduled Weekly run that reached the group's workload.
It also checks historical Nightly runs during the transition. Set `BENCH_JOB` to
the group name in `.github/workflows/suite-weekly.yml`.

```bash
nix develop --command env BENCH_JOB='Rust bench targets' BENCH_BASE=previous-nightly just gh nightly rust-bench
nix develop --command just gh benchmark-report gate target/bench/nightly/rust-bench
```

swole keeps the base's worktree and its build under `~/.cache/swole` for the
next run; delete the directory, then `git worktree prune`, to reclaim them.

### Instruction counts

The Instructions workflow counts each deterministic bench's instructions every
night on `main`, on a hosted runner, under SwoleSim, the simulator in
[swole](https://github.com/kixel-ai/swole). Each
benchmark runs alone in its own SwoleSim process and counts once, so a change of
a few percent shows without pairing. SwoleSim pins each counted process's randomness,
clock, and addresses, so the same code counts the
same at any `--jobs`, host load, or checkout path. Beside
each count, swole writes its estimated cycles, which weigh SwoleSim's simulated
cache misses and branch mispredicts. A count sees no syscall's kernel work, and
holds whatever another thread ran beside the call, which swole counts five
times to take the median, so `sh/rs/instructions.sh` selects only
single-threaded targets without real I/O, and Weekly keeps timing every bench.
Nothing gates on it.

Instruction builds bypass the `mbx` Cargo shim, including both sides of a
comparison and in the nightly workflow. They build into `target/instructions`
(under `CARGO_TARGET_DIR` if set) to keep earlier shim-built objects out. The
shim's learned incremental builds could change a count by up to 0.7% after a
comment-only edit. Existing nightly instruction series rebaseline at the switch
to plain Cargo, so a one-time shift at that commit can come from the build
change alone.

kuic's counted receive and send rows batch operations on warmed connections.
The endpoint handshake row starts 64 fresh client/server pairs with plaintext
crypto, with pair teardown outside the count. The `endpoint_tls` rows are the
only ones on real TLS, the process's rustls provider: 16 handshakes, and 1 MiB
of full 1-RTT packets on a connection warmed past its first key update.
`just bench-kuic count` compares the full counted `endpoint`, `receive`,
`sent_packets`, and `streams` targets, including `connection_blocked` and
`send_write_grouped`'s window writes on a send-grouped stream, against the PR's
merge-base with `main` (see [kuic](#kuic)).

Each count's measure names the environment it ran in, such as `instructions
(x86_64-9d154cd7ab99)` and `estimated cycles (x86_64-9d154cd7ab99)`: SwoleSim's
version and guest CPU (the host's, less the features it hides), glibc's tunables,
the libc the benches link, from moq's dev shell, and the cache and branch
simulation with its cycle model. Counts compare only within one fingerprint, and a
bump that moves any of them starts new series, as the switch from Valgrind to
SwoleSim did. A matching fingerprint reproduces CI's counts exactly. On x86-64 Linux:

```bash
nix develop --command just rs instructions fingerprint
nix develop --command just rs instructions run --out metrics.json
nix develop --command just rs instructions compare origin/main  # a table of each bench's change
nix develop --command just rs instructions inspect <benchmark> origin/main  # the functions and lines that moved it
```

Add `--benchmarks <file>`, one name a line, to count only those benchmarks and
build only the bench targets of their names, plus any target of the same name in
another listed package, since Cargo's `--bench` takes no package. A name the
commit lacks fails the run; `run` with `--allow-missing` counts the rest and
names the missing ones on stderr and in a GitHub Actions job summary, failing
only when the commit has none of them. `compare` counts the base and the working tree from one
worktree under `~/.cache/swole`, so a path the build compiles in moves
neither side, and selects each side's packages and targets from what that side
has, so a package or target only one side has reads as added or removed. It
keeps the worktree and its build for the next compare; delete the directory, then `git worktree prune`, to reclaim
them.

### Kixel Quest

The Instructions and Weekly workflows post what they measured to
[Kixel Quest](https://kixel.quest) with `quest ci post` (`just gh ci-post`), which
turns a regression into an investigation quest in `quest/0/`. It bisects one to the landing that caused it by dispatching the
Instructions workflow on a `kixel-bisect/<run>/<commit>` branch, with its
`benchmarks` input naming the suspects, so each step builds and counts only
those. A step at a commit lacking some suspects counts the rest
(`--allow-missing`), and Kixel Quest reads the missing ones as skipped there,
not clean. The Instructions workflow posts swole's `metrics.json`, which
swole checks against Kixel Quest's limits as it writes it; Weekly reports
every successful source's report, without its `bench-*` prefix (`just gh
benchmark-report nightly-metrics`). Only samples measured at the run's own commit
are posted, so a paired comparison's base is left out. A benchmark CSV column becomes a measure of
its row. Kixel Quest reads at most 8 MiB of each metrics file, and a full Weekly run
writes about 0.87 MiB, so the step fails rather than post more.

## JS edit loop

`quest gate python3 bench/js-loop.py` times `sh/js/workspace.py check` and `test`
(wall and child CPU) after a one-line `@moq/net` edit that keeps its declarations,
one that changes an internal declaration, one that changes public TSDoc, and one
from a clean build, restoring the file after each
sample. `--actions`, `--scenarios` and `--samples` narrow a run.

## Local check capacity

Prepare the same warm dependencies and artifacts in each isolated checkout, then
compare solo and concurrent suites with their actual worker counts:

```bash
just bench-local --checkout "$PWD" --checkout /path/to/another/checkout \
  --workers 1 4 8 24 --samples 3 --cache warm -- \
  cargo nextest run --locked -p moq-net --lib
```

Each JSON record retains host load, configured workers and lanes, admission
delay, work wall time, total wall time, and child CPU time. Logs stay under each
checkout's `.tmp/local-bench/`. To compare Bun workspace fanout, repeat with
the same `bun run --filter=... test` command, then add `--sequential`. To compare
the module lanes `just check` runs at once, sweep `--jobs 1 3` over
`bash sh/dispatch.sh check BASE`, which is then admitted once as a whole.
Admission remains outside the suite's timeout clocks. Use separate checkouts to
avoid measuring Cargo's artifact lock instead of competing work.

`local.py` starts its workers without the benchmark lock's descriptor, which
`quest gate` and Bun would close anyway, so only `local.py` itself holds the
lock. Every exit of `local.py` stops its workers first. On Linux a SIGKILL or
OOM kill does too, even inside a Quest scope: each worker watches `local.py`
through a pidfd and stops once it exits. macOS has no pidfd, so there killing
`local.py` with SIGKILL frees the lock while its workers keep measuring until
their own gates exit, an accepted gap. Stop it with Ctrl-C or SIGTERM instead.

## Congestion control

`just bench-cc` compares congestion control across kuic, moq-noq-proto, and
quinn-proto on a deterministic, zero-random-loss bufferbloat simulator and
rewrites its committed scorecard. It holds no benchmark lock: it runs on a
virtual clock, so host load cannot move its numbers. See
[cc-sim/README.md](cc-sim/README.md).
