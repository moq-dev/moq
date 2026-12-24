# [S] Keep removed live HLS segments servable for a grace period

## Goal

A live segment removed from a media playlist remains servable for at least its duration plus the longest playlist that listed it (RFC 8216 section 6.2.2), bounded by what the upstream track or cache actually retains (and respecting `Expiry` / `max_age` so listed segments never promise unavailable media), without listing removed segments back into the playlist and with bounded memory per `AGENTS.md`.

Non-goals: raising `hang::container::MAX_AGE`, tightening `Expiry::passes` in a way that shrinks default playlists (`window = 16s`, `max_age = 30s`), changing recording (`segments::Consumer`) retention semantics, or changing public APIs or wire formats.

## Plan

### Root cause

- In `rs/moq-hls/src/export/segments.rs`, `State::push` (lines 439-490) pops oldest rows from `rows` once `evicts(window, rows.len(), rest)` or `Expiry::passes` triggers, pushing non-gap rows into `retained` (lines 470-474), which is trimmed to `window` by `evicts(window, media_count, rest)` (lines 479-488). On a continuous live stream without gaps or expiry shortening, `retained` stays empty and each evicted `Row` is discarded immediately.
- Every HTTP segment lookup (`Producer::row` at lines 688-695, `Producer::segment_number_at` at lines 745-752, `State::holds` at lines 429-437, and `State::opened` at lines 400-409) searches only `state.rows`. Once a segment leaves `rows`, `Rendition::parts_with_sources` / `fetch_own` (`rs/moq-hls/src/export/rendition.rs:2428-2510`) returns `None`, and `rs/moq-hls/src/server/routes.rs` (`whole`/`ranged`, lines 375-465) immediately answers `404 segment not available` (`SEGMENT_MISSING`), even when the upstream track or relay cache still holds its groups.
- On a rendition reconfigure, `Rendition::inherited` (`rs/moq-hls/src/export/rendition.rs:1346-1420`) releases a closed predecessor from `lineage` as soon as its rows slide out of the playlist window, dropping its recently unlisted segments (and its `init.{hash}.mp4`) immediately.

### Design

1. **Dedicated monotonic-clock grace queue in `segments::State` (`rs/moq-hls/src/export/segments.rs`)**:
   - Add a separate `grace: VecDeque<Grace>` (storing each evicted non-gap `Row` with its monotonic expiry deadline `until: kio::clock::Instant`) distinct from `retained`, so `segments::Consumer` recording cursors and `Cursor::open` keep their existing `window`-bounded behavior untouched.
   - Pass `now: kio::clock::Instant` (read once per `Producer::push_all` call via `kio::clock::now()`, and per lookup) into `State` so `State` stays pure and deterministic for `segments/model.rs`.
   - When `State::push` pops a non-gap `Row` from `rows`, compute `listed_span` as the duration of the longest playlist that listed it before this eviction (from `row.pts` to the previous newest segment's `end`, before any rows from the current burst advance past it) and set `until = now + row.duration + listed_span` (RFC 8216 section 6.2.2). Because `now` is monotonic wall time rather than media time (`newest.end`), a post-pause `push_all` burst of many gap rows does not advance past pre-pause segments' grace horizons before the write lock drops, and segments expire on time even if the stream pauses with no further pushes.
   - Evict from the front of `grace` when `now > entry.until` or `grace.len() > MAX_SEGMENTS` (bounding memory per `AGENTS.md` to at most `MAX_SEGMENTS` (256) unlisted rows alongside `rows`), and also enforce `now <= entry.until` on lookup so expired entries are never served during a pause between pushes. When `expiry` is `Some`, let upstream fetch misses answer `None` (`404 SEGMENT_MISSING`) or prune only entries definitely past `expiry.max_age`, never pruning early enough to cause spurious 404s when upstream still retains the group.
   - Clear `grace` in `State::reset()` so timeline rewinds and publisher restarts never serve stale-run segments under reused segment numbers or timestamps.
   - Keep `State::window()` (playlist rendering) and `Producer::init_groups()` reading only `self.rows` so removed segments never reappear in playlists.

2. **Serve unlisted grace rows across `segments::Producer` and `Rendition::lineage`**:
   - Update `Producer::row`, `Producer::segment_number_at`, `State::holds`, and `State::opened` (which backs `cut_row`, `serves_open`, and `poll_open`) to search both `rows` and unexpired (`now <= entry.until`) `grace` entries.
   - Ensure `Rendition::poll_indexed` (`rs/moq-hls/src/export/rendition.rs:2468-2484`) and `Producer::poll_indexed` (`rs/moq-hls/src/export/segments.rs:781-797`) resolve immediately for unexpired segments in `grace` (both HLS sequence and DASH `$Time$` addressing).
   - In `Rendition::inherited` (`rs/moq-hls/src/export/rendition.rs:1346-1420`), keep a closed predecessor in `lineage` while any of its non-gap rows remain within the same monotonic grace horizon (and bounded by `MAX_SEGMENTS` total grace rows so reconfigure churn cannot stack unbounded predecessors), so a predecessor's recently unlisted segments and `init.{hash}.mp4` remain servable during the grace window.

3. **Keep `Expiry::passes` defaults intact and document `--max-age` sizing**:
   - Keep `Expiry::passes` (`rs/moq-hls/src/export/segments.rs:176-189`) unchanged so `the_default_window_is_unchanged` (`rs/moq-hls/src/export/tests/window.rs:129-148`) still lists the full default `16s` window on `max_age = 30s` without warnings (tightening `Expiry::passes` to reserve a full `duration + window` inside `30s` would shrink default 10 s GOP playlists from 2 segments to 1 and warn on every default stream). With `grace` in place, default settings keep removed segments servable for ~10-12.5 s after removal (eliminating the 0.5-4 s 404s in [#13721](https://github.com/moq-dev/moq/issues/13721)), while archives (`max_age: None`) and tracks with larger `--max-age` get the full RFC 8216 section 6.2.2 grace period.
   - Update `doc/bin/hls.md` (`Window & cache`) to document that removed live segments stay servable for their duration plus the playlist window while upstream retains them, and note how to size `--max-age` for full removal grace.

### Verification

- Extend `rs/moq-hls/src/export/segments/model.rs` (exhaustive `klaw` model, advancing simulated monotonic time alongside ops) to assert:
  - `window().segments` never includes evicted rows;
  - `row()`, `segment_number_at()`, and `holds()` resolve evicted non-gap rows while `now <= until` (including immediately after a `Pause` burst) and stop once `now > until`, past `MAX_SEGMENTS`, or after `clear()` / `Rewind`;
  - recording `Cursor` invariants (`retained`) remain unchanged.
- Add paused-clock tests in `rs/moq-hls/src/export/tests/window.rs` (and route-level coverage in `rs/moq-hls/src/server/routes.rs` tests) verifying:
  - requesting an oldest segment after it leaves the live playlist (HLS sequence and DASH `$Time$`) succeeds throughout `duration + playlist_window` in `kio` clock time on an archive (`max_age: None`) and while retained by `max_age` on a live track, then returns `404 segment not available` once `kio` clock advances past the grace horizon or upstream expires it (even if no new segment is pushed);
  - after a long publisher pause (for example, 40 s pause on a 16 s window with 2 s segments and an archive or 60 s `max_age`) whose gap burst evicts pre-pause segments in one `push_all`, those pre-pause segments remain servable for `duration + listed_span` in `kio` clock time;
  - removed segments never reappear in rendered playlists;
  - `the_default_window_is_unchanged` passes with zero warnings;
  - a reconfigured rendition serves its predecessor's recently unlisted segment and init during the grace window and releases the predecessor once past grace;
  - a timeline rewind or generation restart clears `grace` so old-run segments are not served.
- Run `just check` and `just ci`.

Public API: none. Wire: none.

## Closes

- [#13721](https://github.com/moq-dev/moq/issues/13721)

## Related

- [feat(hls): play a recording, or any range of it, as VOD](https://github.com/moq-dev/moq/pull/13609) - open PR touching `rs/moq-hls/src/export/segments.rs`, `rs/moq-hls/src/export/rendition.rs`, `rs/moq-hls/src/server/routes.rs`, and `doc/bin/hls.md` (orthogonal VOD work; no blocker)
