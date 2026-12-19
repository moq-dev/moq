# [XS] Expose Effect-scoped relative broadcast resolution on @moq/watch Broadcast

## Goal

Expose a public `Effect`-scoped relative broadcast resolver on `@moq/watch`'s `Broadcast` (un-hiding `relativeBroadcast` or naming it cleanly alongside public `Broadcast.include(effect, id)`) so out-of-package track readers can resolve catalog `broadcast` references through the shared announcement gate and refusal handling, with updated API snapshots and docs.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12516](https://github.com/moq-dev/moq/issues/12516)):

- ✅ Expose public `Effect`-scoped relative broadcast resolution on `Broadcast` (rejected: keeping `relativeBroadcast` `@internal`).

Steps:

- Account for [moq-dev/moq#12572](https://github.com/moq-dev/moq/pull/12572) (`/quest/0.22.0/cleanup-js-unpublished-apis.md`), which removes `direct?` from `Broadcast` in `js/watch/src/broadcast.ts`.
- Remove `@internal` from `Broadcast.relativeBroadcast(effect: Effect, rel: Path.Relative | undefined): Moq.Broadcast.Consumer | undefined` (`js/watch/src/broadcast.ts:1103`, or verify its final public name alongside `Broadcast.include(effect, id)`), confirming all parameter and return types are public exports and its TSDoc clearly distinguishes resolving a track entry's relative `broadcast` consumer from `Broadcast.include(effect, id)`'s child `Broadcast`.
- Add a unit test in `js/watch` verifying an external track reader resolving a relative `broadcast` reference shares the parent's origin, announcement gate, and refusal handling.
- Regenerate `js/watch/api/index.api.md`, document the public call in `doc/lib/js/watch.md`, and verify `just api-diff --deny --changed=origin/release js`.

Public API: additive `Broadcast.relativeBroadcast` export in `@moq/watch`. Wire: none.

## Closes

- [#12516](https://github.com/moq-dev/moq/issues/12516)

## Related

- [Clean up unpublished JS APIs (@moq/auth, @moq/room, @moq/publish, @moq/watch)](/quest/0.22.0/cleanup-js-unpublished-apis.md) - removes `direct?` from `js/watch/src/broadcast.ts` ahead of `0.22.x`
