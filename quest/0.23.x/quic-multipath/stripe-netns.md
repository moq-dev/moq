# [S] Verify bonded striping throughput and failover on Linux binaries

## Goal

On built `moq` and `moq-relay` binaries over Linux network namespaces with
bufferbloat-shaped links, a publisher with two `Available` links achieves
aggregate goodput approaching the sum of both links on equal (5 + 5 Mb/s) and
unequal (20 + 2 Mb/s, 20 ms + 80 ms) topologies, and survives a silent cut of
one link with a bounded delivery gap and no redial.

## Plan

Split from [stripe](/quest/0.23.x/quic-multipath/stripe.md) so `kuic`'s
striping scheduler and seeded-sim benchmarks do not block on Linux driver
wiring.

- Extend the Linux network-namespace harness from
  [client-linux](/quest/0.23.x/quic-multipath/client-linux.md) with bonded
  two-`Available`-link topologies (equal 5 + 5 Mb/s and unequal 20 + 2 Mb/s,
  20 ms + 80 ms, shaped with bufferbloat).
- Verify aggregate goodput approaches the sum of both links on both `moq-tokio`
  and `moq-uring` relays, and verify a silent cut of one link recovers cleanly
  without redialing (`connects() == 1`).
- Record the measured goodput, media latency (p50/p99), and failover gap on
  built binaries and compare against the seeded-sim results from `stripe.md`.
  Fix any driver-level bottleneck (such as socket pacing, GSO/batching across
  interfaces, or per-path wakeups) uncovered by real kernel queues.

Public API: none. Wire: none.

## Hosts

- linux - requires Linux network namespaces and `tc` bufferbloat shaping

## Required

- [moq-tokio and moq publish open extra paths on Linux](/quest/0.23.x/quic-multipath/client-linux.md) - built binaries and the Linux network-namespace harness
- [A bonded kuic connection sends on every available path at once](/quest/0.23.x/quic-multipath/stripe.md) - multi-path striping in `kuic`
