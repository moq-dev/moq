# [S] Settle js/net resume finished() and sub.closed without a cursor poll

## Goal

In `js/net`, a `Front` subscription's non-cursor terminal waiters settle without requiring a `recvGroup()` poll: `Reader.finished()` rejects promptly when the serving copy fails with a pre-delivery route refusal (such as `Cancel`) after track metadata commits, and `sub.closed` settles when the serving copy fails terminally (`Reader.lost()`) while keeping already-buffered unread groups drainable on `recvGroup()`, matching direct `track.Subscriber` behavior. Non-goals: changing wire behavior, changing Rust `moq-net`, or dropping buffered unread groups when `sub.closed` populates.

## Plan

Decided 2026-12-10 (maintainer, `/quest-import` of [moq-dev/moq#11253](https://github.com/moq-dev/moq/issues/11253) and [moq-dev/moq#11252](https://github.com/moq-dev/moq/issues/11252)): ✅ fix both `js/net/src/resume.ts` terminal-waiter bugs in `0.22.0` while preserving buffered unread group drain per [moq-dev/moq#11249](https://github.com/moq-dev/moq/pull/11249).

Context and culprit PRs:

- Pre-delivery refusal (`#11253`): pre-existing for carried `Front` subscriptions and newly reachable for minted `lite-07` claims after [moq-dev/moq#11244](https://github.com/moq-dev/moq/pull/11244) placed minted claims behind `Front` (`carried || claim`).
- Post-delivery `sub.closed` (`#11252`): follow-up from [moq-dev/moq#11249](https://github.com/moq-dev/moq/pull/11249) and its `release` backport [moq-dev/moq#11245](https://github.com/moq-dev/moq/pull/11245).

Guidance:

1. **Pre-delivery refusal in `Reader.finished()` (`js/net/src/resume.ts`)**: `Reader.#add` (`copy.sub.info().then(..., ...)`) only triggers `#end()` when metadata fails, and `Reader.finished()` checks `route.refusal`, `route.concluded`, and `this.lost(serving, failed)` (which requires `copy.delivered`). Handle a serving copy failing with a non-closing, non-stranding route failure before delivery (`!serving.delivered`, including `claimLost()` stands) in `Reader.finished()` and/or `copy.sub.closed` notification so `finished()` rejects without needing a `recvGroup()` poll.
2. **Eager `sub.closed` on `Reader.lost()` without breaking backlog drain (`js/net/src/resume.ts`, `js/net/src/track.ts`)**: `Reader.#add`'s `copy.sub.closed.then(...)` currently returns on any error (`closed !== null`). Per `#11249`'s settled decision, calling `#fail(closed)` directly there would make `Subscriber.#tryResumed` (`js/net/src/track.ts:7663`) return the error before draining buffered unread groups. Decouple settling `sub.closed` (or update `#tryResumed` to drain buffered unread groups from `resume` before returning the terminal error, matching direct `track.Subscriber`'s `#tryNextBuffered` behavior) so `sub.closed` settles eagerly on `this.lost(copy, closed)` while queued unread groups remain readable until drained.
3. **Verify**: Extend `js/net/src/resume.test.ts` to cover (a) `finished()` rejecting on pre-delivery `Cancel` after metadata commits for both carried and minted identities without polling `recvGroup()`, (b) `expect(sub.closed.peek()).toBe(failure)` right after `await expect(finished).rejects.toBe(failure)` before `recvGroup()` for minted claim and local broadcast cases, and (c) buffered unread groups remaining readable on `recvGroup()` after `sub.closed` settles. Run `just check` (JS tests/lint/types). Note in PR `## Follow-ups` whether a `release` backport port is needed.

Public API: none. Wire: none.

## Closes

- [#11253](https://github.com/moq-dev/moq/issues/11253)
- [#11252](https://github.com/moq-dev/moq/issues/11252)

## Related

- [Return EOF on js/net groups continued from a replaced copy cache](/quest/0.22.0/js-resume-cached-group-eof.md) - sibling `js/net/src/resume.ts` fix from `#11249`
