# [S] Make ts_passthrough_crosses_a_relay_through_a_flagged_jump deterministic on paused time

## Goal

`ts_passthrough_crosses_a_relay_through_a_flagged_jump` (in `rs/moq-cli/src/publish.rs`, or `rs/moq-cli/src/publish/tests.rs` after [moq-dev/moq#13951](https://github.com/moq-dev/moq/pull/13951)) covers flagged-jump and recording-end semantics deterministically on the in-memory `passthrough_link` with paused time, keeping one real-relay smoke test and clear diagnostics on any missing group or track end.

Non-goals: raising `WAIT` blindly; masking the flake with retries; reproducing the flake by loading the host CPU; changing public APIs or wire behavior.

## Plan

Imported 2026-12-25 from [moq-dev/moq#13978](https://github.com/moq-dev/moq/issues/13978) (also noted on draft [moq-dev/moq#14000](https://github.com/moq-dev/moq/pull/14000) as a relay timeout). Open PR [moq-dev/moq#13951](https://github.com/moq-dev/moq/pull/13951) moves this test from `rs/moq-cli/src/publish.rs` to `rs/moq-cli/src/publish/tests.rs`.

### Code context

- `rs/moq-cli/src/publish.rs:2408-2510`: `ts_passthrough_crosses_a_relay_through_a_flagged_jump` runs on `kio::clock::host_time()` and spawns a real `moq_relay::test_relay()` for each of `moq-lite-06`, `moq-lite-07`, and `moq-transport-18`. After `decoder.finish()`, `passthrough_groups(recording, first)` waits up to `WAIT` (`10 s`, line `2493`) for the recording to end and times out without reporting which group or track end is missing.
- `rs/moq-cli/src/publish.rs:2550-2595`: `passthrough_link` and `ts_passthrough_paces_both_catalogs_and_keeps_history_across_a_jump_through_a_relay` already run the same publisher -> proxy relay -> viewer topology over `moq_net::transport::memory::pair` under `#[tokio::test(start_paused = true)]`.

### Approach

1. **Log which group or track end is missing**: record received group starts/sizes and whether `passthrough_groups` is waiting on another group or track end on timeout, so any stall pinpoints what did not arrive.
2. **Verify ending semantics on paused time**: run the three-version flagged-jump and recording-end checks (`moq-lite-06`, `moq-lite-07`, `moq-transport-18`) over the existing in-memory `passthrough_link` with `#[tokio::test(start_paused = true)]`, fixing any real group/track-end delivery bug if one surfaces.
3. **Keep one real-relay smoke test**: retain a single real-relay smoke test exercising live sockets without duplicating the full multi-version matrix over wall-clock sockets.

Public API: none. Wire: none.

## Closes

- [#13978](https://github.com/moq-dev/moq/issues/13978)
