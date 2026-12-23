# [L] A bonded connection sends on every available path at once

## Goal

With two or more available paths, a kuic connection sends each packet
once, on the lowest-RTT path that has congestion window room, so its rate
approaches the sum of the paths' capacities. Data lost on one path is
retransmitted on whichever path the scheduler picks next, so a dying link
costs one loss-detection delay and no extra bytes. Media delivery latency
(p50 and p99 by priority) is compared against the fastest single path alongside
aggregate goodput on the bufferbloat cases; any unequal-RTT latency regression
for latency-critical priorities is recorded with the policy trade-off and
routed to [redundancy](/quest/0.23/quic-multipath-redundancy.md) or a follow-up
priority-pinning policy rather than silently accepted. Backup paths stay idle
while an available one lives.

## Plan

Decided 2026-11-29 (maintainer, on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)):
✅ compare media p50/p99 by priority against fastest-only while measuring
aggregate goodput (rejected: keeping a hard "no later than best single path"
requirement and pinning latency-critical streams to the fastest path), so the
scheduler policy is grounded in the bufferbloat measurements below.

Decided in the [epic](/quest/0.23/quic-multipath/README.md): striping first,
with the scheduler designed as configurable and
[redundancy](/quest/0.23/quic-multipath-redundancy.md) following. Recommended:
the scheduler is an internal seam with this one policy, and no public knob
appears until the second policy needs one.

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ extend this quest to
explicitly compare stream-pinned scheduling against packet-level striping on
unequal-RTT links, and count cross-path `PATH_ACK`s toward per-path liveness
when return ACKs ride a faster path (rejected: leaving stream affinity out of
the striping comparison; dropping cross-path liveness).

What needs judgment, to settle by measurement rather than up front:

- Unequal RTTs and cross-path HoL blocking. A single QUIC stream (one MoQ group)
  split across a 20 ms and an 80 ms path stalls at the stream reassembler behind
  the 80 ms path's packets. Explicitly compare packet-level lowest-RTT-first
  striping against stream-pinned scheduling (pinning high-priority or small
  streams such as control and audio to the fastest live path, spilling to slower
  paths only when the fast path is saturated or at group/stream boundaries) on
  the unequal-RTT workloads, so latency-sensitive groups avoid turning 20 ms +
  80 ms into 80 ms without paying [redundancy](/quest/0.23/quic-multipath-redundancy.md)'s
  2x byte overhead.
- Acknowledgments go on the fastest live path, so one slow path does not
  delay the others' loss detection. Outbound data on an active slower upload
  path already refreshes its NAT mapping, but because
  [the protocol](https://github.com/moq-dev/moq/pull/11240) resets a path's
  idle deadline only when a packet is received on that path, routing all
  `PATH_ACK`s over the fastest path would starve the slower path's liveness
  and abandon it on its idle timeout, though the acknowledgements keep it
  answering (and PINGs on the slower path would not help if their ACKs
  also returned on the fastest path). The session's `Stale` stays
  connection-wide
  ([failover](https://github.com/moq-dev/moq/pull/11395)). Count a
  `PATH_ACK` acknowledging packets sent on path P, received on any path, as
  liveness (resetting the idle deadline) for path P; keep NAT keep-alive
  PINGs for `Backup` paths only.
- Pacing and bandwidth probing (`bandwidth_probe.rs`) run per path.
- The receiver's reassembly is bounded as today; reordering across paths
  must not grow what a peer can make it hold.

Measure on the seeded sim with bufferbloat-shaped links and the media
workloads in `tests/sim/workloads.rs`, over equal links (5 + 5 Mb/s) and
unequal ones (20 + 2 Mb/s, 20 ms + 80 ms): goodput against the sum, group
delivery latency at the median and 99th percentile against the best single
path, and the gap after a silent cut. Then repeat the throughput and cut
cases on built binaries with the namespace harness from
[paths on Linux](/quest/0.23/quic-multipath/paths-linux.md).

Public API: none. Behavior: a connection with several available paths uses
them all. Wire: none.

## Required

- [moq-tokio opens extra paths on Linux, and relays accept them](/quest/0.23/quic-multipath/paths-linux.md) - built binaries and the namespace harness to prove it on
