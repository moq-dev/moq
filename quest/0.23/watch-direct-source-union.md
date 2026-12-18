# [S] Replace @moq/watch direct mode with a discriminated source union

## Goal

`@moq/watch` (`Broadcast`, `Player`, and `<moq-watch>`) supports watching a named broadcast directly over a session (`Connection.consumeBroadcast`) through a single discriminated source input (or `Origin.Reader` adapter) instead of parallel overriding `origin` / `follow` / `direct?` fields, with full HTML attribute support on `<moq-watch>`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ drop the unpublished `direct?` overriding flag from `@moq/watch` in [cleanup-js-unpublished-apis](/quest/0.22.0/cleanup-js-unpublished-apis.md) (originally added in [moq-dev/moq#11130](https://github.com/moq-dev/moq/pull/11130)) and re-introduce direct watching here in `0.23` with a single unrepresentable-conflict shape (rejected: shipping parallel overriding `direct?` in `0.22.1`).

Steps:
- Model broadcast resolution on `BroadcastInput` / `PlayerInput` as a single discriminated source (or wrap `Connection.consumeBroadcast` as an `Origin.Reader` implementation so `Broadcast` and `Player` take one source field with no overriding `direct?` flag).
- Wire `<moq-watch>`'s `observedAttributes` and `controls` cleanly for direct mode alongside `follow`.
- Regenerate `js/watch/api/{index,element}.api.md` and document migration in `js/watch/MIGRATE.md` if `BroadcastInput`/`PlayerInput` changes shape.

Public API: breaking in `@moq/watch` (if replacing `origin`/`follow` with a single source union) or additive via `Origin.Reader`. Wire: none.

## Related

- [Clean up unpublished JS APIs (@moq/auth, @moq/room, @moq/publish, @moq/watch)](/quest/0.22.0/cleanup-js-unpublished-apis.md) - dropped the unpublished `direct?` flag ahead of `0.22.1`
