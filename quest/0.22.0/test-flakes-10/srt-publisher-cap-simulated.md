# [S] Move moq-srt publisher cap test onto simulated network

## Goal

`a_publisher_under_its_cap_is_untouched` in `rs/moq-srt/src/server/test.rs` runs deterministically on the simulated SRT network instead of host sockets and wall-clock sleeps, keeping the 10% headroom margin so a host scheduling stall cannot burst packets and trip the 200 ms cap.

Non-goals: loosening the 10% cap margin or widening the 200 ms burst window; masking the flake with retries; reproducing the flake by loading the host CPU; changing public APIs or wire behavior.

## Plan

Imported 2026-12-25 from [moq-dev/moq#13943](https://github.com/moq-dev/moq/issues/13943). The QPACK half of `#13943` (`moq-tokio` `close_sorts_past_a_yield`) was already replaced with a simulated test in [moq-dev/moq#13921](https://github.com/moq-dev/moq/pull/13921). Draft [moq-dev/moq#13920](https://github.com/moq-dev/moq/pull/13920) also edits `moq-srt` tests; coordinate cleanly if it lands first.

### Code context

- `rs/moq-srt/src/server.rs:937-939`: `serve_publish` charges the rate `Meter` at receive time (`Instant::now()`) when packets arrive from the socket.
- `rs/moq-srt/src/server/test.rs:2143-2167`: `a_publisher_under_its_cap_is_untouched` paces `CLIP` at `rate` under a `rate * 11 / 10` cap with a 200 ms burst over real loopback sockets. A ~220 ms host scheduling stall coalesces packets into a receive burst that exhausts the 200 ms burst budget and trips `Error::RateLimited`.
- `rs/moq-srt/src/server/pull_test.rs:1-60`: already runs `moq-srt` server/client flows over `kio::clock::sim` and `crate::srt::Network`.

### Approach

1. **Move onto the simulated network**: port `a_publisher_under_its_cap_is_untouched` onto the simulated network used by `rs/moq-srt/src/server/pull_test.rs` so pacing, socket delivery, and `Meter::charge` all advance on simulated time.
2. **Keep the margin and negative coverage**: preserve the `rate * 11 / 10` (10% margin) cap and 200 ms burst, confirming that a compliant publisher finishes cleanly and a publisher exceeding the cap still fails with `Error::RateLimited`.

Public API: none. Wire: none.

## Closes

- [#13943](https://github.com/moq-dev/moq/issues/13943)
