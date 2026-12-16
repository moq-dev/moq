# [M] JS session announce forwarding per changed path

## Goal

An announce or withdrawal at an `@moq/net` origin holding many routes costs
the forwarding sessions work for the paths it touched, not a rebuild and diff
of every originated route, so a 10,000-broadcast origin announces in time
independent of its size.

## Plan

Decided 2026-12-14 (afk, /quest-afk): Track the renamed listing feed and originated-only rankings from [the origin ranking change](https://github.com/moq-dev/moq/pull/11938).

`OriginState.rebuildOriginated` in `js/net/src/origin.ts` rebuilds the whole
`originated` table from `offered` on every originated write, and the session
publishers that read it (`#advertised` in `js/net/src/lite/publisher.ts` and
`js/net/src/ietf/publisher.ts`, plus `scope.projectRoutes` for scoped
consumers) recompute their visible set over the whole table on each change.
`js/net/bench/broadcasts.ts`' `listing` rows measured about 1.2 ms per
announce at 10,000 routes with no listing open, all of it in
`rebuildOriginated` by CPU profile, after
[JS origin listings update per changed path](https://github.com/moq-dev/moq/pull/10097)
made the listings themselves per path.

- Reuse `OriginState.file` (the per-path change feed listings read) so the
  originated table and each publisher's visible set update only the changed
  paths.
- Add a bench row with one or more attached sessions at 1,000 and 10,000
  routes, and report before and after.

Public API: none. Wire: none.

## Closes

- [#10159](https://github.com/moq-dev/moq/issues/10159)
