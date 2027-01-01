# [M] A bonded kuic connection sends on every available path at once

## Goal

With two or more `Available` paths, a `kuic` connection sends each packet once
across available paths according to a measured scheduling policy so aggregate
goodput approaches the sum of the paths' capacities. Data lost on one path is
retransmitted on whichever path the scheduler picks next, so a dying link costs
one loss-detection delay and no extra bytes. Media delivery latency (p50 and
p99 by priority) is compared against the fastest single path alongside
aggregate goodput on bufferbloat-shaped links in the seeded sim; any
unequal-RTT latency regression for latency-critical priorities is recorded with
the policy trade-off rather than silently accepted. `Backup` paths stay idle
while an `Available` path lives.

## Plan

Decided 2026-11-29 (maintainer, on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)):
✅ compare media p50/p99 by priority against fastest-only while measuring
aggregate goodput (rejected: keeping a hard "no later than best single path"
requirement and pinning latency-critical streams to the fastest path), so the
scheduler policy is grounded in the bufferbloat measurements below.

The [0.23 multipath plan](https://github.com/moq-dev/moq/blob/6dc47d203b5d1cfecfa1ef238392960abd967406/quest/0.23/quic-multipath/README.md#plan)
calls for a configurable scheduler with striping first. Keep the scheduling
policy internal until a second policy needs a public setting.

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ explicitly compare
stream-pinned scheduling against packet-level striping on unequal-RTT links,
and count cross-path `PATH_ACK`s toward per-path liveness when return ACKs ride
a faster path (rejected: leaving stream affinity out of the striping
comparison; dropping cross-path liveness).

Split from end-to-end binary verification
([stripe-netns](/quest/0.23.x/quic-multipath/stripe-netns.md)) so the `kuic`
striping implementation and seeded-sim evaluation run in parallel with Linux
driver wiring.

What needs judgment, settled by seeded-sim measurement:

- **Unequal RTTs and cross-path HoL blocking**: a single QUIC stream (one MoQ
  group) split across a 20 ms and an 80 ms path stalls at the stream
  reassembler behind the 80 ms path's packets. Explicitly compare packet-level
  lowest-RTT-first striping against stream-pinned scheduling (pinning
  high-priority or small streams such as control and audio to the fastest live
  path, spilling to slower paths only when the fast path is saturated or at
  group/stream boundaries) on unequal-RTT workloads, so latency-sensitive groups
  avoid turning 20 ms + 80 ms into 80 ms.
- **Cross-path ACKs and liveness**: acknowledgments go on the fastest live
  path so one slow path does not delay the others' loss detection. Because
  [the protocol](https://github.com/moq-dev/moq/pull/11240) resets a path's
  idle deadline only when a packet is received on that path, routing all
  `PATH_ACK`s over the fastest path would starve a slower upload path's
  liveness and abandon it on its idle timeout. Count a `PATH_ACK` acknowledging
  packets sent on path P, received on any path, as liveness (resetting the idle
  deadline) for path P; keep NAT keep-alive PINGs for `Backup` paths only.
  Session `Stale` remains connection-wide
  ([failover](https://github.com/moq-dev/moq/pull/11395)).
- **Per-path pacing & probing**: pacing and bandwidth probing
  (`bandwidth_probe.rs`) run per path.
- **Bounded reassembly**: the receiver's reassembly remains bounded as today;
  reordering across paths must not grow what a peer can make it hold.

Measure on the seeded sim with bufferbloat-shaped links and the media workloads
in `tests/sim/workloads.rs`, over equal links (5 + 5 Mb/s) and unequal ones
(20 + 2 Mb/s, 20 ms + 80 ms): aggregate goodput against the sum, group delivery
latency at p50 and p99 by priority against the fastest single path, and the gap
after a silent cut. Measure `just bench-kuic count` per `rs/kuic/AGENTS.md`.

Public API: none. Behavior: a connection with several `Available` paths uses
them all. Wire: none.

## Related

- [Verify bonded striping throughput and failover on Linux binaries](/quest/0.23.x/quic-multipath/stripe-netns.md) - repeats the throughput and silent-cut measurements on built binaries in network namespaces
