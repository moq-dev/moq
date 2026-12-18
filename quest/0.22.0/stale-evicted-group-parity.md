# [S] Align direct and relayed reads on pre-join stale evicted groups

## Goal

Direct and relayed `moq-net` and `@moq/net` reads agree on pre-join stale evicted groups older than a live join's `max_age` by reporting nothing across 0, 1, and 2 hops, pinned by mirrored Rust and JS regression tests.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12315](https://github.com/moq-dev/moq/issues/12315)): ✅ settle the contract to report nothing everywhere across 0, 1, and 2 hops for pre-join stale evicted groups older than a live join's `max_age`, matching relays and `@moq/net` (rejected: report `Old` gap everywhere, Close).

Repro (found during [moq-dev/moq#12287](https://github.com/moq-dev/moq/pull/12287)): in `rs/moq-net/tests/integration/publisher_accounting.rs`, using an expiring pool, append group 0, append group 1000, expire, then join live with `max: 500ms` (`widened: 500ms`) and finish:
- Today on 0 links (cold and warm): `gap 0..1000 old`, `group 1000`, `end`.
- Today on 1 and 2 links (cold and warm), and on every path in `@moq/net`: `group 1000`, `end`.

Approach:
- Fix Rust `moq-net` direct 0-hop live joins so a stale group evicted before the join's `max_age` window is not reported as an `Old` gap, matching 1-hop and 2-hop relayed reads and `@moq/net`.
- Add the `"stale expired"` regression case to `rs/moq-net/tests/integration/publisher_accounting.rs` (0, 1, and 2 hops, cold and warm) and mirror it in `js/net/src/publisher_accounting.test.ts`.

Public API: none. Wire: none.

## Closes

- [#12315](https://github.com/moq-dev/moq/issues/12315)

## Related

- [JS publisher accounting parity](/quest/0.22.0/js-publisher-accounting-parity.md) - touches `publisher_accounting` test suites (open PR #12287, non-blocking)
