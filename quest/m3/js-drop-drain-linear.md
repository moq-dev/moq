# [S] A JS reader drains a burst of drop runs in one pass

## Goal

In `@moq/net`, a reader that drains N separate drop runs together (a plain reader whose drops landed between polls, or a front's ordered reader whose drops land with the group above them) costs O(N log N) or better, not O(N²). N is chosen by the peer, so the cost must not grow quadratically in it. Non-goals: changing which gaps a reader reports, or their order.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3 (rejected: close and wait for [rs2ts-js](/quest/m5/rs2ts-js.md); the cost is peer-controlled and has no small cap).

Where the cost is (checked on `main` at `8bb6965325`):
- `Reader.#tryDrop` in `js/net/src/resume.ts` returns one run per call. Each call re-filters `#drops`, walks it, and copies it again through `removeRun` (`js/net/src/internal.ts`). So draining N runs is O(N²).
- The plain reader in `js/net/src/track.ts` is milder: an O(N) `#pending.shift()` per run.
- N has no small bound. Alike neighbours merge, but a peer can send many separate runs. The 4096 cap in `ledger.ts` applies to arrivals, not drops.
- Rust already has the right shape: `take_queued_drops` (`rs/moq-net/src/model/track.rs`) drains everything at once, and `take_drops_below` (`rs/moq-net/src/model/resume.rs`) inserts each run into a range map. Mirror that shape.

Steps:
1. Add a bench over burst size (for example 16 to 16k runs) for both paths. Start timing before the burst is inserted and stop after the drain, because inserting can be quadratic too: the front copies its growing drop array on each insertion, and the plain reader rebuilds `#pending` for each changed span. Record the before numbers in the PR.
2. Batch both the insertion and the drain: drain every reportable gap below the next group in one pass, and rebuild each queue once.
3. Record the after numbers. Keep the existing drop-ordering tests green.

Public API: none. Wire: none.

## Required

- [A JS front's ordered reader reports a drop that lands with the group above it](/quest/m2/js-front-drop-with-next-group.md) - adds the front path this quest benches and fixes

## Closes

- [#10498](https://github.com/moq-dev/moq/issues/10498)

