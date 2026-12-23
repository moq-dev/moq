# [M] Forward drop verdicts on received @moq/net tracks and document closing Requests

## Goal

A `@moq/net` publisher forwarding a received `moq-lite-07` track accounts for every group in a bounded range so bounded reads end cleanly as they do through a Rust relay, and `dropGroups` documentation shows closing the `Requests` handle with `using requests = track.requests()`.

Non-goals: public API or wire changes, timers or polling, changing what an open `Requests` handle means, or redesigning failover.

## Plan

Imported 2026-12-22 from [#13261](https://github.com/moq-dev/moq/issues/13261).

Settled maintainer decisions (2026-12-22):

- ✅ Rescope [#13261](https://github.com/moq-dev/moq/issues/13261) to the real JS-only forwarding drop-verdict bug found during triage (`[M]` in `0.22.x`), plus retesting [#13242](https://github.com/moq-dev/moq/pull/13242)'s `placements` suspicion once fixed (rejected: closing as a test mistake and filing a separate issue; closing without planning due to `0.23` JS port retirement).
- ✅ Keep open `Requests` handle semantics unchanged (matching Rust) and include a docs-only fix showing `using requests = track.requests()` in `dropGroups` doc examples, without editing locked published sections of `js/net/MIGRATE.md` (rejected: letting a drop settle lookups while a `Requests` handle is open; leaving docs unchanged).

### Background

1. **Why the original repro hung**: `producer.requests().dropGroups(2n, 4000n)` opened a `Requests` handle and left it open without reading fills. As `js/net/src/fill.ts:740-757` already documents, an unread open `Requests` handle stalls readers waiting on misses. Rust avoided the stall only because `impl Drop for Requests` (`rs/moq-net/src/model/track/producer.rs:2020`) closed the temporary handle at the end of the statement. Once the handle is closed, both Rust and JS end cleanly on direct sessions.
2. **Real JS-only forwarding bug**: With all `Requests` handles closed (and no failover), a JS publisher manually forwarding a received `moq-lite-07` track via `claim()` at `maxAge = 0` omits drop verdicts. In `js/net/src/lite/publisher.ts:2857`, `hooks.tryRecvGroup(track, emitRange)` never returns the drop for `2..4000` on a warm copy or `4000..4001` on a cold copy, hanging bounded reads (`5..4000`, `0..4000`, `5..8000`) where a Rust relay ends cleanly on every case.
3. **Migration guide constraint**: Both `## 0.4 -> 0.22` (where `dropGroups` and `requests()` appear at `js/net/MIGRATE.md:134-151`) and `## 0.22.x (next patch)` already exist on `origin/release:js/net/MIGRATE.md`, so `sh/migrate.sh` rejects edits to those published sections. Keep `js/net/MIGRATE.md` unchanged and put the `using requests = track.requests()` doc updates in the JSDoc for `Requests.dropGroups` (`js/net/src/fill.ts:836-858`) and `Requests` / `Producer.requests()` (`js/net/src/fill.ts:740-760`, `js/net/src/track.ts`).

### Implementation steps

1. Add failing tests for the warm and cold `moq-lite-07` forwarding cases (with `Requests` handles explicitly closed) that reproduce the hang on `5..4000`, `0..4000`, and `5..8000`.
2. Trace why the received copy's reader (`js/net/src/track.ts` `#tryRecvGroup` and underlying copy/state tracking) withholds the drop verdict, comparing directly against Rust's `Cursor` (`rs/moq-net/src/model/track/cursor.rs`).
3. Fix the root cause in the reader/copy layer so the received track reports the drop verdict accurately, rather than inventing drops in `js/net/src/lite/publisher.ts`.
4. Port the five cases from [#13242](https://github.com/moq-dev/moq/pull/13242) (`rs/moq-net/tests/integration/warm_time_range.rs`) to `@moq/net`. Only if one of those cases fails, fix `#backfillGaps` in `js/net/src/resume.ts:1558-1600` to wake the reader (`this.wake()`, bumping `#changed`) when it resolves a raised time start itself so `armSubscription` (`js/net/src/lite/publisher.ts:905-926`, via `Reader.changed` at `js/net/src/resume.ts:3153-3175`) wakes and sends `SUBSCRIBE_START` (bumping `this.placements` at `js/net/src/resume.ts:739` only for in-flight ranking).
5. Update `dropGroups` JSDoc examples in `js/net/src/fill.ts` (and `Producer.requests()` / `Finished.requests()` JSDoc where helpful) to use `using requests = track.requests()` so callers do not accidentally leak an unread handle. Do not edit locked published sections of `js/net/MIGRATE.md`.

### Risks and invariants

- Never report a drop for a group that may still arrive.
- Never re-ask upstream for a declared skip, and recover a dropped (`SUBSCRIBE_DROP`) or stale (`SUBSCRIBE_OLD`) group at most once per fill that owes it (per `drafts/draft-lcurley-moq-lite.md:912-913,950` and `js/net/src/lite/fills.ts:24-30,226-229`).
- Do not emit the same drop verdict twice.

### Verification

- Test warm and cold copies, with and without `Front`, at `maxAge` 0 and 1 hour, across 1 and 2 hops, plus direct-session controls (closing `Requests` handles in every test).
- Confirm the ported cases from [#13242](https://github.com/moq-dev/moq/pull/13242) pass.
- Run `just check` and `just test interop --all` (if any wire-adjacent publisher/subscriber path changes).

Public API: none. Wire: none.

## Closes

- [#13261](https://github.com/moq-dev/moq/issues/13261)

## Related

- [Replay moq-net cache-oracle cases against the @moq/net reader](/quest/0.22.0/js-net-oracle-case-replay.md) - broader `@moq/net` reader replay against Rust cache-oracle fixtures
- [moq-dev/moq#13242](https://github.com/moq-dev/moq/pull/13242) - Rust warm-relay bounded time-range fix whose five cases should be retested against JS
- [moq-dev/moq#13211](https://github.com/moq-dev/moq/pull/13211) - edits `js/net/src/lite/publisher.ts` and `js/net/src/track.ts`
- [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) - introduces the Rust metamorphic cache oracle and regression cases
