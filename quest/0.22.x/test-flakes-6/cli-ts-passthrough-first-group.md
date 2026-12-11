# [S] moq-cli: ts_passthrough_crosses_a_relay_through_a_flagged_jump flakes on first group

## Goal

Find and fix the root cause of `moq-cli`'s
`publish::tests::ts_passthrough_crosses_a_relay_through_a_flagged_jump`
timing out waiting for its first passthrough group through a relay, and include
the wire version in every timeout panic in that test.

Non-goals: raising `WAIT`, adding retries, or rewriting the test onto the sim
driver alone without identifying the race.

## Plan

Auto-planned per [questline](/quest/README.md) from merge-queue flake
[moq-dev/moq#10788](https://github.com/moq-dev/moq/issues/10788) (failed on
[run 47536887828](https://github.com/moq-dev/moq/actions/runs/47536887828)).

Guidance:

- Verified in `ts_passthrough_crosses_a_relay_through_a_flagged_jump` (`rs/moq-cli/src/publish.rs`): `decoder.decode_chunk(lead)`
  opens group 0, writes the lead chunk, and commits the catalog while leaving
  group 0 open and idle (`rs/moq-mux/src/container/ts/passthrough.rs:677-687`).
  The subscriber then subscribes with `passthrough_history(RECORDING_MAX_AGE)`
  (`Start::Live { min: Some(age), max: Some(age) }`, `Order::Descending`) and
  awaits `recording.recv_group()` with no `{version}` context on the panic
  (unlike the drain check after it).
- Add `{version}` context to the earlier timeouts (the `.connect(...)`,
  catalog, and first `recv_group()` waits).
- Reproduce the race under deterministic packet/event reordering (e.g.
  `moq-tokio`'s sim driver `rs/moq-tokio/src/quic/driver/sim.rs`) across all
  three versions (`moq-lite-06`, `moq-lite-07`, `moq-transport-18`), focusing
  on subscribing through a relay while the publisher's newest group is still
  open and idle (live-join placement on `lite-06`/`lite-07` and `NextObject` +
  joining `FETCH` on `moq-transport-18`). Fix the root cause and add a
  deterministic regression test.

The timeout diagnostics now name the version and stage. The loopback failure
has not reproduced in the simulator: seeds 1–40 passed for all three versions
over raw QUIC and WebTransport. WebTransport seed 1 also passed on the
original merge-group tree, `d7cbb281a844d91adb62e3f0f2c94fadab99447c`.

Public API: none. Wire: none.

## Closes

- [#10788](https://github.com/moq-dev/moq/issues/10788)
