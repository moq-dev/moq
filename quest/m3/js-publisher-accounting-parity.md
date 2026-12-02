# [M] Bring @moq/net direct and relayed gap reporting into parity with Rust

## Goal

Every `known` divergence pinned in `js/net/src/publisher_accounting.test.ts` is eliminated so `@moq/net` direct, cold-relayed, and warmed-relayed reads report the same gaps and evicted-group verdicts as Rust `moq-net`.

Non-goals: changing `moq-lite` wire formats or breaking public `@moq/net` APIs.

## Plan

Split out of [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178), tracked in [moq-dev/moq#10299](https://github.com/moq-dev/moq/issues/10299) (imported into `m3` 2026-12-02 per maintainer rule that every open issue has a quest).

`js/net/src/publisher_accounting.test.ts` currently pins 4 `known` divergences (`unreported` origin-front not-found gaps, evicted groups omitted locally or waiting until finish on relays, and `time in evicted` omitted on direct/cold relays or asked from `0` on warmed relays), and `Producer.#departed` (`js/net/src/track.ts`) does not yet drive publisher not-found gap accounting or `SourceStart::Named`.

Steps:
- Port Rust's departed-group gap accounting and `SourceStart::Named` behavior into `js/net/src/track.ts` and `js/net/src/lite/publisher.ts` (picking up any additional cases landed by `moq-net-publisher-accounting`).
- Empty the `known` divergence list in `js/net/src/publisher_accounting.test.ts` and verify all cases pass identically across direct, cold-relayed, and warmed-relayed paths.

Public API: none. Wire: none.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - finalizes Rust publisher accounting and test matrix

## Related

- [JS lite-07 added range starts](/quest/m3/js-lite07-added-range-starts.md) - also ports `SourceStart` to `js/net/src/lite/publisher.ts`

## Closes

- [#10299](https://github.com/moq-dev/moq/issues/10299)
