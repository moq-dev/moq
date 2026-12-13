# [S] moq-relay: bursts_cross_a_flapping_peer::loopback withdraws the route while the link is up

## Goal

Find and fix why `moq-relay::drills bursts_cross_a_flapping_peer::loopback` can fail with "the route was withdrawn while the peer link was up" (`rs/moq-relay/tests/drills.rs`, `cross_cluster`). Add a regression check that fails before the fix.

## Plan

Seen once in a full local `just ci` on [moq-dev/moq#11366](https://github.com/moq-dev/moq/pull/11366) (head `bf2356f68f`). On loopback, every session in the drill (both relays, the publisher, the subscriber, and the peer link) runs the drills' `quic()` tuning: a 2 s idle timeout on the wall clock.

Traced in [moq-dev/moq#11587](https://github.com/moq-dev/moq/pull/11587): the relay behaves correctly, and the drill fails only when the host stalls one relay's runtime for at least the 2 s idle timeout.

- Blocking only the origin relay's two runtime workers for 2.5 s, with the link up or just after the route returns, reproduces the exact panic: the edge's peer session idles out, the route shows unavailable for the route layer's 800 ms debounce (`kixel-net` `debounce(HOP)`, 32 × 25 ms), then goes offline.
- The same block at 600, 1000, 1500, 1800, 1900, and 1950 ms passes. No timer has less margin than the idle timeout.
- In normal runs, even pinned to one core, the worst scheduling lag is about 20 ms on each relay runtime and about 76 ms on the test thread. The code under test is not slow: a failure needs a host stall about 100 times the drill's own worst.
- A whole-process stall (SIGSTOP) kills the subscriber's session too. #11587 makes that fail with a named message instead of `select!`'s "all branches are disabled".

So the fix is to take the loopback lane off the wall clock. kio's QUIC simulator (`moq_tokio::quic::driver::sim`, used by `rs/moq-relay/tests/integration/quic_sim.rs`) already runs relays, cluster dials, and clients on simulated hosts and time.

## Waiting

- Maintainer: The flapping drill fails only when the host stalls a relay runtime ≥2 s against the drills' 2 s wall-clock idle timeout. How should it stop depending on the wall clock?
  - Port the loopback lane to kio's QUIC simulator (Recommended) - move `cross_cluster`'s loopback lane (steady, flapping, and transport peer links share it) to a simulated network and clock, cutting the peer link with a sim link outage. A host stall can no longer advance time. The impaired real-socket lane stays as the nightly soak. About size M.
  - Keep it on real sockets and delete this quest - a failure needs a stall about 100 times the drill's worst measured lag, seen once. The flake can still recur on an overloaded host.
