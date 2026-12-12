# [S] Retry fetched groups reset as Unroutable after route news in js/net and moq-net

## Goal

A group already handed out by `Front.fetchGroup` that resets with `Unroutable` after route news arrived on the same winning route re-fetches immediately instead of stalling in `js/net` (carrying the fetch's move counter into `#retry`), and in `rs/moq-net` if its Rust fetch recovery path shares the gap, with regression tests on both sides where affected. Non-goals: changing wire behavior or public APIs.

## Plan

Decided 2026-12-10 (maintainer, `/quest-import` of [moq-dev/moq#11232](https://github.com/moq-dev/moq/issues/11232)): ✅ fix in `0.22.0` (land on `main`, then evaluate `release` backport).

Context: found by `quest review` on [moq-dev/moq#11222](https://github.com/moq-dev/moq/pull/11222) (`release` backport of [moq-dev/moq#11219](https://github.com/moq-dev/moq/pull/11219), which introduced `Route.strand` / `#moved` and `Front.#retry` / `#moves`).

Guidance:

1. **JS (`js/net/src/resume.ts`)**: `Front.#fetch` already captures `asked = this.#moves.peek()` for initial fetch retries via `this.#retry(source, asked, ...)`, but `Front.fetchGroup` does not retain `asked` for the handed-out group's `recoverGroup` callback. When that group later resets with `Unroutable`, `replace` passes `avoid = current` to `#fetch`, which waits only on `#changed` (`#next`), missing route news that already bumped `#moves` while `current` still wins. Return `asked` from `#fetch` (updating it on adoption), and on an `Unroutable` reset through `current` wait via `#retry(current, asked, signal)` rather than avoiding `current` on `#changed` alone, so route news that preceded the loss triggers an immediate re-fetch (while still propagating `Unroutable` immediately if `current.claimLost()` or `#concluded`).
2. **Rust parity audit (`rs/moq-net/src/model/front.rs`, `rs/moq-net/src/model/resume/{fetch.rs,recover.rs}`)**: Check whether a Rust fetched group (`fetch.rs` attaches `Recover` bound to `route.generation`, and `recover.rs:296` marks `Unroutable` as `withdrawn` waiting for `route.moved_past(self.generation)`) can similarly stall when `Front::moves` advanced on the same winning route without replacing the track's serving copy (for example when a fetch resets `Unroutable` independently of a subscription `TrackEnded` event). Fix the Rust path in the same PR if affected, or document why it cannot happen with a test proving it.
3. **Verify**: Add regression tests in `js/net/src/resume.test.ts` (and `rs/moq-net` if affected) reproducing a handed-out fetched group resetting `Unroutable` after `Front.moved()` bumped `#moves` while the same route still wins, confirming immediate re-fetch without stalling. Run `just check`.

Public API: none. Wire: none.

## Closes

- [#11232](https://github.com/moq-dev/moq/issues/11232)
