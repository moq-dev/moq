# [M] Fix relay FETCH lifecycle after route failover on a finished track

## Goal

A relay serving a track whose origin route failed over answers subsequent `FETCH` requests for groups the origin still holds instead of returning `NotFound` or hanging on a released finished copy, and the track-end race under failover is settled with regression tests.

Non-goals: changing `moq-lite` wire formats or public `moq-net` APIs.

## Plan

Tracked in [moq-dev/moq#10326](https://github.com/moq-dev/moq/issues/10326).

Code inspection on `main` shows a lifecycle mismatch between `Front` (`rs/moq-net/src/model/front.rs`, `origin.rs`) and `FinishedServe` (`rs/moq-net/src/lite/subscriber.rs`): when a track finishes cleanly, `TrackIo::end(Ok(()))` clears `self.copy = None` while keeping the logical track alive for its linger, whereas `FinishedServe::poll` releases the finished copy with zero linger (`serving.abort_unwanted(Cancel)`). A subsequent `FETCH` hitting `resume::Fetching::poll` (`rs/moq-net/src/model/resume.rs`) against that cancelled `last` copy either parks waiting for a route change that never comes or returns `NotFound` when `fills.has_handlers()` is false.

Steps:
- Reproduce Part 1 on current `main` in a deterministic paused-clock relay test: fail over a track's serving route, let the track finish cleanly, wait 0.25 s, and issue a `FETCH` for a group the origin still serves.
- Align `FinishedServe` / `Front` linger and `resume::Fetching` recovery so a post-failover `FETCH` on a finished track still reaches the serving upstream source instead of stalling or returning `NotFound`.
- Reproduce and settle Part 2 (track ending without its declared end when failover races origin withdrawal under heavy load) and document or fix the race with a regression test.

Public API: none. Wire: none.

## Related

- [Relay upstream death NotFound](/quest/0.22.0/relay-upstream-death-not-found.md) - upstream death mid-fill returning `NotFound`
- [Route health](/quest/m3/route-health/README.md) - multi-hop failover validation

## Closes

- [#10326](https://github.com/moq-dev/moq/issues/10326)
