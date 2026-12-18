# [S] Fix moq-srt a_publisher_marker_keeps_an_srt_receiver_playing origin-gap flake

## Goal

`moq-srt`'s `server::test::a_publisher_marker_keeps_an_srt_receiver_playing` (`rs/moq-srt/src/server/test.rs:659`) passes reliably under host load by fixing the root cause of the compressed origin-instant gap without raising timeouts or adding retries.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12323](https://github.com/moq-dev/moq/issues/12323) (observed failing 3/25 under host load during [moq-dev/moq#12269](https://github.com/moq-dev/moq/pull/12269) validation). Follows the [epic rules](/quest/0.22.x/test-flakes-6/README.md).

Failure message:
```text
the new generation must be stamped at the wall clock it was muxed at, not back at the first packet (1.486943ms after it)
```
Failing runs finish ~0.4 s faster (1.20 s vs 1.62 s), consistent with the SRT receiver releasing the first payload immediately instead of waiting a 300 ms TSBPD latency after its origin instant.

Approach:
- Check first whether [moq-dev/moq#12216](https://github.com/moq-dev/moq/pull/12216) (or another landed PR) already fixed the flake on `main`; reproduce before fixing (slowing only the code under test, e.g. via `taskset` or injected delays, never loading the host CPU).
- Determine whether this is an SRT egress pacing/origin-timestamp bug (first payload stamped in the past by pacer startup or dropped-then-released) or the test using `receiver.recv()` on loopback SRT sockets as a wall-clock proxy for elapsed time since the first packet.
- Fix the production stamping/pacing bug if present, or isolate the pacing assertion onto `kio::clock::Manual` / an explicit wait on the real invariant so scheduling jitter cannot compress the gap.

Public API: none. Wire: none.

## Closes

- [#12323](https://github.com/moq-dev/moq/issues/12323)
