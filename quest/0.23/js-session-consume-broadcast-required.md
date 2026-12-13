# [XS] Make Connection.Session's consumeBroadcast required in @moq/net

## Goal

`Connection.Session.consumeBroadcast(path)` in `@moq/net` is a required method at the `0.23` break, and the internal `Established` type in `js/net/src/connection/session.ts` is gone, with every former use reading `Session`.

## Plan

Decided 2026-12-13 (maintainer, via `/quest-run`): ✅ `consumeBroadcast` is optional on the released `Connection.Session` interface during `0.22.x`, so implementations written against `0.22.1` still compile, and becomes required at the next breaking release (rejected: class-only; accepting the break in `0.22.x`). The additive half is the PR that resolved `quest/0/api-diff-additive-breaks.md`.

- Drop the `?` from `consumeBroadcast` in `js/net/src/connection/session.ts`, along with its JSDoc paragraph on why it is optional.
- Replace `Established` with `Session` across `js/net/src/connection/` and `js/net/src/auth.test.ts`, then delete it.
- Update `js/net/api/index.api.md` and note the change for implementers in the PR's `Impact` and `MIGRATE.md`.

Public API: `@moq/net` `Connection.Session.consumeBroadcast` becomes required (breaking for custom `Session` implementations). Wire: none.
