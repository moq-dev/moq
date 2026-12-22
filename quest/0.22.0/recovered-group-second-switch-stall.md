# [M] Stop a recovered group read from stalling across a second route switch

## Goal

A group read cut by any number of route changes in `rs/moq-net` continues from a route that can still serve it, or fails, and never waits forever while such a route is serving.

Non-goals: public API or wire changes, or a timeout that hides the stall.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ plan fixing [#13117](https://github.com/moq-dev/moq/issues/13117) now against `rs/moq-net/src/model/resume/recover.rs` with a standalone test rather than waiting on the unapproved redesign in [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065), because `recover.rs` survives #13065's proposed deletion of `reader.rs` (marked `AFK (unsure)` on the import PR so `/quest-back` can defer if #13065 settles first; rejected: waiting on #13065).

### Verified leads on main

Do not assume the missed-wakeup guess in [#13117](https://github.com/moq-dev/moq/issues/13117): `Recover::poll` (`rs/moq-net/src/model/resume/recover.rs:282-300`) and `Recover::wants` (`recover.rs:115-119`) already register for route changes before inspecting route state. Check this stronger lead first:

- A retryable fetch failure stored as `Fetch::Refused` parks the read (`recover.rs:602-609`, `:582`).
- Same-route retries only trigger on route `news`, which is `None` (not tracked) for subscribed groups (`recover.rs:32-35`, `:560-568`).
- A final fetch refusal also parks a merely stalled (`!settled`) read (`recover.rs:624-630`).
- Unbounded ordered readers (`rs/moq-relay/tests/integration/fault_schedules/client.rs:307-309` on draft PR [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829)) have no expiry budget in `poll_old` (`recover.rs:392-396`) to end that wait.

### Approach

1. **Trace seed 22 case 2545:** run the repro on draft PR [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) (`rs/moq-relay/tests/integration/fault_schedules.rs:112-115`) to confirm the exact point where the read parks.
2. **Write a standalone failing test:** add an engine-independent regression test in `rs/moq-net/src/model/resume/test.rs` (nearest tests at `:1231` and `:1538`) or `rs/moq-net/src/model/resume_model.rs` without depending on `fault_schedules.rs` ([moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) is still a draft and not on `main`): read two frames from route A, recover onto route B, withdraw route B, and serve route C with an unbounded ordered reader (covering route C refusing or failing the fetch).
3. **Fix the verified root cause:** check `rs/moq-net/src/model/resume/recover.rs`, `rs/moq-net/src/model/group.rs:5787-5938` (`poll_resumed`), `rs/moq-net/src/model/frame.rs:1580-1604`, and `rs/moq-net/src/model/resume.rs:417-446,457-468` (`serve_from`, `park`). Note that `recover.rs` survives draft PR [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065)'s proposed deletion of `reader.rs`, and open PR [moq-dev/moq#13001](https://github.com/moq-dev/moq/pull/13001) edits `recover.rs` too.
4. **Check seed 21 case 3040 separately:** trace it independently; if it is a different bug, file a separate issue and point `KNOWN` there instead of folding an unrelated fix in here.
5. **Run `verify-resume` if covered functions change:** run the TLA+ checks per `REVIEW.md` if changing `recover.rs` functions in the Coverage table, noting that `.claude/skills/verify-resume/SKILL.md:63` omits more than two routes (so `StaleRecover` does not cover the 3-route path on its own).
6. **Delete the `KNOWN` entry:** whichever PR lands after [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) deletes the `#13117` `KNOWN` entry from `rs/moq-relay/tests/integration/fault_schedules.rs`.

Public API: none. Wire: none.

## Closes

- [#13117](https://github.com/moq-dev/moq/issues/13117)

## Related

- [One logical track per front spike](/quest/0.22.0/failover-one-track-spike.md) - draft PR #13065 proposes deleting resume/reader.rs while keeping recover.rs
