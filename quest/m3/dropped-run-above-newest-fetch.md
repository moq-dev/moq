# [S] Fetch dropped runs above the newest received group on unbounded sparse tracks (Rust and JS)

## Goal

On an unbounded sparse track in both Rust `moq-net` and `@moq/net`, a dropped run above the newest received group is judged and fetched instead of hanging unasked forever.

Non-goals: changing `moq-lite` wire formats or public APIs.

## Plan

Found by retroactive review of [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112), tracked in [moq-dev/moq#10214](https://github.com/moq-dev/moq/issues/10214).

The Rust bounded-range half of this bug (`Misses::judge` extending over `lost.dropped`) overlaps [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) (open PR [moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307)), which does not cover JS `js/net/src/track.ts` (`#askFills` cutting at `this.#state.received.peek()` while `#unknownRuns` scans only `drops`) or the unbounded sparse-track failover case.

Steps:
- Once [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) merges, verify whether Rust handles an unbounded sparse-track dropped run above `newest_produced` (and fix `Misses::judge` / `Misses::unknown` if anything remains).
- Fix `js/net/src/track.ts` (`#askFills` / `#unknownRuns`) so unexpired dropped runs above `received.peek()` are asked as fills.
- Add unbounded sparse-track failover regression tests in both Rust and JS.

Public API: none. Wire: none.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - lands the Rust bounded-range `Misses::judge` changes first

## Closes

- [#10214](https://github.com/moq-dev/moq/issues/10214)
