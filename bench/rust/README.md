# Rust benchmarks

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
every target behind `required-features`, most of moq-net's among them. The Weekly groups split
the targets the [instruction counts](../weekly/README.md#instruction-counts) leave out into jobs:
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

## H.264 software codecs

`moq-video`'s `h264` target compares `kodecs-h264` and `openh264` through the inline
codecs. Each call opens a codec, processes 30 frames and flushes it. Throughput
counts output frames. Setup checks both decoders agree byte for byte on moving
Constrained Baseline clips at 360p, 720p and 1080p and a 720p High profile clip
with CABAC and B-frames. Encoding uses the same moving I420 input for both
backends with frame drops disabled. At 30 fps the Rust encoder requests one,
one and two threads respectively, and at 1080p60 it requests four, subject to
available parallelism. Setup decodes each encoder's output to check all 30 frames.
OpenH264 warns that disabling frame skips can let it exceed the bitrate target.
For picture quality, see the [VMAF suite](../../test/video-quality/README.md).

The harness runs on a dedicated thread while the main thread waits. This keeps
Swole from pinning short-lived encoder workers to one CPU on Linux hosts
without performance counters. Its `threaded` label therefore covers every case.
On Linux, check Swole's per-case CPU list before interpreting 1080p results.

On x86-64, put NASM on `PATH` **before** building. Without it OpenH264 silently
omits its assembly, and adding it later does not trigger a rebuild. From the dev
shell, clean any prior release build of that dependency and verify the symbols:

```bash
cargo clean --release -p openh264-sys2
nix shell nixpkgs#nasm -c just bench -- -p moq-video --features openh264,kodecs-h264-encode --bench h264
nm --defined-only target/release/build/openh264-sys2-*/out/*.a | grep -E ' T .*_(sse2|avx2)$'
```

On AArch64 run the same `just bench` command directly and check for NEON symbols.

## Sessions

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

## Datagrams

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

## Native transport

Native transport allocation cost is measured through moq-net's real poll interface,
including QUIC opens, writes, receive leases and FINs, on long-lived loopback connections:

```bash
nix develop --command just bench -- -p moq-tokio --bench fanout
```

swole counts each call's allocations and allocated bytes beside its time; setup
and teardown stay outside them. All QUIC tasks run on the benchmark's
current-thread runtime. Payload size and streams per batch vary independently.
Every delivered payload is compared byte for byte. It runs weekly.

## Connecting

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

## Reconnect burst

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
Weekly times the 100-client fleet in `rust-relay` and the larger two in
`rust-relay-burst`, which is never paired, since they would not fit the hour twice. A seed replays
every simulated measure exactly; `KIO_SIM_SEED` picks another.

## Simulated relay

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
at the live edge, and fails unless every group they name arrives. `tunnel_setup` dials 1:1
tunnels (1, 64 at once) across relays (1, 2, 4) with each request sent beside its dial or once
the tunnel is accepted, and fails unless every reply takes the one round trip, or two, that it
says; it records each as delivery. `tunnel_bulk` sends bulk tunnels (1, 8, 64) of 64 and 512 KB
through two relays to a client behind a 4 MB/s link with a second of queue, half of them
unread until the rest are done, beside an interactive tunnel, and fails unless every byte
arrives; it records the interactive round trips as delivery and the bulk's share of the link
as `goodput_percent`. `flow_load` sends 1000-byte datagrams on flows (1, 8, 64) offering half
or twice what that link carries, beside the same tunnel, and fails if half loses any; it
records each datagram as delivery, with `lost_percent`, `goodput_percent`, the tunnel's
`ping_max_us`, and the longest another flow took to open and end meanwhile, `turnover_max_us`.
`push_fan_in` pushes a track from each of 1, 16, and 128 clients through two relays to one
collector behind a 1 MB/s link with 250 ms of queue, offering it 50, 100, and 200% of its rate,
and fails unless each push arrives once and ends cleanly and, below 100%, every group arrives;
it records the share of the link whole groups took as `goodput_percent`. Each case runs one
seed, `KIO_SIM_SEED` or the first default, since queueing alone draws nothing from it, and
returns the relays' state, so `retained_bytes` reads what they hold once the run ends. It runs
weekly in its own leg on x86-64, timing its head alone, since a paired run of calls this long
outgrows the hour. It stays out of the nightly instruction count for the same reason; count it
locally with `nix run .#swole -- sim -- -p moq-relay --features test-support --bench relay_sim`.

## Gateways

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

## io\_uring

The io\_uring `web_headers` target varies stalled partial headers independently of ready uni/bi
streams. The shared integration test also completes every fragmented header and checks its payload
and FIN, so a busy peer cannot hide a parser or stream-credit failure behind fast ready streams. It
runs in the weekly io\_uring leg:

```bash
nix develop --command just bench -- -p moq-uring --bench web_headers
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

## qmux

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
and version sweep is currently deferred.

## Prefix and container coverage

Rust bench coverage includes `moq-net`'s `prefixes` (collecting a peer
grant's prefixes and comparing them with the previous grant, swept over encoded
size up to a whole `AUTH_OK`) and `moq-mux`'s
`containers` (CMAF and Annex-B import/export). Container cases vary frame count
and payload size; CMAF also varies track count, with rates in frames.
Fixture generation, publisher setup and destruction stay outside timing.
The nightly [instruction counts](../weekly/README.md#instruction-counts) cover both targets.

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
setup checks the path's whole output. The nightly [instruction counts](../weekly/README.md#instruction-counts) cover it.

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
