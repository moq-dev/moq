# [S] Bound live HLS playlist window by each track's max age

## Goal

Shorten each rendition's effective live playlist window when the configured `--window` exceeds what the track's `max_age` can serve, so every listed segment stays fetchable instead of answering 404. Recording cursors (`retained` queue) and tracks with `max_age == None` (archives) stay on the configured window.

Non-goals: publisher cache retention (owned by [moq-dev/moq#13166](https://github.com/moq-dev/moq/pull/13166)); refusing `--window` values longer than a track's `max_age`; wire or public API changes.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` triage): ✅ shorten the effective live playlist window per track starting from `max_age - target_duration` (keeping the recording `retained` queue and `None`/archive tracks on the configured window), warn once when shortening applies or `max_age` is too short for a normal live playlist, and list the minimum row rather than failing the rendition (rejected: refusing `--window` exceeding `max_age` or failing short-`max_age` renditions; closing `#13167`).

Why:

- `rs/moq-hls/src/export/rendition.rs:4144` already resolves `track.info()` (including `info.max_age`) when `WatchMedia` binds the track, but `Rendition::push_all` (`rs/moq-hls/src/export/rendition.rs:1394-1402`) and `Rendition::inherited` (`rs/moq-hls/src/export/rendition.rs:1285-1338`) always trim against `self.fanout.window()` (`Config::window`, default 16 s at `rs/moq-hls/src/export/mod.rs:163-191`).
- Simply using `min(window, max_age)` is insufficient: `segments::evicts` (`rs/moq-hls/src/export/segments.rs:149-151`) keeps the oldest row while `rest < window`, and a segment is only listed after the next segment begins, so the oldest listed row can trail the live edge by nearly `window + 2 * segment_length`. Short audio groups at the start of a listed segment would still expire past `max_age` while listed and answer 404.
- `State::push` (`rs/moq-hls/src/export/segments.rs:397-443`) currently uses one `window` argument for both the live playlist queue (`self.rows`, lines 415-428) and the recording cursor buffer (`self.retained`, lines 432-441). Recording cursors must keep the configured window so shortening a live playlist does not drop media from a recorder.

Implementation steps:

1. Compute each rendition's effective live playlist window once `WatchMedia` (`Step::Track`, `rs/moq-hls/src/export/rendition.rs:4144`) resolves `info.max_age`:
   - When `info.max_age` is `None` (archive), keep the configured `self.fanout.window()`.
   - When `info.max_age` is `Some(max_age)`, start from `max_age.saturating_sub(Duration::from_secs(self.target_duration()))` (where `target_duration` is `2 * segment_length` rounded up at `rs/moq-hls/src/export/rendition.rs:473-476`), clamped to at most `self.fanout.window()`. Verify with the paused-clock fetch tests below whether fetch latency or segment alignment requires additional slack beyond `target_duration` while ensuring the default 2 s segment playlist (`--window 16s`, 30 s `max_age`, 4 s `target_duration`) remains completely unchanged.
   - Log a single `tracing::warn!` per rendition when shortening applies or when `max_age` is too short for a normal live playlist (e.g. effective window is zero or below one segment). Never fail the rendition: `segments::evicts` (`len >= 2 && rest >= window`) naturally keeps the minimum single row when the effective window reaches `Duration::ZERO`.
2. Split the playlist window from the recording window in `segments::Producer::push_all` and `State::push` (`rs/moq-hls/src/export/segments.rs:397-443,484-497`) so `self.rows` trims to the effective live window while `self.retained` continues trimming to the configured `self.fanout.window()`.
3. Apply the effective live window in `Rendition::inherited` (`rs/moq-hls/src/export/rendition.rs:1285-1338`) so retired predecessors' rows do not stay listed past the track's `max_age`.
4. Align DASH `MPD@timeShiftBufferDepth` in `Broadcaster::manifest_with_sources` (`rs/moq-hls/src/export/mod.rs:738-750`, rendered in `rs/moq-hls/src/export/mpd.rs:75,278`) so dynamic manifests report the effective window (minimum across listed dynamic representations) instead of advertising an unshortened `self.renditions.window()`.
5. Add paused-clock tests (`#[tokio::test(start_paused = true)]`, alongside `a_span_refuses_a_group_past_max_age_as_a_fetch_does` at `rs/moq-hls/src/export/rendition.rs:5552-5613`) that fetch every listed segment just before the next segment is listed, covering:
   - Video GOPs (e.g. 2 s GOPs with 30 s `max_age` and 50 s `--window`).
   - Short audio groups (e.g. 20 ms groups in 1 s segments) where the oldest group sits at the start of the oldest listed segment.
   - Differing `max_age` per track on the same broadcast (each rendition uses its own effective window).
   - `max_age == None` (archive stays on the configured window).
   - Very short `max_age` (warns once and lists the minimum row without failing the rendition).
   - Inherited rendition rows across a reconfigure handoff.
   - Unchanged default 2 s segment playlist (`--window 16s`, 30 s `max_age`), and recording `retained` queue kept on the configured window.

Public API: none. Wire: none.

## Closes

- [#13167](https://github.com/moq-dev/moq/issues/13167)

## Related

- [moq-dev/moq#13166](https://github.com/moq-dev/moq/pull/13166) - publisher cache retention so imported media stays cached for its `--max-age`
