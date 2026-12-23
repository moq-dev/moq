# [S] Ignore lingering parent routes without a catalog in TS follower

## Goal

A TS export (`moq export ts` and passthrough `Release`, both driven by `moq_mux::container::ts::Follower`) whose broadcast ends cleanly exits 0 when the only route left covering its path is a parent route that does not serve a catalog at that path, while a real replacement serving a catalog still fails with `Error::Replaced` unless `--stitch` is set.

Non-goals: wire or route-coverage changes in `moq-net`, shortening `Linger::DEFAULT`, or changing `moq transcode`'s default nested output path (`<source>/transcode.hang`).

## Plan

Decided 2026-12-22 (afk, `/quest-afk` on `/quest-import` of [moq-dev/moq#13136](https://github.com/moq-dev/moq/issues/13136)): ✅ probe another identity's catalog in `ts::Follower` before treating a covering route as a replacement, and treat a catalog refusal on another identity as "path unserved" both in `State::Resuming` and `poll_switch` (rejected: shortening `Linger::DEFAULT`; changing `moq-net` prefix coverage; changing default transcode output path; failing `--stitch` exports loudly on any covering route that refuses a catalog).

**Verified behavior on `main`:**

- Clean stdin `moq import ts` keeps its finished broadcast announced for 30 s (`Linger::DEFAULT` at `rs/moq-mux/src/linger.rs:34`, used at `rs/moq-cli/src/publish.rs:1454`).
- A follower receives every claim covering its path, including ancestor prefixes: `Follow::fold` delivers all covering claims at the cursor root (`rs/moq-net/src/model/follow.rs:75`) and `Entry::serves` lets a served route cover everything beneath its prefix (`rs/moq-net/src/model/origin.rs:2026-2031`). Over a relay, `broadcast::Consumer` does not distinguish an ancestor-prefix claim from an exact-path claim (`rs/moq-net/src/model/broadcast.rs:51-64`).
- Once a nested transcode broadcast (such as `cam.hang/transcode.hang`) finishes and withdraws its route, the source's lingering parent route (`cam.hang`) covers the nested path with another identity.
- In `State::Settling`, `rs/moq-mux/src/container/ts/follower.rs:357-363` immediately returns `Err(crate::Error::Replaced(self.path.to_string()))` for any `Some(Handed::Other(_))` when `!self.stitch`, without checking whether that identity serves a catalog at `self.path`.
- With `--stitch`, two paths fail on a lingering parent route:
  - In `State::Running`, while buffered TS output is still draining (for example under the default `--delay 1s`), `poll_switch` (`rs/moq-mux/src/container/ts/follower.rs:436-491`) subscribes to `Handed::Other`, and line 489 returns any non-`left` catalog refusal as a fatal `Err(err)`, dropping the buffered tail and exiting non-zero.
  - In `State::Resuming`, line 406 records `self.failed = Some(err)` for any non-`left` refusal, so `gone()` returns `Err(err)` when the follow timer expires.
- Meanwhile, `rs/moq-cli/src/transcode.rs:353-355` and `rs/moq-cli/src/follow.rs:54-56` already treat a refused catalog subscription on a covering route as "no publisher" for that path and keep waiting for the next identity.

**Approach:**

- In `rs/moq-mux/src/container/ts/follower.rs`, handle `Handed::Other(target)` consistently across `State::Running` (`poll_switch`), `State::Settling`, and `State::Resuming`:
  - **Settling / Resuming**: when `State::Settling` sees `Some(Handed::Other(target))`, subscribe to `target`'s catalog before deciding whether it is a replacement, reusing `State::Resuming` machinery (tracking whether the subscription is a same-identity `Return` or an `Other` identity):
    - If `subscription.catalog.poll_ok(waiter)` succeeds (`Ok(catalog)`): with `self.stitch`, carry on as today; without `self.stitch`, return `Err(crate::Error::Replaced(self.path.to_string()))`.
    - If `subscription.catalog.poll_ok(waiter)` fails (`Err(_)`): for an `Other` identity (both with and without `--stitch`), treat the path as unserved by setting `self.serving = Serving::Refused` and returning to `State::Settling` without setting `self.failed` (at `rs/moq-mux/src/container/ts/follower.rs:406`), so `gone()` finishes with the export's own `end` (`Ok(None)` on clean finish). Keep recording `self.failed` for a same-identity `Return` so `a_follower_reports_a_refused_return_at_the_follow` (`rs/moq-mux/src/container/ts/export_test.rs:11674`) continues to surface return refusals.
  - **Running (`poll_switch`)**: when `self.stitch` is set and `Handed::Other(target)` refuses its catalog (`rs/moq-mux/src/container/ts/follower.rs:487-489`), log a warning, set `self.serving = Serving::Refused`, and call `self.abandon(switching)` (restoring the draining export's priority to `0`) instead of returning `Err(err)`, so a stitched export finishes draining its buffered tail and ends cleanly once the nested broadcast ends.
  - Decide solely by whether the catalog subscription succeeded or failed; never match on error variants (per `AGENTS.md`).
- **Bound unstitched probes against a silent claim**: `State::Resuming` (`rs/moq-mux/src/container/ts/follower.rs:381-420`) currently has no timer. Bound the catalog probe of an `Other` identity whenever `!self.stitch`, for both `--follow 0s` and non-zero `--follow`, so a silent covering claim cannot hang an unstitched export indefinitely while still giving a local or relay catalog answer or refusal room to complete. Preserve the deliberate unbounded wait for stitched replacements (`a_follower_awaits_a_replacement_catalog_past_the_follow` at `rs/moq-mux/src/container/ts/export_test.rs:11522`).
- Note that `Follower<T: Followed>` drives both demultiplexed `Export` (`rs/moq-mux/src/container/ts/follower.rs:73`) and passthrough `Release` (`rs/moq-mux/src/container/ts/release.rs:1054`), so this fix covers both paths.
- If [moq-dev/moq#13123](https://github.com/moq-dev/moq/pull/13123) lands before this quest, remove its temporary `|| true` exit-status workaround in `test/transcode/run.sh` (`capture_ts`) so the transcode test asserts exit 0.

**Tests:**

- Nested path whose broadcast ends cleanly while a lingering parent route covers it without serving a catalog ends `Ok(None)` both without `--stitch` and with `--stitch` (covering both `State::Settling` and a `State::Running` drain in `poll_switch` when the child route withdraws while buffered packets remain).
- Update `a_follower_fails_a_stitch_onto_a_replacement_that_refuses_its_catalog` (`rs/moq-mux/src/container/ts/export_test.rs:11913`) to reflect the new contract: a covering route that refuses its catalog does not fail a running stitched export, leaving it playing until it finishes or a real replacement serves a catalog.
- A silent covering parent claim stays bounded without `--stitch` for both `--follow 0s` and non-zero `--follow`, while `a_follower_awaits_a_replacement_catalog_past_the_follow` (`rs/moq-mux/src/container/ts/export_test.rs:11522`) still passes with `--stitch`.
- Existing `a_follower_fails_on_a_replacement_without_stitch` (`rs/moq-mux/src/container/ts/export_test.rs:12000`), `a_follower_takes_an_unnamed_return_as_a_replacement` (`rs/moq-mux/src/container/ts/export_test.rs:12015`), and `a_follower_reports_a_refused_return_at_the_follow` (`rs/moq-mux/src/container/ts/export_test.rs:11674`) still pass.
- One relay-level reproduction test exercising a nested broadcast finishing under a lingering parent route over a real relay so session-level catalog refusal is covered end to end.

Public API: none. Wire: none.

## Closes

- [#13136](https://github.com/moq-dev/moq/issues/13136)

## Related

- [moq-dev/moq#13123](https://github.com/moq-dev/moq/pull/13123) - adds `test/transcode/run.sh` with a temporary `|| true` workaround on `export ts` that this quest removes if `#13123` lands first
