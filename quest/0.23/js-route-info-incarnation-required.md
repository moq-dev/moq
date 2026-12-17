# [XS] Make Origin.RouteInfo.incarnation required in @moq/net

## Goal

`Origin.RouteInfo.incarnation` in `@moq/net` is a required field at the `0.23` break so callers can read it without checking for `undefined`, while standalone `Broadcast.Consumer.incarnation` continues returning `undefined`.

Non-goals: changing wire formats, changing Rust `moq-net`'s `RouteInfo::incarnation()`, or changing standalone `Broadcast.Consumer.incarnation`.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12044](https://github.com/moq-dev/moq/issues/12044).

Decided on [moq-dev/moq#11858](https://github.com/moq-dev/moq/pull/11858#issuecomment-7716883181) (maintainer): ✅ keep `Origin.RouteInfo.incarnation` optional during `0.22.x` so structural implementations written against `0.22` keep compiling, and make it required in `0.23`. Mirrors [js-session-consume-broadcast-required](/quest/0.23/js-session-consume-broadcast-required.md).

Approach:

- Drop `?` and the `0.22.x` compatibility note from `RouteInfo.incarnation` in `js/net/src/hop.ts` (once origin-route-incarnation lands, the library populates it on every delivered route).
- Update the literal route fixture in `js/room/src/room.test.ts:39` to use a real library route with its matching incarnation instead of a hand-written literal.
- Regenerate `js/net/api/index.api.md` via `just js fix` (or `MOQ_API_REPORT=update`).
- Mark the PR title with `!` and document the migration for custom `RouteInfo` implementations in the PR's `## Impact` section (for `js/net/MIGRATE.md` assembly at the `0.23` cut per `RELEASE.md`).
- Verify standalone `Broadcast.Consumer.incarnation` still returns `undefined`.

Public API: `@moq/net` `Origin.RouteInfo.incarnation` becomes required (breaking for custom structural `RouteInfo` objects). Wire: none.

## Closes

- [#12044](https://github.com/moq-dev/moq/issues/12044)
