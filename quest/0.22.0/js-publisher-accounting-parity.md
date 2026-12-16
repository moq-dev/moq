# [M] Bring @moq/net direct and relayed gap reporting into parity with Rust

## Goal

Every `known` divergence pinned in `js/net/src/publisher_accounting.test.ts` is eliminated so `@moq/net` direct, cold-relayed, and warmed-relayed reads report the same gaps and evicted-group verdicts as Rust `moq-net`.

Non-goals: changing `moq-lite` wire formats or breaking public `@moq/net` APIs.

## Plan

Split out of [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178), tracked in [moq-dev/moq#10299](https://github.com/moq-dev/moq/issues/10299) (imported into `m3` 2026-12-02 per maintainer rule that every open issue has a quest).

`js/net/src/publisher_accounting.test.ts` currently pins 2 `known` divergences (evicted groups omitted locally, and `time in evicted` omitted locally or reported through group 4000 after skip expiry on cold and warmed relays; [moq-dev/moq#10496](https://github.com/moq-dev/moq/pull/10496) fixed the origin-front not-found gaps), and `Producer.#departed` (`js/net/src/track.ts`) does not yet drive publisher not-found gap accounting.

Steps:
- Port Rust's departed-group gap accounting into `js/net/src/track.ts` and `js/net/src/lite/publisher.ts` (picking up any additional cases landed by `moq-net-publisher-accounting`).
- Empty the `known` divergence list in `js/net/src/publisher_accounting.test.ts` and verify all cases pass identically across direct, cold-relayed, and warmed-relayed paths.

Public API: none. Wire: none.

## Closes

- [#10299](https://github.com/moq-dev/moq/issues/10299)
