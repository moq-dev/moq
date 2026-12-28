# [M] Verify and fix live delayed audio rendition switching across watch and HLS

## Goal

Prove via deterministic virtual-clock tests, and apply narrowly scoped fixes for any defects exposed, that live switching between a 0 s-delay primary audio rendition and a 3-5 s-delay secondary audio rendition (`AudioConfig.delay`) works cleanly in both directions across `@moq/watch`, `rs/moq-watch`, and `rs/moq-hls`:

- Switching into the delayed secondary audio rendition raises playout delay smoothly without dropping valid delayed audio frames as late.
- Switching back to the 0 s-delay primary rendition recovers playout delay downward using the existing easing machinery.
- Viewers who stay on the primary audio rendition incur zero latency penalty.
- In `moq-hls`, each audio rendition derives its playlist `EXT-X-MEDIA-SEQUENCE` and segment availability from its own timeline without emitting spurious `EXT-X-GAP` floods, 404s, or stalls when switching between primary and delayed audio renditions.

Non-goals: public API or wire changes (`phase = "additive"`, `0.22.0` patch-safe), changing `AudioConfig.delay`'s catalog semantics, or altering HLS segment numbering `RULES` unless a failing test proves a concrete defect.

## Plan

Imported 2026-12-27 from [#14621](https://github.com/moq-dev/moq/issues/14621).

Decided 2026-12-27 (triage, `/quest-import` of [#14621](https://github.com/moq-dev/moq/issues/14621)): ✅ plan `[M]` in `0.22.0` as test-first deterministic verification across `@moq/watch`, `rs/moq-watch`, and `rs/moq-hls`, fixing only concrete defects exposed by failing tests with zero API or wire changes (rejected: closing as lacking a reproducer; speculatively changing `AudioConfig.delay` semantics or HLS grid rules upfront).

Verified locations on `origin/main`:

- `rs/hang/src/catalog/audio/mod.rs:202-222` and `js/hang/src/catalog/audio.ts:104-118`: `AudioConfig.delay` definition (`delay` is held on top of `jitter`, never subtracted across renditions).
- `rs/moq-mux/src/container/consumer.rs:604` and `js/hang/src/container/consumer.ts:15`: `DELAY_MAX = 10 s` cap on playout delay.
- `js/watch/src/sync.ts:775-812`: `Sync.#runDelay` folding per-track `parts.network`, `parts.extra` (including `AudioConfig.delay` via `js/watch/src/audio/latency.ts:38`), and inter-track `offset`; `js/watch/src/audio/decoder.ts:328,474-505,833-850` reading `source.out.config.delay` and updating the subscription/ring budget.
- `rs/moq-watch/src/media.rs:504-506,686,1390`: `demand.hold(&self.config, config.delay)` applying catalog `delay` on open and catalog updates.
- `rs/moq-hls/src/export/`:
  - `rendition/config.rs:66` (`normalize_audio` clears `config.delay` so live delay updates do not rebuild init segments)
  - `config.rs:43` (`Config::default()` `window: 16 s`)
  - `grid.rs:1-36` (shared `sync.interval` segment grid)
  - `segments.rs:1-18` (per-rendition segment window and `EXT-X-MEDIA-SEQUENCE`)

### Test-first verification & targeted fixes

1. **`@moq/watch` virtual-clock suite (`js/watch/src/`)**:
   - Add deterministic mocked-clock tests covering a broadcast with live video (0 s delay), primary audio (0 s delay), and secondary audio (`AudioConfig.delay = 3-5 s`, publishing groups stamped on the source broadcast clock 3-5 s behind the live video edge):
     - Primary-only playback stays at normal live latency (unaffected by the secondary rendition's `delay` in the catalog).
     - Live switch `primary (0 s) -> secondary (4 s)`: verify `Sync` raises playout delay promptly, the audio subscription live-join reaches back far enough to fetch the delayed groups without dropping them as late, and audio/video remain aligned after handoff.
     - Live switch `secondary (4 s) -> primary (0 s)`: verify playout delay eases back down via the existing easing behavior without dropping primary audio or wedging sync.
     - Edge cases: secondary audio arriving slightly earlier/later than declared `delay`, late catalog update raising `delay`, missing/delayed group during switch, and secondary producer ending/failing mid-switch.
   - Fix any concrete bug exposed in `Sync`, `audio/decoder.ts`, or `audio/latency.ts` (for example, live-join `maxDelay` not covering the newly selected rendition's `delay` during the switch window, or stale offset/extra state lingering after switch-back).
2. **`rs/moq-watch` virtual-clock suite (`rs/moq-watch/src/`)**:
   - Add deterministic simulated-clock tests mirroring the same `0 s <-> 4 s` audio rendition switches (primary-only baseline latency, switch-in to delayed secondary, switch-back to primary, catalog `delay` growth while playing, and producer failure).
   - Verify `demand.hold`, subscription live-join reach-back, presentation clock adjustment, and audio/video sync behave identically to `@moq/watch`, fixing only failures proven by the tests.
3. **`rs/moq-hls` export suite (`rs/moq-hls/src/export/`)**:
   - Add deterministic tests exporting a broadcast with live video (0 s delay), primary audio (0 s delay), and secondary audio (3-5 s behind the live edge on the same broadcast clock):
     - Assert primary audio and video playlists stay at the live edge with normal `EXT-X-MEDIA-SEQUENCE` progression and no latency penalty from the delayed secondary rendition.
     - Assert the secondary audio rendition's media playlist derives its `EXT-X-MEDIA-SEQUENCE`, parts, and segment availability from its own received groups without emitting spurious `EXT-X-GAP`s for the 3-5 s lag behind video or advertising unavailable segment URIs (404s).
     - Assert switching a simulated HLS player from primary audio playlist to secondary audio playlist and back finds overlapping timestamps within the default 16 s `Config::window` with every listed segment/part fetchable (`200 OK`), including under pause/resume and delayed-producer stalls.
   - Fix any concrete gap exposed in `rs/moq-hls/src/export/` without altering segment numbering for normal non-delayed renditions.
4. **Validation**:
   - Run targeted JS tests (`just js fast watch`), Rust tests (`just rs fast moq-watch` and `just rs fast moq-hls`), and `just check`.

Public API: none. Wire: none.

## Closes

- [#14621](https://github.com/moq-dev/moq/issues/14621)

## Related

- [Bounded automatic playback delay in @moq/watch](/quest/0.23/js-watch-bounded-auto-delay.md) - `0.23` bounded auto-delay object form on `@moq/watch` `Sync`
