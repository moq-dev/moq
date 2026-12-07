# [S] Explain kuic's aarch64 wire_ack step

## Goal

The 11-29 Nightly's confirmed `kuic/wire` `wire_ack/packets_2048/ranges_16` +11.8% and `ranges_128` +13.2% (`f101d7908e` to `3be969a376`, on `ubuntu-24.04-arm`) is either fixed at its cause or has a measured, accepted reason recorded in [the scheduled CI epic's README](/quest/m3/ci/nightly/README.md), where the `wire_ack` bisect lives, and Nightly's `Rust shared bench targets` stops flagging these cells.

## Plan

The 11-27 step (`4fba5df` to `f7a41c3ea5`) is accepted in [the scheduled CI epic's README](/quest/m3/ci/nightly/README.md): [moq-dev/moq#9709](https://github.com/moq-dev/moq/pull/9709)'s per-packet ECN and ACK_FREQUENCY bookkeeping, counted in instructions and cycles on x86_64.

What is known about 11-29, all measured on x86_64: user instructions across the timed `deliver` call moved +0.02% (`ranges_16`) and +1.7% (`ranges_128`, from [moq-dev/moq#9827](https://github.com/moq-dev/moq/pull/9827)), and user cycles on a pinned core held flat. The paired executables are aarch64, and the 11-29 one has 6.6 KB more `.text`, so aarch64 code layout is the leading hypothesis, not a finding.

Read 2026-11-30: the step did not swing back. Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) (`64ff4bb1d2`) paired no `kuic/wire` cell, since the bench target was renamed from `moq-quic/wire` and each of its cells read as `new`. Its head times match 11-29's (`ranges_16` 136.8 µs against 134.9 µs, `ranges_128` 163.7 µs against 166.0 µs in `bench-rust-shared`'s `paired.json`). Later Nightlies pair against a base that already carries the step, so they will not flag it again. The Goal's accepted reason or fix still needs the aarch64 measurement.

Measure the pair on aarch64 before accepting or fixing: count user instructions and cycles across `deliver` on aarch64 Linux at `f101d7908e`, `3be969a376`, and the kuic commits between them. No ARM Linux host was at hand on 2026-11-29, and hosted runners may expose no PMU, so check `perf_event_open` there first; an agent can check by dispatching a one-step workflow on `ubuntu-24.04-arm` from a branch. If no aarch64 host with a PMU is at hand, ask the maintainer whether to accept the step on the layout hypothesis, since the x86_64 counts show no code change behind it. The harness patch used for the x86_64 bisect wraps `deliver` in `bench_ack` (`rs/kuic/benches/wire.rs`) with two `perf_event_open` counters (user instructions and user cycles), adding `libc` to kuic's dev-dependencies.
