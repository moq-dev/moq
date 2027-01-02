# [M] Fix watch ABR backoff, playback health, decoder dequeue, archive fallback, and RTT stats bugs

## Goal

Fix the verified runtime regressions introduced across [#15185](https://github.com/moq-dev/moq/pull/15185), [#15191](https://github.com/moq-dev/moq/pull/15191), [#15209](https://github.com/moq-dev/moq/pull/15209), and [#15245](https://github.com/moq-dev/moq/pull/15245): ABR `BACKOFF_RESET` wiping active-retry and `< BACKOFF_STABLE` entries in both Rust and JS, JS viewport resize / failed-candidate backoff bypasses, Rust `opening.candidates.first()` mis-charging, `PlaybackHealth` accepting two 2.5–4.9 s stalls, `#waitForDequeue` stalling on stale queues, `Rewind` parking forever on unfinished all-skipped archives, and non-finite `smoothedRtt` wiping out `transportStats()` alongside idle `RttWindow` expiry and QMux TCP RTT sampling.

Non-goals: changing public `@moq/watch`, `@moq/net`, `moq-watch`, `kuic`, or `qmux` APIs or wire formats; migrating `@moq/watch` selection into Rattle here (tracked in [watch-and-publish-core.md](/quest/0.24/rattle-media/watch-and-publish-core.md)).

## Plan

Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ group these verified watch, playout, and transport-stats bugs into one focused `[M]` `0.22.0` quest with deterministic negative-control tests for each fix.

### Verified bugs to fix

1. **ABR backoff state-machine bugs in JS and Rust ([#15191](https://github.com/moq-dev/moq/pull/15191)):**
   - **Both JS (`js/watch/src/video/source.ts:84-154`) and Rust (`rs/moq-watch/src/select.rs:74-165`):** `promoted()` leaves `headroom`/`headroom_since` intact, and `observeHeadroom`/`observe_headroom` + `permits` call `entries.delete(id)`/`entries.remove(name)` unconditionally once `now - headroom_since >= cooldown + BACKOFF_RESET`. That both (a) wipes `failures` back to 0 while a slow/stalled retry is still opening past `BACKOFF_RESET`, and (b) deletes `promoted` while `< BACKOFF_STABLE` (disabling rapid-downswitch charging). Clear `headroom` on `promoted()`, do not expire/reset an entry while that rendition is actively opening or promoted `< BACKOFF_STABLE`, and on reset zero only `failures`/`headroom` without discarding `promoted`.
   - **JS only (`js/watch/src/video/source.ts:477-568`):** `targetKey = JSON.stringify(target)` includes `<moq-watch>`'s `ResizeObserver` `{ width, height }`, and `sameContext && Object.hasOwn(candidates, old)` gates BOTH abort-charging and `this.#backoff.permits(chosen, ...)`. Any 1 px viewport resize or decode failure of an intermediate pending candidate drops into the `else` branch, bypassing all ABR backoff and unmarking `#running`. Decouple abort-charging (`sameContext && Object.hasOwn(candidates, old)`) from upgrade-gating (`steering && chosenPrice > runningPrice && !this.#backoff.permits(...)`), and only treat an explicit pin (`target.name`/`target.bitrate`) or an orientation/cap-forced switch (matching Rust's `turned_away`) as resetting backoff context.
   - **Rust only (`rs/moq-watch/src/media.rs:975-1007`):** `opening.candidates.lock().unwrap().first()` never tracks which candidate `open()` actually moved on to after rejecting an earlier candidate, so aborting a multi-candidate upgrade can charge `1080p` when `open()` was actually stuck on `720p`. Track the active opening candidate explicitly.
2. **PlaybackHealth stall recovery & video decoder dequeue wakeup ([#15185](https://github.com/moq-dev/moq/pull/15185)):**
   - **`js/watch/src/flow.ts:25-50`:** On frame 2 (`#observed === undefined`), `Math.max(this.#declared, this.#observed ?? step)` adopts an arbitrary 2.5–4.9 s stall as `interval` even at `framerate: 30`, so 3 frames at `(0 s, 2.5 s, 5.0 s)` or `(0 s, 4.9 s, 9.8 s)` return `true` and re-arm a broken decoder. Also on reset (`:46`), `#observed` is left holding the stalled step. Cap initial/observed `interval` appropriately against `#declared` (requiring continuous frames rather than two multi-second stalls) and clear `#observed` on reset.
   - **`js/watch/src/video/decoder.ts:1441-1452`:** When `decodeQueueSize >= MAX_DECODED` (`#parked === 0`) and `#queue` fills before `#trailing()` becomes true, `#waitForDequeue(effect.abort)` has no wakeup when the playhead advances past `head + maxDelay`. Wake `#waitForDequeue` on a playhead/staleness deadline so a stalled/deep-DPB codec cannot strand the read loop indefinitely.
   - **`js/publish/src/video/capture.ts:304-308`:** Close `frame` if `new VideoFrame(frame, { timestamp })` throws (matching `encoder.ts:826`).
3. **Unfinished all-skipped archive fallback ([#15245](https://github.com/moq-dev/moq/pull/15245)):**
   - **`js/watch/src/archive.ts:44-49, 365-370`:** Because an all-skipped catalog leaves `broadcast.out.catalog` defined (empty object) while `broadcast.out.status === "unsupported"`, `read()` returns the empty object instead of `null`, parking `Rewind` on `"archive"` indefinitely when the archive is still open (not finished). Treat `status === "unsupported"` cleanly in `archive.ts` without breaking seeks into earlier readable history of an archive whose latest catalog became unsupported.
4. **Non-finite `smoothedRtt` guard, stub side-effect, and `RttWindow` staleness ([#15209](https://github.com/moq-dev/moq/pull/15209)):**
   - **`js/net/src/connection/stats.ts:169-206`:** Guard `stats.smoothedRtt` with `Number.isFinite(stats.smoothedRtt) && stats.smoothedRtt >= 0` before calling `Duration.millis(...)` in both `statsOf()` and `transportStats()` so a browser returning `NaN`/`Infinity`/negative `smoothedRtt` does not throw and wipe out the entire `transportStats()` snapshot to `{}`. In `inspect()`, detect Safari stub transports before recording into the `windows` `WeakMap`.
   - **`rs/kuic/src/connection/rtt_window.rs:28-30` & `rs/qmux/src/session.rs:68-82`:** Keep `pub fn RttWindow::min_rtt(&self)` unchanged (since `RttWindow` is publicly re-exported via `rs/kuic/src/lib.rs:39` and `connection/mod.rs:61`), add a `pub(crate)` time-aware helper (`min_rtt_at(&self, now: Instant)` or `expire(&mut self, now: Instant)`) used by `kuic`'s connection stats path so buckets older than 60 s expire on idle paths rather than sticking indefinitely, and drive `rs/qmux` TCP `socket_rtt` observation from the QMux driver/poll tick rather than only lazily inside `metrics()`/`min_rtt()` getters.

### Verification

- Add deterministic regression tests (each failing without its fix) for:
  - `BACKOFF_RESET` during stalled retry and `< BACKOFF_STABLE` promotion (both Rust and JS), JS 1 px viewport resize and failed intermediate candidate under backoff, and Rust multi-candidate opening abort attribution.
  - `PlaybackHealth(30)` rejecting `(0 s, 2.5 s, 5.0 s)` and `(0 s, 4.9 s, 9.8 s)` stalls and clearing `#observed` on reset; video decoder waking `#waitForDequeue` when playhead makes queue trailing under saturated `decodeQueueSize`.
  - Unfinished all-skipped archive falling back to `"live"` in `js/watch/src/archive.test.ts`.
  - `NaN`/`Infinity`/`-1` `smoothedRtt` preserving `estimatedSendRate`/`creditStalls` in `js/net/src/connection/stats.test.ts`; idle >60 s expiry in `rs/kuic` `RttWindow`; QMux driver sampling `socket_rtt` before `metrics()` is called.
- Run `just js fast net`, `just js fast watch`, `just js fast publish`, `just rs fast kuic`, `just rs fast qmux`, `just rs fast moq-watch`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Apply connection bandwidth changes arriving during a viewport turn in moq-watch](/quest/0.22.0/watch-bandwidth-change-during-turn.md) - sibling `moq-watch` ABR quest
- [#15185](https://github.com/moq-dev/moq/pull/15185), [#15191](https://github.com/moq-dev/moq/pull/15191), [#15209](https://github.com/moq-dev/moq/pull/15209), [#15245](https://github.com/moq-dev/moq/pull/15245) - source PRs audited
