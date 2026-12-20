# [S] Benchmark and fix kuic-sock demux pin churn under WebRTC session waves

## Goal

`kuic-sock` benchmarks concurrent `Flows` pin/release churn alongside packet routing and replaces full-set `ArcSwap` cloning only if churn dominates at realistic WebRTC session counts without regressing lock-free packet routing.

Non-goals: adding locks to the per-datagram read hot path.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10832](https://github.com/moq-dev/moq/issues/10832) (found by `quest review` on [moq-dev/moq#10317](https://github.com/moq-dev/moq/pull/10317)).

Verified on `main`: `rs/kuic-sock/src/demux.rs:168-171` clones the entire `HashSet<SocketAddr>` into a new `ArcSwap` on every first pin and last release, making a wave of N WebRTC `Server::feed` joins/leaves O(N^2) under `pins`. `rs/kuic-sock/benches/demux.rs` only pins outside the timed loop.

Steps:
- Add a churn benchmark to `rs/kuic-sock/benches/demux.rs` sweeping active pin counts (e.g. 1, 1024, 16384) against concurrent routing shards (both axes per `AGENTS.md`).
- Measure before and after: if churn dominates at realistic counts, switch to an in-place sharded/concurrent structure that keeps packet lookups lock-free and matches or beats current routing latency; otherwise record the measurement.

Public API: none. Wire: none.

## Closes

- [#10832](https://github.com/moq-dev/moq/issues/10832)
