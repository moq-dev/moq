# [M] Retain unencoded audio past live rejoin and serve backfill via FetchHandler

## Goal

Keep raw audio retained under `onDemand: "retain"` (and `"all"` in JS) in both `@moq/publish` and `rs/moq-audio` available up to the broadcast's `maxAge` (within a bounded duration and byte ceiling) even after a narrow live subscription rejoins first, lazily encoding older retained PCM on demand via `0.23`'s public `FetchHandler` when a bounded history request arrives, without flooding live subscribers, burning CPU on pure-live rejoins, or corrupting live codec state.

Non-goals: encoding the full retained backlog eagerly on a narrow live join (would regress [#9572](https://github.com/moq-dev/moq/pull/9572)); retaining unbounded PCM memory when `maxAge` is unlimited (`null`/`None`); public API or wire changes.

## Plan

Imported 2027-01-01 from [#15214](https://github.com/moq-dev/moq/issues/15214).

Decided 2027-01-01 (maintainer): plan `[M]` in `quest/0.23.x/` using `0.23`'s public `FetchHandler` to lazily encode retained PCM on backfill in both `@moq/publish` and `rs/moq-audio` (rejected: discarding older PCM on live rejoin and documenting the data loss; eagerly encoding all retained PCM on live rejoin; adding pre-`0.23` `_archive` workarounds).

### Verified evidence

- **JS (`@moq/publish`)**:
  - `js/publish/src/broadcast.ts:145-153, 273`: `OnDemand` defaults to `"retain"` and promises retained raw audio up to the broadcast's `maxAge` (or 30 s when `null`).
  - `js/publish/src/audio/encoder.ts:404-407, 751-765, 1681-1686, 1750-1753, 1927-1938`: when a narrow live subscription rejoins (e.g. `Start::Live` with 100 ms `max`), `replayBudget(subscription)` returns `100 ms`, and `backlog.expire(clock(), this.#budget)` / `retained.frames.expire(clock(), this.#budget)` immediately discards all older retained PCM before a follow-up bounded history request can ask for the outage hole.
- **Rust (`rs/moq-audio`)**:
  - `rs/moq-audio/src/encode/capture.rs:46-63`: `Capture::on_demand` defaults to `true` and promises retained raw audio up to `max_age` (or 30 s when unlimited).
  - `rs/moq-audio/src/encode/producer.rs:925-935, 1283-1299`: `set_active` applies the identical `replay_budget(&sub)` -> `self.backlog.expire_within(now, budget)` discard from [#9572](https://github.com/moq-dev/moq/pull/9572).
- **`0.23` foundation**:
  - `quest/0.23/moq-net-redesign/cutover-rs.md:27` and `quest/0.23/moq-net-redesign/cutover-js.md:19` expose public `FetchHandler` on both Rust and JS `moq-net` tracks.

### Implementation steps

1. **Decouple live-replay horizon from cold retention in both `@moq/publish` and `rs/moq-audio`:**
   - When a narrow live subscription arrives, continue encoding only the tail within `replayBudget` onto the live encoder (preserving [#9572](https://github.com/moq-dev/moq/pull/9572) so live subscribers are never flooded and pure-live rejoins pay zero backfill CPU).
   - **Preserve cache reachability via `Prev`:** sequential `Track::Producer` writes default to `Prev::Group(last_key)` (`cutover-rs.md:25`), which proves to relay caches (`AGENTS.md`) that no group exists between `last_key` and the new group. Whenever a rejoin leaves unencoded cold retained PCM behind below the first live group, write that first live group with `Prev::Unknown` (or link it to the exact deterministic last retained group key if group boundaries are fixed ahead of time) so relay caches ask upstream and reach `FetchHandler` instead of answering the outage span locally as proven empty, and never violate immutable group metadata when backfill encodes those keys.
   - Instead of discarding frames older than `replayBudget` that are still within the broadcast's `maxAge`, move or keep them in a bounded cold PCM retention ring indexed by media timestamp / group boundary until they age past `maxAge` (or the 30 s default when `maxAge` is `null`/`None`) or hit a strict documented byte cap (`AGENTS.md`: never unbounded memory even under unlimited `maxAge` or high channel/sample rates).
   - Expire cold retained PCM promptly as time advances and drop it immediately on encoder/track close or fatal failure so no buffers or holds leak.
2. **Lazily encode cold retained PCM on bounded history requests via `FetchHandler`:**
   - Register a `FetchHandler` on the audio track in `@moq/publish` and `rs/moq-audio` (for retained modes).
   - When a bounded history/backfill request arrives for a timestamp/group range covered by cold retained PCM (and not already present in the track cache), lazily encode only the requested span using an **isolated one-shot encoder instance** configured with the exact track codec config, proper Opus `preSkip`/warmup preroll (seeded from preceding retained PCM when available), and aligned group boundaries/timestamps, never touching the live encoder's state, timestamps, DTX state, or open group.
   - Respect MoQ's immutability rule (`AGENTS.md`): never re-encode or overwrite a group key already published onto the track; coalesce or deduplicate concurrent/duplicate backfill requests for the same span and return clean misses/skips for spans past `maxAge` or outside retained history.
   - Preserve discontinuity/pause boundaries recorded in the retained backlog so gaps across mute/pause still emit proper terminal/end markers rather than stretching across silence.
3. **Verification:**
   - Add deterministic tests in both `js/publish` and `rs/moq-audio` covering:
     - Outage (e.g. 10 s / 15 s) under `onDemand: "retain"` -> narrow live rejoin (100 ms `max`) -> assert the first post-rejoin live group carries `Prev::Unknown` (or exact last retained key, never `Prev::Group(<pre-outage key>)`) -> immediate bounded backfill request through a relay cache recovering the full outage audio with matching timestamps and zero duplicate/re-encoded live groups.
     - Pure-live rejoin with no history request confirming zero eager backfill encoding work.
     - History-first join, multiple/duplicate backfill requests, `maxAge` shorter vs longer than the outage, unlimited `maxAge` enforcing the 30 s and byte caps, mute/discontinuity boundaries inside retained PCM, and clean close/teardown with zero leaked tasks or memory.
   - Run `just js fast publish`, `just rs fast moq-audio`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15214](https://github.com/moq-dev/moq/issues/15214)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - introduces `0.23`'s public Rust `FetchHandler`
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - introduces `0.23`'s public JS `FetchHandler`
- [Extract sans-IO audio encoder state machine in js/publish](/quest/0.23.x/js-publish-audio-encoder-sansio.md) - sibling `0.23.x` `js/publish` audio encoder cleanup
- [Rewrite moq-watch and moq-publish headless player/publisher cores in native Rattle](/quest/0.24/rattle-media/watch-and-publish-core.md) - future native Rattle publish core should preserve lazy retained-PCM backfill
