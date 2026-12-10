# [S] Return EOF on js/net groups continued from a replaced copy cache

## Goal

In `js/net`, an open group continued by `Recover` from a replaced copy's cache that holds the group whole returns `undefined` (EOF) from `readFrame()` after its final frame instead of hanging in recovery, verified for both carried and minted identities. Non-goals: changing how genuine short closes recover from newer routes, or changing wire behavior.

## Plan

Decided 2026-12-10 (maintainer, `/quest-import` of [moq-dev/moq#11251](https://github.com/moq-dev/moq/issues/11251)): ✅ fix in `0.22.0`.

Context: surfaced during review of [moq-dev/moq#11249](https://github.com/moq-dev/moq/pull/11249) (`## Follow-ups`), affecting both carried and minted identities on `main`.

Guidance:

- Root cause in `js/net/src/resume.ts` (`Recover.#replace` -> `reader.holding(this.key, current)[0]` -> `#replacement(cached, held)`) and `js/net/src/group.ts` (`#continues`): `#replacement` records `this.#generation = held.generation` (which is older than `route.generation`). When `readFrame()` finishes the last frame of that cached whole group and encounters a bare FIN (`state.end === undefined`), `group.ts` `#continues` consults `Recover.wants({ kind: "closed" })`, which sees `route.generation !== this.#generation` and returns `true`, sending `readFrame()` back into `#replace` where it hangs waiting on the newer route instead of ending with EOF.
- Distinguish a cached complete group from a copy truncated by a route switch or check whether a replaced copy's cached group was whole (not short-closed by route loss or a Position End cap) so `Recover` lets `readFrame()` settle at EOF once all frames are read, while keeping short-close recovery intact for genuinely truncated groups.
- Reproduce first by extending the replaced-copy continuation test in `js/net/src/resume.test.ts` with a final `readFrame()` asserting `undefined` (EOF) for both carried and minted identities, and ensure existing short-close recovery tests still pass.

Public API: none. Wire: none.

## Closes

- [#11251](https://github.com/moq-dev/moq/issues/11251)

## Related

- [Settle js/net resume finished() and sub.closed without a cursor poll](/quest/0.22.0/js-resume-terminal-waiters.md) - sibling `js/net/src/resume.ts` fix from `#11249`
