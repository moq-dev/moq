# [S] Narrow moq-cli adapt link once frames reach open rate

## Goal

The `adapt` test (`a_listening_publisher_adapts_to_its_subscriber` in `rs/moq-cli/src/integration/adapt.rs`) narrows the link once frames reach the open rate, so it passes on a slow publisher and still fails for a fixed-rate encoder.

Non-goals: raising the fixed 4 s delay or loosening the bitrate-drop/recovery assertions; masking the flake with retries; reproducing the flake by loading the host CPU; changing public APIs or wire behavior.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13576](https://github.com/moq-dev/moq/issues/13576). Follows the event-driven test pattern from [moq-dev/moq#13575](https://github.com/moq-dev/moq/pull/13575).

### Code context

- `rs/moq-cli/src/integration/adapt.rs`: configures `moq_shaper::Shaper` with timed `Step`s at fixed `NARROWS = 4s` and `WIDENS = 14s` from bind (`start = Instant::now()`), computes `open = mean(&frames, start, NARROWS)` over a 2 s `WINDOW`, computes `narrow` as the minimum 2 s window mean inside `NARROWS + WINDOW..WIDENS`, and asserts `narrow * 2 < open` at line `286`. On a busy host, a slow publisher process can fail to reach the unconstrained rate before `NARROWS`, making `open` already low and tripping line `286`.
- `rs/moq-shaper/src/lib.rs`: `Step.at` schedules profile changes only at fixed offsets from start; live control methods on `Shaper` are currently only `burst`, `hold`, `cut`, and `retarget` (lines `583-628`). `rs/moq-shaper/Cargo.toml` sets `publish = false`, so adding a live rate-change control incurs no public API change.

### Approach

1. **Reproduce first**: pin the publisher process to a single core with `taskset` (never load the host CPU) to observe why the encoder stays low during the first 4 s and confirm the failure at `rs/moq-cli/src/integration/adapt.rs:286`.
2. **Drive link rate changes from observed frames**:
   - Add a live rate-change control on `moq_shaper::Shaper` so the test can switch the downlink between `OPEN` and `NARROW` on demand instead of at fixed `NARROWS` / `WIDENS` offsets.
   - Measure the open baseline once arriving frames reach the open rate over a full `WINDOW`, then narrow the link, wait for the narrowed window to drop (bounded by the existing hang guard), then widen back to `OPEN` and verify recovery.
3. **Verify both directions**:
   - Confirm `a_listening_publisher_adapts_to_its_subscriber` passes with the publisher pinned to one core.
   - Temporarily disable bitrate adaptation (fixed-rate encoder) during local verification to confirm the test still fails.

Public API: none (`moq-shaper` is unpublished). Wire: none.

## Closes

- [#13576](https://github.com/moq-dev/moq/issues/13576)

## Related

- [CLI tests stop waiting on real time](/quest/0.24/strict-tests/cli.md) - later moves `moq-cli` integration tests onto a manual clock under strict Vango
