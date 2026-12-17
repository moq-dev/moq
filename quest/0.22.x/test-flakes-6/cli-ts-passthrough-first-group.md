# [S] moq-cli: ts_passthrough_crosses_a_relay_through_a_flagged_jump flakes on first group

## Goal

Find and fix the race that can leave `moq-cli`'s
`publish::tests::ts_passthrough_crosses_a_relay_through_a_flagged_jump`
waiting for its first passthrough group through a relay. Add a deterministic
regression test that fails before the fix.

Keep the existing timeout and avoid retries or moving the test to the simulator
without identifying the race.

## Plan

When the flake recurs, use the wire version and failed stage in the timeout
output added by [the diagnostics PR](https://github.com/moq-dev/moq/pull/11292)
to narrow the reproduction. The original
[merge-queue run](https://github.com/moq-dev/moq/actions/runs/47536887828)
timed out while waiting for the first group.

Focus on subscribing through a relay while the publisher's newest group is open
and idle. In `rs/moq-cli/src/publish.rs`, decoding the lead chunk commits the catalog and
creates three groups keyed by PCR time. The newest stays open. The subscriber then requests
`passthrough_history(RECORDING_MAX_AGE)` (`Start::Live` with both bounds set to the
recording age, in descending order) and waits for the first group.

Use deterministic packet or event reordering in the `moq-tokio` QUIC simulator.
Check live-join placement on `moq-lite-06` and `moq-lite-07`, and `NextObject`
plus joining `FETCH` on `moq-transport-18`. Seeds 1–40 passed on all three versions
over simulated raw QUIC and WebTransport. WebTransport seed 1 also passed on the
[original merge-group tree](https://github.com/moq-dev/moq/commit/d7cbb281a844d91adb62e3f0f2c94fadab99447c).

A simulated WebTransport relay with 60 ms upstream and 1 ms downstream one-way
let the draft-18 viewer's joining FETCH reach the relay before the publisher
received the relay's joining FETCH. Both hops reported the same largest group
and object, and the group arrived. Lite-06 and lite-07 also delivered it.
Sweeping downstream latency from 1 to 64 ms with a rate-limited upstream,
packet reordering, kio's lost-wakeup probe, randomized task order, burst
delivery and finite queues also passed. That harness was dropped because it
never failed.

Every simulated relay used `Pool::unbounded()`. The loopback test's relay runs
the default 10% headroom governor, which can shrink the pool to about zero on a
runner with little available memory. Forcing `cache.capacity = "0"` with
`cache.headroom = "none"` in the loopback test fails on `moq-lite-06` every run,
but later than #10788. The first group arrives, then stalls after 7 frames while
the relay re-subscribes upstream every ~8 ms without bound. That bug is
[#12211](https://github.com/moq-dev/moq/issues/12211). Rerun this test with
zero capacity once it is fixed. If the first-group stall still does not
reproduce, recording the relay pool's used bytes and target in the timeout
message would show whether memory pressure was involved in a recurrence.

Public API: none. Wire: none.

## Closes

- [#10788](https://github.com/moq-dev/moq/issues/10788)
