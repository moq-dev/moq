# [M] Cross-stack draft-banks-quic-performance (ALPN perf) benchmark harness

## Goal

Add a local on-demand `just bench-quic-perf` harness speaking `draft-banks-quic-performance` (ALPN `perf`) on `kuic` over both `moq-uring` and `moq-tokio`, comparing single-stream bulk, request/response (RPS), handshakes/sec (HPS), and multi-client fan-out (server CPU s/GB and µs/req) against pinned Nix/source builds of unmodified `msquic` (`secnetperf`) and `picoquic` (`picoquicdemo`), serialized under `/tmp/moq-bench.lock`.

Non-goals: Nightly CI integration, benchmarking `mondain/quicst`, Docker-containerized peers, or modifying `kuic` public API.

## Plan

Decided 2026-12-13 (maintainer, `/quest-plan` from MsQuic and `quicst` research): ✅ build a local on-demand `just bench-quic-perf` running `kuic` on both `moq-uring` and `moq-tokio` against pinned Nix/source builds of `msquic` (`secnetperf`) and `picoquic` (rejected: adding `quicst` as a third external pin; using Docker `quic-interop-runner` images whose container netns overhead skews loopback numbers).

Why: today `bench/cc-sim` (`just bench-cc`) compares virtual-clock congestion control across Rust stacks (`kuic`, `moq-noq-proto`, `quinn-proto`), while real-socket QUIC benchmarks only compare `kuic` against earlier commits of `kuic`. Speaking ALPN `perf` lets one unmodified client drive every server (and vice versa) across `kuic` (`moq-uring` + `moq-tokio`), `msquic`, and `picoquic` on equal footing, avoiding toy non-GSO harnesses and surfacing real-socket cross-stack cliffs (such as 64-segment GSO bursts overflowing `picoquic`'s default 212 KiB socket receive buffer).

Implementation guidance:
1. **ALPN `perf` binary (`rs/moq-bench` or a non-published workspace bin)**:
   - Implement the `draft-banks-quic-performance` client and server (8-byte big-endian response length header, `u64::MAX` unbounded time-based responses, rejecting malformed `<8`-byte FINs and unsupported picoquic `0xFFFFFFFD`/`0xFFFFFFFE` extension headers cleanly with stream reset).
   - Drive `kuic` through production `moq-uring` and `moq-tokio` endpoints (GSO/GRO, zero-copy `Bytes::from_static` responses, kernel wakeups, optional multi-worker `SO_REUSEPORT` CID sharding).
   - Support an `--insecure` benchmark-only verifier (handling `secnetperf`'s built-in X.509 v1 self-signed cert) strictly inside the non-published bench binary.
2. **Pinned reference stacks (`nix/` + `bench/`)**:
   - Pin `msquic` (shared-library `secnetperf` build, since static `secnetperf` can hang on exit) and `picoquic` (`picoquicdemo -a perf`) by exact commit SHA in Nix or a reproducible build script cached outside the repo.
   - Match congestion controller, MTU ceiling, and CPU pinning (`taskset` separating server and client cores; note `msquic` sets its own thread affinity so report server CPU s/GB and µs/req alongside aggregate Gbit/s).
3. **Runner (`just bench-quic-perf`, holding `/tmp/moq-bench.lock` via `bench/lock.sh`)**:
   - Workloads: single-stream bulk download/upload matrix (all pairs), 32-client bulk fan-out (server CPU s/GB), 64-client small request/response (server CPU µs/req), and handshake rate (HPS).
   - Run at least 5 alternating trials per cell; print error counts, pinned SHAs, host CPU/kernel, and median + range per `quest context perf`.
   - Explicitly inspect kernel `RcvbufErrors` and throughput when `kuic` serves `picoquic` (default 212 KiB rcvbuf); if large GSO trains (`max_gso_segments = 64`) overflow receiver buffers past noise, file a follow-up quest for adaptive GSO burst capping.
4. **Verification**:
   - Functional interop check confirming exact byte counts and zero errors in all directions (`kuic` <-> `msquic`, `kuic` <-> `picoquic`, `kuic` <-> `kuic`) before timing runs.
   - Unit tests for the `perf` framing/header parser and runner summary formatting.

Public API: none. Wire: none.

## Hosts

- linux - `moq-uring`, `taskset` core pinning, `/proc` CPU accounting, and GSO/GRO fan-out measurement are Linux-only

## Related

- [kuic's hardware cost is a nightly series on a dedicated quiet host](/quest/m4/perf/kuic-series.md) - intra-repo `kuic` hardware regression tracking
- [Evaluate Profile-Guided Optimization on moq-relay](/quest/0.24/relay-pgo.md) - complementary relay-level perf evaluation
