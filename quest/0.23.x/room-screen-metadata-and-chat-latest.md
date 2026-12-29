# [S] Add screen-share user metadata on Local and latest-only Chat.Consumer helper

## Goal

Allow `@moq/room`'s `Local` to optionally publish `hang/user.json` metadata on `local.screen.broadcast`, and add an opt-in latest-only helper on `Chat.Consumer` (`@moq/room`) while keeping `Chat.Consumer.next()`'s raw window history untouched, removing manual `Metadata.serve(local.screen.broadcast, ...)` and raw `Json.Window.Decoder` workarounds in downstream apps such as `hang.live`.

Non-goals: publishing user metadata on `screen.broadcast` by default (opt-in preserves minimal disclosure/privacy), altering `Chat.Consumer.next()`'s existing window event semantics, or changing any wire format.

## Plan

Decided 2026-12-28 (maintainer, `/quest-import` triage of `#14880`): ✅ split `#14880` into two independent additive quests in `quest/0.23.x/` (this quest and [watch-player-retry-and-room-member-options.md](/quest/0.23.x/watch-player-retry-and-room-member-options.md), which owns `## Closes` for `#14880`) so screen metadata and chat latest-only helpers ship cleanly without coupling to `Player.retry()` (rejected: planning in `0.22.x`, bundling into one `[M]` quest, or closing until `hang.live` pins `main`).

### Settled additive JS API

1. **Optional `user` metadata on `Local.screen.broadcast` (`js/room/src/local.ts`, `js/room/src/metadata.ts`)**:
   - **Allow partial metadata in `Metadata.serve` (`js/room/src/metadata.ts:154-224`)**:
     - Relax `serve(broadcast, { user, preview })` additively to `{ user?: UserInput; preview?: Getter<Preview> }` (existing callers passing both keep working unchanged).
     - Throw a `TypeError` if neither `user` nor `preview` is provided (fail loud).
     - Advertise in `catalog.hang` and serve via `serveSnapshot` only the tracks actually passed (`hang.user` / `hang/user.json` when `user` is provided; `hang.preview` / `hang/preview.json` when `preview` is provided), and remove only those entries on cleanup. `Metadata.consume` (`js/room/src/metadata.ts:276-306`) already handles a broadcast advertising only `hang.user` without emitting `preview`.
   - **Opt-in & deterministic precedence on `Local.ScreenProps` and `Local.Screen` (`js/room/src/local.ts:300-340, 444-522`)**:
     - Add optional `user?: boolean | UserProps` to `Local.ScreenProps` (default `undefined` / `false`) and `readonly user?: UserFields` on `Local.Screen`:
       - `undefined` or `false` (default): serve no metadata on `screenBroadcast` and leave `local.screen.user` `undefined`. Preserves privacy/minimal-disclosure and keeps existing callers that manually call `Metadata.serve(local.screen.broadcast, ...)` unaffected (no duplicate-serve error).
       - `true`: serve `{ user: this.user }` on `screenBroadcast` via `own(serve(screenBroadcast, { user: screenUser }))` and expose `local.screen.user = this.user` (live-mirrors `local.user` updates on `id`, `name`, `avatar`, `color`).
       - `UserProps` object: build `screenUser: UserFields` with **deterministic per-field precedence**: for each field (`id`, `name`, `avatar`, `color`), if the key is present on `screen.user` (`Object.hasOwn(screen.user, key)`), use `Signal.from(screen.user[key])` (so an explicit `undefined` or `Signal` suppresses/overrides that field independently of `local.user` and never leaks `local.user`'s value); if the key is omitted, share `this.user[key]` directly so omitted fields inherit live updates from `local.user`. Serve `{ user: screenUser }` on `screenBroadcast` via `own(...)` and expose `local.screen.user = screenUser`.
     - Lifecycle: `serveSnapshot` only creates `hang/user.json` while `screenBroadcast.out.active` is live (`#screenPublished`, i.e., joined and sharing), so nothing is published before joining or after a share ends, and `local.close()` tears down the metadata tracks via `own(...)`.

2. **Opt-in latest-only helper on `Chat.Consumer` (`js/room/src/chat.ts:81-123`)**:
   - Keep `Chat.Consumer.next(): Promise<Timed<Event> | undefined>` completely unchanged as the raw historical window event stream (`checkpoint`, `push`, `pop`, `skip`).
   - Add an opt-in method on `Chat.Consumer` mirroring `Json.Snapshot.Consumer.latest()`:
     ```ts
     /**
      * Return the newest surviving chat message whenever the active message changes, or
      * `{ value: undefined, at }` when the active message expires/pops and the window becomes empty.
      * Returns `undefined` when the track ends or the consumer is closed.
      *
      * Skips superseded messages in late-join or post-gap checkpoints and suppresses intermediate
      * clears within the same window header. Events consumed here are not re-yielded by {@link next}.
      */
     async latest(): Promise<Timed<string | undefined> | undefined>
     ```
   - **Exact ordering, coalescing, and clearing semantics** (leveraging `Json.Window.Consumer.range`, which `Json.Window.Decoder.#applyHeader` updates to the header's final `{ start: offset, end }` before its queued `[pop?, skip?, checkpoint?]` events drain):
     - Track `#latest?: { index: number; text: string }` on `Chat.Consumer`, updated inside a shared event validation/read helper used by both `next()` and `latest()` (preserving string validation on every record, including every record in a `checkpoint`, so invalid remote payloads reject identically on both paths).
     - On `checkpoint { index, records }`: set `#latest = { index: index + records.length - 1, text: records[records.length - 1] }` and return `{ value: #latest.text, at }` (one emission for the entire batch; older records in the late-join or post-gap checkpoint never flash).
     - On `push { index, value }`: set `#latest = { index, text: value }` and return `{ value, at }`.
     - On `pop { start, end }`:
       - If `#latest === undefined` or `end <= #latest.index` (an older message expired while `#latest` survives), keep looping without emitting.
       - If `end > #latest.index`, clear `#latest = undefined` and record `cleared = true` for the current `latest()` call. Check `this.#consumer.range`:
         - If `end < range.end`, this `pop` came from a group header that still has queued `skip` and/or `checkpoint` events from the same frame; keep looping so a superseding checkpoint in the same header replaces `#latest` directly without flashing `{ value: undefined, at }`.
         - If `end === range.end && range.start === range.end`, the window is now genuinely empty with no queued events behind it; return `{ value: undefined, at }`.
     - On `skip { start, end }`:
       - If `end < range.end`, a `checkpoint` from the same header is queued next; keep looping.
       - If `cleared && end === range.end && range.start === range.end`, return `{ value: undefined, at }`; otherwise keep looping.
     - On clean track completion or `close()`: resolve to `undefined` (distinct from `{ value: undefined, at }`, which signals an emptied active message on a live track).
     - Overlapping calls serialize cleanly through `#consumer.next()`'s existing read queue.

### Tests & Verification

- `js/room/src/metadata.test.ts` and `js/room/src/local.test.ts`:
  - `Metadata.serve` supports `{ user }` only, `{ preview }` only, and `{ user, preview }`, and throws `TypeError` when neither is provided; catalog cleanup removes only served entries.
  - `Local` default (`screen.user` omitted or `false`) publishes no `hang/user.json` on `screen.broadcast` and leaves `local.screen.user === undefined` (privacy / minimal-disclosure check; manual `Metadata.serve(local.screen.broadcast, ...)` still works).
  - `screen: { user: true }` publishes `local.user` live on `screen.broadcast` only while joined and sharing, updates live when `local.user.*` mutates, and stops on unshare/leave/close.
  - `screen: { user: { name: "Slides", id: undefined } }` overrides `name`, suppresses `id` without leaking `local.user.id`, and inherits `avatar`/`color` live from `local.user`.
- `js/room/src/chat.test.ts`:
  - `Chat.Consumer.next()` raw window history remains unchanged.
  - `Chat.Consumer.latest()` yields only the newest record on late-join multi-message `checkpoint`, yields each live `push`, ignores pops of older messages while the newest survives, emits `{ value: undefined, at }` once when the active message pops and the window empties, suppresses intermediate `undefined` flashes on post-gap `pop` + `skip` + `checkpoint` headers, emits `{ value: undefined, at }` on a post-gap empty header that popped the previous message, rejects non-string records (even superseded ones in a checkpoint), and returns `undefined` on close or track finish.
- Run `just js fast room`, `just check`, and `just ci`.

Public API: additive JS options/helpers in @moq/room. Wire: none.

## Related

- [#14880](https://github.com/moq-dev/moq/issues/14880) - `## Closes` is owned by [watch-player-retry-and-room-member-options.md](/quest/0.23.x/watch-player-retry-and-room-member-options.md)
- [Add Player.retry() and forward Room/Remote video/audio defaults to Member](/quest/0.23.x/watch-player-retry-and-room-member-options.md) - sibling `#14880` additive quest (`## Closes` owner)
