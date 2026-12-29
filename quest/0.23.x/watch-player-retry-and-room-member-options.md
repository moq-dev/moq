# [S] Add Player.retry() and forward Room/Remote video/audio defaults to Member

## Goal

Add `Player.retry()` on `@moq/watch` (exposed as `Member.retry()` on `@moq/room`) and forward optional default `video`/`audio` playback settings from `Room` and `Remote` into each `Member` they create, so custom compositors such as `hang.live` can use `Member` directly without closing and replacing `member.player`, re-subscribing `Metadata.consume`, or manually proxying signals.

Non-goals: breaking existing `Player`, `Member`, `Remote`, or `Room` constructors or fields, changing wire formats, or duplicating features already landed on `main` (`Source` `connection` forwarding and `MemberProps.video`/`audio` options).

## Plan

Decided 2026-12-28 (maintainer, `/quest-import` triage of `#14880`): ✅ plan a trimmed split in `quest/0.23.x/` (this quest plus [room-screen-metadata-and-chat-latest.md](/quest/0.23.x/room-screen-metadata-and-chat-latest.md)), dropping the already-implemented items and keeping each additive JS contract independently landable (rejected: planning in `0.22.x`, bundling all `#14880` items into one `[M]` quest, or closing until `hang.live` pins `main`).

### Already implemented on `main` (no work needed)

- **Item 4 (`connection` forwarding via `Source`)**: `js/room/src/source.ts:10-30`, `js/room/src/room.ts:46-68`, and `js/room/src/remote.ts:25-170` already accept `connection` (or `origin`) via `Source` and forward `{ ...source }` from `Room` → `Remote` → `Member` → `Watch.Player`.
- **Item 1a on `Member` (`video` / `audio` options and signals)**: `js/room/src/remote.ts:24-85` already accepts `MemberProps.video?: SignalInputs<Watch.PlayerVideo>` and `MemberProps.audio?: SignalInputs<Watch.PlayerAudio>`, forwards them to `new Watch.Player(...)`, and exposes `member.video` (`target`, `canvas`, `visible`, `backend`, `priority`) and `member.audio` (`target`, `volume`, `muted`, `pan`, `priority`) directly as the player's own controls.

### Settled additive JS API & lifecycle semantics

1. **`Player.retry(): void` (`js/watch/src/player.ts`)**:
   - Add a synchronous, idempotent `retry(): void` method on `Watch.Player` beside `reset()` (`js/watch/src/player.ts:739-742`).
   - **Distinction from `reset()` and `video.retry()`**:
     - `player.reset()` stays strictly a healthy-playback buffer/clock re-anchor (`this.sync.reset(); this.audio.reset();`).
     - `Video.Decoder.retry()` (`js/watch/src/video/decoder.ts:748-749`) is promoted from `@internal` to public (calling `this.source.retry()` when `#selection.peek().kind === "failed"`).
     - `player.retry()` is the unified, in-place recovery entry point across the player's own failed pipelines:
       - **Guard**: no-op when the player is closed or `!this.controls.enabled.peek()`, and no-op for any subsystem that is currently healthy (never interrupts healthy playback).
       - **Broadcast & catalog failures** (`broadcast.out.error` / `broadcast.catalogError`): add an internal `retry(): void` on `BroadcastReader` (forwarded by `Rewind` to the active `playing` broadcast) that bumps an internal retry signal read by `#runBroadcast` and `#runCatalog` only when an error is present, cleanly cancelling the failed effect scope via `effect.cleanup` before issuing a fresh request/catalog subscription.
       - **Video decoder failures**: invoke `this.video.retry()` (forgets failed renditions and bumps `attempt`, tearing down the failed rendition effect before restarting selection).
       - **Audio decoder failures**: add `Audio.Decoder.retry(): void` in `js/watch/src/audio/decoder.ts` that, when `#phase.peek().kind === "failed"` or `#unrenderable.peek() !== undefined`, resets `#phase` to `{ kind: "stopped" }`, clears `#undecodable`/`#unrenderable`, and bumps an internal retry signal so `#runDecoder` / `#runWorklet` tears down the failed scope and starts a fresh attempt.
       - **Borrowed `connection` and `renderer` errors**: `Player` borrows `Moq.Connection` (which a `Room` shares across every `Member`), so `player.retry()` does **not** call `connection.retry()` (callers retry a shared connection explicitly via `connection.retry()`, as `refused-indicator.ts` already does). `renderer.out.error` (`InvalidStateError`/`NotSupportedError`) requires a fresh canvas or backend per `js/watch/src/video/renderer.ts:46-51` and is left untouched. Document both clearly in JSDoc.
   - **Identity, cancellation, and re-entry guarantees**:
     - Retries strictly in place on the existing `Player` instance: it never closes `Player.#signals` or replaces `this.broadcast`, `controls`, or `out` signals, so external `Metadata.consume(member.player.broadcast)` subscriptions stay attached with zero duplicate consumers.
     - Synchronous repeated calls, calls racing with reconnect/re-announce/late tracks/close, or calls while disabled or paused must never throw, leak subscriptions, or spawn overlapping decode/request loops (each subsystem's `Effect` cancels and cleans up the previous attempt before starting the next). A failed player recovers on `retry()` even while `paused` (whereas a healthy paused player, or any disabled or closed player, is a no-op).
     - Caller-driven with no hidden internal retry timer/backoff loop (matching `Moq.Connection.retry()` and `Local.*.retry()`).
   - Update `js/watch/src/ui/components/failed-indicator.ts` only if beneficial to keep existing retry UI consistent without changing its public props.

2. **`Member.retry(): void` (`js/room/src/remote.ts`)**:
   - Add `retry(): void` on `Member` delegating to `this.player.retry()`, preserving `Member` identity, `member.video`, `member.audio`, `member.user`, `member.out.preview`, and its single `Metadata.consume(this.player.broadcast)` subscription.

3. **Optional `video` / `audio` defaults on `RoomProps` and `RemoteProps` (`js/room/src/remote.ts`, `js/room/src/room.ts`)**:
   - Add optional default playback settings to both `RemoteProps` and `RoomProps`:
     ```ts
     /** Seed each member's {@link Member.video}, except `canvas` (which is per-member). */
     video?: SignalInputs<Omit<Watch.PlayerVideo, "canvas">>;
     /** Seed each member's {@link Member.audio}. */
     audio?: SignalInputs<Watch.PlayerAudio>;
     ```
   - Omitting `canvas` at the `Room`/`Remote` level makes accidentally sharing one `<canvas>` across multiple `Member`s unrepresentable, while callers still set `member.video.canvas` per member (and headless compositors pass `video: { visible: "always", target: ... }` cleanly).
   - Plain values seed an independent `Signal` on each constructed `Member` (via `Signal.from` in `Player`); passed `Signal` instances share live reactive state across members (matching `MemberProps` and `LocalProps`).
   - `Room` stores `{ video, audio }` and passes them into `new Remote({ ...this.#source, identity, ...paths, video, audio })` (`js/room/src/room.ts:62-66`); `Remote` stores `{ video, audio }` and passes them into `new Member({ ...source, kind, path: current, video, audio })` (`js/room/src/remote.ts:152-163`).

### Tests & Verification

- `js/watch/src/player.test.ts` (and `audio/decoder.test.ts` / `broadcast.test.ts`):
  - `player.retry()` recovers video decode failures, audio decode/worklet failures, broadcast refusals, and catalog errors in place while keeping `player.broadcast` and signals intact.
  - `player.retry()` is a no-op when healthy (including healthy while paused), disabled, or closed; recovers a failed player even while `paused`; handles rapid repeated calls, close/reconnect/retry races, late tracks, and both canvas and headless (`visible: "always"`, no `canvas`) targets; leaves `connection` and `renderer` errors untouched; stays distinct from `player.reset()`.
- `js/room/src/remote.test.ts` and `js/room/src/room.test.ts`:
  - `Room` and `Remote` forward plain (per-member independent) and `Signal`-backed (shared) `video` and `audio` defaults into both `camera` and `screen` `Member`s.
  - `member.retry()` recovers playback while preserving `Member` identity, `member.video`/`member.audio`, `member.user`, `member.out.preview`, and a single `Metadata.consume` subscription (verified with no duplicate metadata consumers).
- Run `just js fast watch`, `just js fast room`, `just check`, and `just ci`.

Public API: additive JS methods/options in @moq/watch and @moq/room. Wire: none.

## Closes

- [#14880](https://github.com/moq-dev/moq/issues/14880)

## Related

- [Add screen-share user metadata on Local and latest-only Chat.Consumer helper](/quest/0.23.x/room-screen-metadata-and-chat-latest.md) - sibling `#14880` additive `@moq/room` API quest
