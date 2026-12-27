---
title: MoQ benchmarks
description: Reproduce browser frame delay, relay memory and fan-out, congestion control, and download sizes under measured conditions.
---

# MoQ benchmarks

The [weekly scorecard](https://git.moq.dev/bench/) tracks download sizes,
Rust timings, and video quality. To set a latency budget, measure [browser playback](#browser-playback)
over your own network. To size a relay, measure [idle memory and delivery costs](#relay-sizing)
separately with your traffic mix.

Run the commands from the [repository](https://github.com/moq-dev/moq) root
inside [`nix develop`](/setup/dev). Use the linked revisions for historical results.
Dates are UTC.

## Browser playback

The [media benchmark](https://github.com/moq-dev/moq/blob/main/bench/browser/page/media.ts)
matches frame IDs between a scrolling canvas in one Chromium tab and a player
in another. This approximates glass-to-glass delay from paint to presentation.
It excludes camera capture, physical display latency, and any delay across
the Internet. Time to first frame (TTFF) runs from the viewer starting setup
(including the connection) until it paints its first frame. The publisher is
already running.

On 2026-12-27, [the media driver](https://github.com/moq-dev/moq/blob/f3f0c142c6059a1045eec54be8e85952820c6839/bench/browser/driver.ts)
ran on a shared 128-core Linux arm64 host (Neoverse V3). Headless Chromium
156.0.8078.4 used software rendering and codecs with a local release relay
over WebTransport. Video was 1280×720 at 30 fps, H.264 capped at 2.5 Mbit/s
with a 1 s keyframe interval. Audio was muted.

| Measurement | Median | Spread |
| --- | ---: | --- |
| Time to first frame, 5 starts | 250.4 ms | 139.8–308.3 ms |
| Paint to presentation, 301 matched frames | 54.4 ms | p95 61.3 ms, p99 61.8 ms |

The driver rotated the current build and two controls. These numbers use
only the current build. After one warmup round, five timed rounds measured
startup. A separate pass read back frame IDs over 10 s, starting 3 s after
the first frame.

```sh
just bench-browser --scenarios media
```

This command stopped at a [frame microbenchmark](https://github.com/moq-dev/moq/issues/14440)
on this host. We ran the media driver separately with the same media settings.

::: details Reproduce just the playback measurement

Start the relay in one terminal and leave it running.

```sh
cargo run --locked --release -p moq-relay -- bench/browser/relay.toml
```

In a second terminal, build the three variants and run the driver.

```sh
uv run --no-project python sh/js/install.py frozen
out="$PWD/.tmp/media"
cd bench/browser
bun build.ts "$out/dist" current=../.. aa=../.. copy=../..:copy
bun driver.ts --relay http://127.0.0.1:4460 --dist "$out/dist" \
  --out "$out" --variants current,aa,copy --scenarios media
```

In [`report.json`](https://github.com/moq-dev/moq/tree/main/bench/browser)
under `.tmp/media`, filter `samples` to `variant == "current"`. Read
`metrics.first_frame_ms` for `timed` rounds 1–5 and the `frame_delay`
percentiles for the `probed` pass. Stop the relay with Ctrl+C.

:::

## Relay sizing

### Traffic and memory

On 2026-12-16, the [release comparison](https://github.com/moq-dev/moq/blob/e9fa088dcdfe12b23a78bfdfce932a118346e836/.github/release-perf.md#dedicated-quic-io-2026-12-16)
ran a [release-profile relay](https://github.com/moq-dev/moq/commit/efa4bd4921fa1e16244395676b6dab1b16f9c18e)
on CPU 10 of an aarch64 Linux host with `TOKIO_WORKER_THREADS=64`.
An [unpinned generator](https://github.com/moq-dev/moq/commit/0d960c539d95a2492be5aecf953afaa092db6292)
sent 300-byte chat messages at 10 Hz from one publisher to 2,000 viewers
over loopback QUIC (lite-07). Every viewer joined, with zero groups lost.

| Chat metric | Median of 10 runs | Range |
| --- | ---: | ---: |
| Delivered frames/s | 19,893 | 19,588–20,262 |
| Relay CPU per delivered frame | 45.9 µs | 45.2–46.8 µs |
| Peak resident memory | 534.4 MiB | 519.4–540.3 MiB |
| Lifetime p99 delivery delay | 1,788 ms | 1,729–1,806 ms |

These are the candidate runs paired with [release](https://github.com/moq-dev/moq/commit/2942b7c20060b27a5e0f656adf91bffb8229f75e).
CPU and throughput cover the final 5 s of a 10 s run sampled every 500 ms.
Peak memory and lifetime p99 include the 2 s connection ramp.

**Idle connections.** On 2026-12-27, [this build](https://github.com/moq-dev/moq/commit/f3f0c142c6059a1045eec54be8e85952820c6839)
used four Tokio workers and jemalloc on a shared 128-core Linux arm64 host
(Neoverse V3). We opened 2,000 loopback WebTransport connections (lite-07)
over 10 s, with no publishing or subscribing. After the count held for 15 s,
resident memory had grown by **83.7 KiB per connection** in one unprofiled run.
A separate profiled run estimated **82.6 KiB of live heap per connection**.
Both runs verified the relay and generator counted all 2,000 connections.

```sh
just bench-relay "" quic
just bench-profile heap idle 4
```

The [relay suite](https://github.com/moq-dev/moq/blob/main/bench/run.sh) runs
the chat workload without the release comparison's CPU pin. Follow the linked
comparison for its exact placement and pairing. In the [idle profile](https://github.com/moq-dev/moq/tree/main/bench/profile),
use `control-RSS/c` for resident memory. Heap sampling adds its own bookkeeping.

### Slow viewers and reconnects

These [2026-12-20 simulations](https://github.com/moq-dev/moq/actions/runs/50650828222)
ran [the same revision](https://github.com/moq-dev/moq/commit/b0e333cfd6d800a5e647ff4bd24ba13d4a3f30df)
on four-vCPU Ubuntu 24.04 runners with seed 1. Times use the simulated clock.

[Slow viewer isolation](https://github.com/moq-dev/moq/blob/b0e333cfd6d800a5e647ff4bd24ba13d4a3f30df/rs/moq-relay/benches/relay_sim.rs)
ran on x86-64. One relay served 3 s of 720 kbit/s video and 64 kbit/s audio
to 64 viewers. Each hop added 10 ms one way. Half the viewers had 4× the
stream rate with 50 ms queues, the rest ½× with 2 s queues.

[Reconnect burst](https://github.com/moq-dev/moq/blob/b0e333cfd6d800a5e647ff4bd24ba13d4a3f30df/rs/moq-relay/benches/relay_reconnect_burst.rs)
ran on arm64. Each of 10,000 publishers had 1 Mbit/s each way, 20 ms one way,
and 500 ms queues. A fresh relay took the address after 1 s with a new reset key.

| Measurement | Result |
| --- | ---: |
| Fast viewers, groups received whole | 4,992 of 4,992 |
| Fast viewers, p99 from last frame published to group received | 27.918 ms |
| Slow viewers, groups evicted | 160 |
| Crash to all broadcasts available, explicit closes | 1,294 ms |
| Crash to all broadcasts available, silent failure | 13,342 ms |

```sh
KIO_SIM_SEED=1 just bench --report relay.json -- -p moq-relay --features test-support --bench relay_sim
KIO_SIM_SEED=1 RECONNECT_BURST_CLIENTS=10000 just bench --report burst.json -- -p moq-relay --features test-support --bench relay_reconnect_burst
```

Read the counters for `64viewers-50slow-seed1` and `10000-deep-{close,idle}`
under `benchmarks` → the matching case → `head`. Use `delivery_p99_us`
and `total_ms` for delivery and recovery. The `time` field counts host time.

## Congestion control

On 2026-12-27 we reran [the kuic simulator](https://github.com/moq-dev/moq/tree/f3f0c142c6059a1045eec54be8e85952820c6839/bench/cc-sim)
on Linux arm64 (Neoverse V3). It uses a virtual clock. Each cell averages seeds 1, 2, and 3.
The path has 40 ms round-trip time (RTT), a 1,200-byte MTU, and a drop-tail
queue on the upload. Packets drop only when the queue fills.

For a 30 s bulk upload at 4 Mbit/s, the table gives p95 queueing delay after
5 s of warmup. One bandwidth-delay product (BDP) is 20,000 bytes here.

| Controller | 1× BDP | 4× BDP | 16× BDP | 64× BDP |
| --- | ---: | ---: | ---: | ---: |
| KBR (default) | 37 ms | 43 ms | 43 ms | 43 ms |
| BBR3 | 37 ms | 43 ms | 43 ms | 43 ms |
| CUBIC | 38 ms | 154 ms | 636 ms | 2,559 ms |

The next two tests use an 80,000-byte queue with no competing traffic.

- **Bulk** drops from 4 to 1 Mbit/s at 10 s and returns to 4 Mbit/s at 20 s.
  Drain time ends when the 500 ms average queueing delay falls to one RTT or less.
- **Simulcast** drops from 4 Mbit/s to 500 kbit/s at 10 s, recovers at 30 s,
  and ends at 50 s. After 5 s at the top rate, the 30 fps sender chooses
  between 0.25, 1, 2.5, and 4 Mbit/s every 500 ms, stepping down below 85%
  of its current rate. The columns time the first sustainable choice after
  the drop and the first top-rate choice after recovery.

| Controller | Bulk drain | Bulk queue p95 | Simulcast down | Back to 4 Mbit/s |
| --- | ---: | ---: | ---: | ---: |
| KBR | 1.81 s | 48 ms | 1.37 s | Never |
| KBR with native probing | n/a | n/a | 1.37 s | 1.37 s |
| BBR3 | 7.09 s | 352 ms | 14.53 s | Never |
| CUBIC | Never | 592 ms | 1.53 s | 2.53 s |

“Never” means the run ended or the path changed before the target was met.
Probe bytes added 1.0% relative to media bytes. The timing of the drop within a probe cycle matters.
[Issue #13929](https://github.com/moq-dev/moq/issues/13929) tracks slower
bandwidth estimate updates for other drops. These drain times set no upper bound.

```sh
just bench-cc
```

This regenerates the [full matrix](https://github.com/moq-dev/moq/blob/main/bench/cc-sim/README.md#scorecard),
including other RTTs and a competing CUBIC upload.

## Download sizes

The [2026-12-08 size job](https://github.com/moq-dev/moq/actions/runs/48138916837/job/147796357444)
measured [this revision](https://github.com/moq-dev/moq/commit/f8ebcf0d21567e8afb744f8046141c1321668827).
On Ubuntu 24.04 arm64, [the bundle script](https://github.com/moq-dev/moq/blob/main/sh/size/bundles.ts)
minified each browser entry with esbuild and summed its static chunks.
Each row stands alone. The player loads `@moq/libav` on demand for audio
fallback and `cmaf` for CMAF playback. These lazy chunks are excluded.

| First load | Raw bytes | Gzip bytes | Brotli bytes |
| --- | ---: | ---: | ---: |
| `@moq/net` | 673,903 | 217,179 | 184,966 |
| `@moq/hang` with catalog and container | 758,746 | 245,345 | 209,050 |
| Watch element | 860,152 | 277,918 | 235,284 |
| Watch element with UI | 909,667 | 290,538 | 246,105 |
| Publish element | 839,527 | 277,714 | 235,922 |

The same run measured the compressed release archives built on Ubuntu 22.04
for `x86_64-unknown-linux-gnu`. These are download sizes.

| Native archive | Bytes |
| --- | ---: |
| [`moq-relay` tar.gz](https://github.com/moq-dev/moq/actions/runs/48138916837/job/147734858368) | 13,299,535 |
| [`moq` CLI tar.gz](https://github.com/moq-dev/moq/actions/runs/48138916837/job/147734857805) | 22,530,992 |

```sh
uv run --no-project python sh/js/install.py frozen
just js build
bun sh/size/bundles.ts .tmp/bundles
cat .tmp/bundles/bytes.json
```

For native downloads, [measure the release uploads](https://github.com/moq-dev/moq/tree/main/sh/size)
with `just gh size-collect .tmp/sizes 48138916837` while GitHub retains the
run's artifacts. This requires authenticated GitHub CLI access.

## Reading the weekly scorecard

[headline.json](https://git.moq.dev/bench/headline.json) lists only selected
workloads measured at each source's newest recorded commit. A stale result
comes from a source missing from the latest run. All results for a commit
share its UTC recording date (`commit_recorded`), even if measured earlier.
To cite the watch element's gzip size with its source revision, run

```sh
curl -fsS https://git.moq.dev/bench/headline.json | jq -e '.["size/js/watch/gzip"]'
```

- [Rust session timings](https://github.com/moq-dev/moq/tree/main/bench/rust#sessions)
  are median times per in-memory round on moq-lite-07. The relay delivers
  a group of four 64-byte frames per publisher to one viewer each. The
  one-worker session model fans one 400-byte frame out to 64 viewers.
- [Video quality](https://github.com/moq-dev/moq/tree/main/test/video-quality)
  is mean VMAF over decoded frames compared with the source. Higher scores
  indicate closer matches on the same clip.

```sh
just bench -- -p moq-relay --features test-support --bench session
just bench -- -p moq-net --features _fuzz --bench session
just test video-quality --clips screen,zoom --kinds encode
```
