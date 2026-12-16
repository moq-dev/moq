# [S] Play known unlisted broadcasts directly in @moq/watch

## Goal

`Broadcast`, `Player`, and `<moq-watch>` expose an explicit direct unlisted playback mode so an application on a discovery-capable session can play a known unlisted broadcast address directly (bypassing announcement discovery via `@moq/net`'s direct consumption from [#11130](https://github.com/moq-dev/moq/pull/11130)) without changing `follow: false` semantics or breaking ordinary announcement-based discovery.

Non-goals: changing `follow: false` behavior, changing how announced broadcasts discover or follow restarts, or exposing unlisted broadcasts in discovery/hidden-path listings.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11954](https://github.com/moq-dev/moq/issues/11954)): ✅ fold server-side miss source-grant resolution into [pluggable routing](/quest/0.22.x/pluggable-routing.md) and pair it with this `@moq/watch` quest adding an explicit direct unlisted playback mode on `Broadcast`, `Player`, and `<moq-watch>` while leaving `follow: false` semantics unchanged (rejected: two separate quests without folding into `pluggable-routing.md`; changing `follow: false` semantics).

Guidance:

1. **Session-capable direct API on `Broadcast`, `Player`, and `<moq-watch>` (`js/watch/src/broadcast.ts`, `player.ts`, `element.ts`)**:
   - A discovery-capable `Origin.Reader` cannot consume an unannounced broadcast directly (`origin.request` fails `Unroutable` after discovery syncs without a matching route, `js/net/src/origin.ts:2713`, and an origin can aggregate multiple sessions). Direct consumption lives on `Connection.consumeBroadcast` (`js/net/src/connection/pool.ts:464`), whose returned `Broadcast.Consumer` ends when that live session ends and must be reacquired after reconnects.
   - Add an opt-in direct unlisted consumption input to `BroadcastInput` and `PlayerInput` that carries a session-capable source (e.g. an optional reactive `Connection` / `Pick<Moq.Connection, "status" | "consumeBroadcast">` or direct-consume callback alongside `origin`, plus an explicit opt-in `direct` mode on `MoqWatch`, which already owns or borrows a `Moq.Connection`).
   - Keep `just api-diff --deny js` (`sh/api-diff/breaks.awk`) clean during `phase = "additive"`: make any new input field optional on `BroadcastInput`/`PlayerInput` (a required property on an exported object type breaks `breaks.awk`), and check whether adding a new HTML attribute to `OBSERVED` triggers an `observedAttributes` / `attributeChangedCallback` tuple break in `element.api.md` (if so, expose the JS property in `0.22.x` or scope any `breaks.awk` change carefully; document clearly).
   - Leave `follow: false` behavior untouched: `follow: false` still relies on ordinary discovery/requesting on `origin` without forcing direct consumption on a discovery-capable connection.
2. **Direct consumption and reconnect lifecycle (`js/watch/src/broadcast.ts`)**:
   - When direct mode is active, subscribe via the session-capable source (`Connection.consumeBroadcast(path)`) whenever public `Connection.status` is connected without waiting for `origin.announced(...)` to report a matching route, and watch both public `Connection.status` and the active `Broadcast.Consumer.closed` signal so the direct broadcast is reacquired cleanly both after disconnects/reconnects and after a GOAWAY session replacement where `status` remains connected (`Connection.#established` is private at `js/net/src/connection/pool.ts:263`).
   - Ensure `#runStatus` reflects connecting/live/offline/error from the direct connection & broadcast lifecycle instead of forcing `"offline"` because `watchCovered(...).synced` finished with no announcement, and surface real refusals (`Unauthorized`, `Unroutable`, etc.) cleanly on `out.error` / `status`.
   - Keep catalog relative references and includes working cleanly alongside direct root consumption, and preserve ordinary discovery when direct mode is off.
3. **Tests**:
   - Add unit tests in `js/watch/src/broadcast.test.ts`, `js/watch/src/player.test.ts`, and `js/watch/src/element.test.ts` proving:
     - Direct unlisted playback succeeds on a discovery-capable connection when discovery syncs with zero matching announcements.
     - Ordinary discovery (`direct` off, both `follow: true` and `follow: false`) behaves identically to before.
     - Refusals (e.g. `Unauthorized` when a viewer's grant is narrowed or revoked on an unlisted alias) stop playback and surface cleanly.
   - Add an end-to-end interop test against a `moq-relay` serving an unlisted local alias via [pluggable routing](/quest/0.22.x/pluggable-routing.md) where `<moq-watch>` plays the alias directly over a discovery-capable session.
   - Update `js/watch/api/*.api.md` and run `just api-diff --deny js` and `just test interop --all`.

Public API: additive direct unlisted playback option on `Broadcast`, `Player`, and `MoqWatch` in `@moq/watch`. Wire: none.

## Required

- [Route MoQ requests over selected sessions without mesh gossip](/quest/0.22.x/pluggable-routing.md) - provides the server-side unlisted local broadcast resolution with live source-grant authorization

## Closes

- [#11954](https://github.com/moq-dev/moq/issues/11954)
