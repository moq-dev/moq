# [S] Explain moq-quic's aarch64 wire_ack step

## Goal

The 11-29 Nightly's confirmed `moq-quic/wire` `wire_ack/packets_2048/ranges_16` +11.8% and `ranges_128` +13.2% (`f101d7908e` to `3be969a376`, on `ubuntu-24.04-arm`) is either fixed at its cause or has a measured, accepted reason recorded in this epic's README, and Nightly's `Rust shared bench targets` stops flagging these cells.

## Plan

The 11-27 step (`4fba5df` to `f7a41c3ea5`) is accepted in this epic's README: [moq-dev/moq#9709](https://github.com/moq-dev/moq/pull/9709)'s per-packet ECN and ACK_FREQUENCY bookkeeping, counted in instructions and cycles on x86_64.

What is known about 11-29, all measured on x86_64: user instructions across the timed `deliver` call moved +0.02% (`ranges_16`) and +1.7% (`ranges_128`, from [moq-dev/moq#9827](https://github.com/moq-dev/moq/pull/9827)), and user cycles on a pinned core held flat. The paired executables are aarch64, and the 11-29 one has 6.6 KB more `.text`, so aarch64 code layout is the leading hypothesis, not a finding.

Measure the pair on aarch64 before accepting or fixing:

- First read the Nightlies after 11-29. The pairing is night to night, so if these cells swing back by about as much with no ACK-path change, that points to layout.
- Otherwise count user instructions and cycles across `deliver` on aarch64 Linux at `f101d7908e`, `3be969a376`, and the moq-quic commits between them. No ARM Linux host was at hand on 2026-11-29, and hosted runners may expose no PMU, so check `perf_event_open` there first. The harness patch used for the x86_64 bisect wraps `deliver` in `bench_ack` (`rs/moq-quic/benches/wire.rs`) with two `perf_event_open` counters (user instructions and user cycles), adding `libc` to moq-quic's dev-dependencies.

## Waiting

- moq-dev/moq: the 11-30 scheduled Nightly (or a later one) runs `Rust shared bench targets`; read its `wire_ack/packets_2048/ranges_16` and `ranges_128` cells and whether they swing back with no ACK-path change between the paired commits
