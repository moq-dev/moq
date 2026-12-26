# [M] Recover reset groups spanning a reconnect in Rust and JS

## Goal

After a reconnect where a group spans both sessions and is then reset, a reader (whether lagging or keeping up) receives the same frames and clean ending as over a single session, in both Rust and JS (matching each language to its own single-session control semantics: Rust delivers readable frames already held on the old copy, drops unread frames on the reset copy, and concludes with the single-session ending rather than permanently hanging; JS keeps buffered frames and ends cleanly).

Non-goals: changing either language's single-session reset semantics; changing public APIs or wire behavior (`just api-diff --deny --changed=origin/main` passes).

## Plan

Imported 2026-12-25 from [moq-dev/moq#14238](https://github.com/moq-dev/moq/issues/14238).

Decided 2026-12-25 (maintainer): ✅ place in `0.22.0` as a shipped-code bug fix covering both Rust (`rs/moq-net`) and JS (`js/net`), wider than the JS-only report.

Sequence after open PR [moq-dev/moq#14209](https://github.com/moq-dev/moq/pull/14209) (implementing `/quest/0.22.0/js-net-reconnect-late-uni-withdrawal.md`). Note overlap with open PRs [moq-dev/moq#14144](https://github.com/moq-dev/moq/pull/14144), [moq-dev/moq#14231](https://github.com/moq-dev/moq/pull/14231), and [moq-dev/moq#14214](https://github.com/moq-dev/moq/pull/14214).

### Verified findings (`origin/main`)

- **JS (`js/net`)**: a lagging reader loses frames (with 1, 2, or 3 frames held from the old session) when a group spans a reconnect and is then reset. `cachedMirror` (`js/net/src/track.ts:3010-3021`, specifically `:3012` checking `entry.group.closed.peek() instanceof Error`) and `cachedHolds` (`js/net/src/track.ts:2967-2971`) refuse a reset group, so `Recover.#replace` (`js/net/src/resume.ts:4384`, cached-group lookup at `:4417-4419` and `:4480-4483`) misses the buffered frames and falls back to a fetch (`:4496-4513`).
- **Rust (`rs/moq-net`)**: both keeping-up and lagging readers hang permanently (still stuck a simulated hour after both sessions die) when a group spans a reconnect and is then reset. Reproduced on both `main` and PR [moq-dev/moq#14209](https://github.com/moq-dev/moq/pull/14209); groups that finish normally are unaffected. Investigate `Recover::poll` (`rs/moq-net/src/model/resume/recover.rs:248-415`, including `held` at `:444-462`, `poll_serving` at `:466-532`, and `poll_fetch` at `:568-643`) and `poll_resumed` (`rs/moq-net/src/model/group/consumer.rs:599-752`).

### Approach

1. **Reproduce in both JS and Rust**: add regression tests in `js/net/src/reconnect.test.ts` and `rs/moq-net/tests/integration/silent_hangup.rs` covering lagging and keeping-up readers when a group spans a reconnect and is reset, with 1, 2, and 3 held frames from the old session and both broadcast-open and broadcast-closed cases, comparing against a single-session control.
2. **Fix JS recovery**: scope the relaxed reset-group lookup in `cachedMirror` (`js/net/src/track.ts:3010-3021`), `cachedHolds` (`js/net/src/track.ts:2967-2971`), and `Recover.#replace` (`js/net/src/resume.ts:4384-4540`) strictly to `Recover` continuing a group its reader already holds, leaving other callers of `cachedMirror` refusing reset groups, so a lagging reader keeps buffered frames from the reconnected session's reset group and ends cleanly.
3. **Fix Rust recovery**: root-cause and fix the permanent hang in `Recover::poll` (`rs/moq-net/src/model/resume/recover.rs:248-415`) and `poll_resumed` (`rs/moq-net/src/model/group/consumer.rs:599-752`) so both keeping-up and lagging readers never hang and match the single-session Rust control.

### Verification

- Confirm the new Rust cases (lagging and keeping-up) and JS lagging cases (1/2/3 held frames, broadcast open and broadcast closed) fail before the fix and pass after; keep the JS keeping-up cases as regression guards that pass both before and after.
- Run `verify-resume` and `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`) because `rs/moq-net/src/model/resume/` changes.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Required

- [Conclude reconnected tracks after withdrawal without waiting on a silent old session](/quest/0.22.0/js-net-reconnect-late-uni-withdrawal.md) - implemented by [PR #14209](https://github.com/moq-dev/moq/pull/14209); sequence after it lands to avoid resume/test conflicts

## Closes

- [#14238](https://github.com/moq-dev/moq/issues/14238)

## Related

- [Preserve read completion and verdicts across route replacement](/quest/0.22.0/cache-oracle-bugs/route-handover-verdicts.md)
- [moq-dev/moq#14144](https://github.com/moq-dev/moq/pull/14144) - warm-vs-cold relay randomized comparison
- [moq-dev/moq#14231](https://github.com/moq-dev/moq/pull/14231) - edits `rs/moq-net/src/model/resume/`
- [moq-dev/moq#14214](https://github.com/moq-dev/moq/pull/14214) - edits `rs/moq-net/src/model/group/`
