# [S] Isolate cut-short rendition failures per half in moq-watch

## Goal

Isolate a cut-short audio or video rendition failure in `moq-watch` to its own half so the healthy half keeps playing, report the failed half via `Event::Failure`, and repick from the next catalog snapshot (without retrying the same failed rendition forever) while only taking the broadcast offline when all playable halves fail or end.

Non-goals: immediate automatic fallback to another enabled rendition on the same catalog snapshot (which can violate rendition/translation policy), changing Rust public types or method signatures, or altering wire formats.

## Plan

Imported 2026-12-28 from [#14902](https://github.com/moq-dev/moq/issues/14902).

Decided 2026-12-28 (maintainer, `/quest-import` of [#14902](https://github.com/moq-dev/moq/issues/14902)): ✅ isolate a cut-short rendition failure to its own half, keep the healthy half playing, report the failure via `Event::Failure`, and repick on the next catalog snapshot (rejected: immediate fallback to another enabled rendition on the current snapshot; keeping broadcast-level failure that kills both halves and ignores later catalog updates).

### Verified locations

- `rs/moq-watch/src/media.rs:146-185`: `play_broadcast` catches `play_tracks` errors, emits `Event::Failure` + `Event::Offline { finished: false }`, and drains `catalog.next()` while discarding every later snapshot.
- `rs/moq-watch/src/media.rs:265-273`: `playback.done(&video, &audio)` loop exit condition.
- `rs/moq-watch/src/media.rs:302-360`: `tasks.poll_next(waiter)` and `let (finished, tail) = result?;` (`:308`), which propagates any current child's error out of `play_tracks`, tearing down both halves.
- `rs/moq-watch/src/media.rs:366-374, 434-442, 840-845, 935-938, 1392-1397`: open-failure `rejected` collection and `unplayable()` escalation to fatal `crate::Error::Unplayable`.
- `rs/moq-watch/src/media.rs:515-528`: pause/mute control handling (`set_enabled`).
- `rs/moq-watch/src/media.rs:640-771`: `catalogs.next()` handling, `Outcome::received`, `playback.received(snapshot)`, and per-half `Event::Failure` emission (`:756-771`) once `playback.played` is true.
- `rs/moq-watch/src/media.rs:845-960, 1320-1370`: candidate filtering (`available`, audio candidate list) and `Outcome` / `Failure` / `played_out`.
- `rs/moq-watch/src/playback.rs:475-645`: `Playback`, `Half`, `Read`, `finished: HashSet<Track>`, `Playback::ended`, `Playback::wants`, and `Playback::done`.
- `rs/moq-watch/src/player.rs:325-360, 560-585`: `Event::Online`, `Event::Offline`, `Event::Failure`, `Player::status()`, `Player::broadcast_finished()`, and `Player::failure()`.
- `rs/moq-watch/src/player/test.rs:1110-1161`: `a_failure_lasts_until_another_publisher_plays` and `a_half_that_never_opens_is_a_failure`.

### Settled state transitions & implementation steps

1. **Isolate cut-short child errors to their half (`rs/moq-watch/src/media.rs:302-360`)**:
   - Keep `Unplayable` errors fatal only when nothing has ever played on this identity (empty/unsupported initial catalog) or when opening the local speaker fails.
   - When a current video or audio child task returns `Err(err)`, handle it inline instead of propagating `result?`:
     - For audio, still clear `resume = None`, wake `self.video`, and send `Event::Wake` so the dropped track stops anchoring the clock.
     - Capture the failed rendition's catalog name and resolved `Track` before calling `playback.ended(&mut half, task, false)` (passing `finished = false` to preserve the distinction between an unfinished track and a clean track end).
     - Record the failure on that half's `Outcome` (with rendition name and formatted error reason, e.g. `format!("{kind} `{name}`: {err:#}")`) so the per-half failure emission at `rs/moq-watch/src/media.rs:756-771` emits `Event::Failure(Some(...))` while the healthy half continues playing (`Player::status()` stays `Status::Online(_)`).
     - Suppress immediate fallback **only** when the half had already read the newest snapshot: keep `half.read` at the snapshot number it actually read, converting `Read::Narrowed(read)` to `Read::Full(read)` instead of letting `Read::ended()` reset it to `Read::Unread` and without advancing it to `self.snapshots`. If no newer snapshot arrived (`read == self.snapshots`), `half.read.covers(self.snapshots)` stays `true` so the half waits for the next catalog snapshot rather than falling back immediately. If a newer replacement snapshot `N+1` already arrived while the doomed track was playing (`read < self.snapshots`, the normal retirement order documented in `rs/moq-watch/src/playback.rs`), `half.read.covers(self.snapshots)` is `false` so `Playback::wants(&half)` lets the half pick from `N+1` right away.
     - Keep replaced (non-current) task errors debug-logged and ignored as today.
2. **Prevent retrying the same failed rendition forever and keep post-play reopens non-fatal (`rs/moq-watch/src/playback.rs`, `rs/moq-watch/src/media.rs:366-374, 434-442, 1392-1397`)**:
   - Track cut-short `Track` identities in a per-identity failed set on `Playback` (distinct from `finished: HashSet<Track>`, so `played_out` and clean-end ladder-retraction checks never misclassify a cut-short track as cleanly finished).
   - Exclude failed tracks from video (`available(...)`) and audio candidate selection when a newer catalog snapshot advances `snapshots` and unblocks `playback.wants(&half)`. Because track identities are immutable (`AGENTS.md`), a cut-short track cannot heal under the same identity; recovery occurs when a later catalog snapshot enables or points to a healthy rendition/track.
   - Once `playback.played` is true, a failed reopen on either half (`rs/moq-watch/src/media.rs:366-374, 434-442`) must never push into `rejected` or reach `unplayable()` (which would return `Err(crate::Error::Unplayable)` and permanently put the player in `Status::Failed`, preventing recovery on a later snapshot or restarted publisher). When `opened.ready.is_none()` after `playback.played`:
     - If `!complete && half.starved()` and `Failure::of(&opened.rejected)` is `Some(f)`, record `Some(f)` on that half's `Outcome::failure`.
     - If `!complete && half.starved()` and `Failure::of(&opened.rejected)` is `None` (every refusal was `Refusal::Skipped`, such as an unsupported codec or container) while the other half is also idle (`!other.busy()`) and `!opened.rejected.is_empty()`, record all refusal reasons (`Skipped` included) on `Outcome::failure` so the player does not sit `Online` with a blank screen and `failure() == None` forever; while the other half is busy, keep `Skipped` refusals silent as `a_fallback_or_an_unplayable_rendition_is_no_failure` requires.
     - Never overwrite an existing `Some` `Outcome::failure` with `None` when a reopen produces no `Failure` (for example, a later snapshot that only lists skipped renditions after a cut-short track).
   - Do not clear a cut-short `Outcome::failure` in `Outcome::received` when the failed rendition leaves the catalog (preserve the existing `self.finished` guard so only clean-end ladder retraction clears a post-finish open failure). Clear the half's `Outcome` only when `playback.started` starts a new healthy rendition on that half, which causes `rs/moq-watch/src/media.rs:756-771` to emit `Event::Failure(None)` (or retain only the other half's failure).
3. **Go offline only when all playable halves fail or end (`rs/moq-watch/src/media.rs:146-185, 265-273, 515-528`)**:
   - Leave the catalog-ended exit (`playback.done(&video, &audio)` at `rs/moq-watch/src/media.rs:265-273`, which ignores disabled halves once `playback.catalog_ended` is true) unchanged: once the catalog ends and `!video.busy() && !audio.busy() && playback.pending(&video, &audio).is_none()`, drain `tails` and exit `play_tracks` so `play_broadcast` emits `Event::Offline { finished: true }` (`broadcast_finished() == true`), leaving any unrecovered `Event::Failure(Some(...))` intact (preserving `a_half_that_never_opens_is_a_failure` and ensuring muted/paused viewers still observe broadcast end).
   - Apply the disabled-half exception **only** to the open-catalog (`!playback.catalog_ended`) `Offline { finished: false }` transition: while the catalog is still open, keep `Player::status()` in `Status::Online(_)` if any half is busy, has an unread snapshot pending, or is disabled by user controls (paused or muted) while the latest snapshot still has an eligible non-failed/non-finished rendition for that half.
   - While `!playback.catalog_ended`, once `playback.played` is true, neither half is busy or pending (`!video.busy() && !audio.busy() && playback.pending(&video, &audio).is_none()`), no disabled half still has an eligible playable rendition in the latest snapshot, and at least one half has an unrecovered failure: emit `Event::Failure(Some(...))` followed by `Event::Offline { finished: false }` (`status() == Status::Offline`, `!broadcast_finished()`, `failure().is_some()`), record `offline = true`, and continue following `catalogs.next()` inside `play_tracks`.
   - Whenever **any** half starts playing (`playback.started(...)`, whether triggered by a new catalog snapshot, unpause/unmute, or a pending broadcast landing) while `offline` is true: clear `offline = false` and emit `Event::Online(Arc::new(source.clone()))` (which keeps `identity_generation` stable for the same identity) plus the latest `Event::Catalog` if present, before emitting `Event::Rendition` and clearing `Event::Failure(None)` once healthy. If the catalog ends without recovery, `playback.done` exits `play_tracks` and emits `Event::Offline { finished: true }` while keeping `failure().is_some()`.
4. **Tests**:
   - Update `a_failure_lasts_until_another_publisher_plays` (`rs/moq-watch/src/player/test.rs:1110-1143`) for the settled semantics (single-half cut-short still goes `Offline { finished: false }` with `failure().is_some()`, transitions to `broadcast_finished() == true` on `catalog.finish()` while retaining `failure()`, and clears on a new publisher playing), and keep `a_half_that_never_opens_is_a_failure` (`:1145-1161`) green.
   - Add regression tests in `rs/moq-watch/src/player/test.rs` (and `Playback` unit tests in `rs/moq-watch/src/playback/tests.rs` as needed) covering:
     - Cut-short selected audio (`secondary`) while video keeps playing: `status()` remains `Online(_)`, `stats().audio` becomes `None`, `stats().video` stays `Some`, video pictures continue arriving, `failure()` reports the cut-short audio rendition, and another enabled audio rendition (`primary`) is not immediately picked before a new catalog snapshot.
     - Subsequent catalog update disabling `secondary` and enabling `primary` recovers audio (`stats().audio` becomes `Some`, `failure()` clears to `None`) without interrupting video.
     - Replacement-snapshot-before-cut-short order: audio plays `secondary` from snapshot `N`, publisher sends snapshot `N+1` retiring `secondary` and enabling `primary`, then drops `secondary` unfinished; audio picks `primary` from unread snapshot `N+1` without waiting for `N+2`.
     - Failed reopen after a cut-short track stays `Offline` (never fatal `Status::Failed(Error::Unplayable)`): on a video-only broadcast where `video` is cut short, a later snapshot adding a failing `video-2` leaves the player `Offline` with `failure().is_some()` so a new publisher identity still recovers playback.
     - Unsupported replacement after playback: on a video-only broadcast where `video` finishes cleanly and a later snapshot replaces it with an unsupported codec (`Refusal::Skipped`), the player goes `Offline { finished: false }` with `failure().is_some()` naming the refusal (not a blank `Online` window with `failure() == None`, and not fatal `Status::Failed`), and still recovers on a subsequent playable snapshot or new publisher.
     - Pause/resume after one half failed: audio is cut short while video plays, user pauses (`set_paused(true)`), `status()` stays `Online(_)` and `catalog()` remains set, then user unpauses (`set_paused(false)`) and video resumes with `status() == Online(_)`.
     - Muted viewer sees broadcast end: video plays with audio muted, both tracks and `catalog.finish()` finish, and `status()` becomes `Offline` with `broadcast_finished() == true`.
     - Recovery back to `Online` whenever a half starts playing after going `Offline { finished: false }` (via a new catalog snapshot or unmuting a previously muted healthy half).
     - Repeated catalog snapshots still listing only the failed rendition do not retry it forever and keep `failure().is_some()`.
     - Symmetric cut-short video while audio continues, plus catalog recovery for video.
     - Both halves cut short (sequentially or simultaneously): transitions to `Offline { finished: false }` with combined failure, recovers back to `Online` on a healthy catalog snapshot, or reaches `broadcast_finished() == true` with `failure().is_some()` on `catalog.finish()`.
     - Replaced-rendition cut-short race: dropping an already-replaced rendition's track does not set `failure()` or disturb the replacement.

### Verification

- `just rs test -p moq-watch`
- `just ci`

Public API: behavioral change to `Player::status()`/`Player::failure()` transitions (no Rust type/signature break). Wire: none.

## Closes

- [#14902](https://github.com/moq-dev/moq/issues/14902)
