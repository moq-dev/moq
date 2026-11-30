# [S] The incremental union property test finishes under load

## Goal

The `@moq/net` test `ranges.test.ts` "the incremental union matches a full fold" finishes well
inside bun's default 5 s timeout during a loaded parallel `just check`, keeping the same coverage
of `Ranges.add`/`remove` against a full `union` fold, without raising its timeout.

## Plan

Seen once, during a busy parallel `just check` on
[moq-dev/moq#9968](https://github.com/moq-dev/moq/pull/9968) (2026-11-29): it timed out at 5 s. It
passes in 1.5 s alone, and that PR does not touch `ranges.ts`.

The test is CPU-bound: 20,000 random steps, each running a full `union(held)` fold over up to
about 24 held ranges, mapping both unions through `rangeKey` and comparing them with
`toEqual` and `Bun.deepEquals`. Measure where the 1.5 s goes first. Then cut the per-step cost
or the step count to what still reaches the same states (for example, how many steps the seed
needs before it stops finding new held-set shapes), so the run is a fraction of the timeout
on a loaded host. If `Ranges` itself is what is slow, fix that instead.

Public API: none. Wire: none.
