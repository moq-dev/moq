# [S] Use checked and saturating timestamp arithmetic in moq-hls DASH MPD export

## Goal

Eliminate `u128 -> u64` timestamp wraparound and unchecked subtraction/addition/multiplication in `moq-hls`'s DASH MPD exporter so a hostile publisher sending coarse-timescale timestamps near `Timestamp::MAX` cannot panic overflow-checked builds or emit wrapped timelines in `0.22.x`.

Non-goals: keeping DASH MPD past `0.23` (already scheduled for removal in [Delete MPEG-DASH MPD export from moq-hls](/quest/0.23/delete-hls-dash.md)) or changing HLS playlist behavior.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`): ✅ patch in `0.22.0` with checked/saturating arithmetic so external `0.22.x` `moq-hls` users are protected until `0.23` removes DASH MPD export (rejected: dropping the fix because `0.23` deletes DASH).

Verified state on `main` (`ca356acb19`):
- `rs/moq-hls/src/export/rendition/read.rs:140` preserves publisher-declared track `scale` (e.g., `timescale = 1` tick/sec) with timestamps up to `Timestamp::MAX` ($2^{61} - 1$).
- `rs/moq-hls/src/export/rendition/snapshot.rs:479-491`: casts `span(row.media).as_millis() as u64` and `row.content.unwrap_or(row.end).as_millis() as u64`, then computes `Duration::from_millis(t + d - segments[0].0)`. If segment timestamps cross $\lfloor \text{u64::MAX} / 1000 \rfloor$ seconds, `t` wraps around `2^64` so `t + d < segments[0].0`, panicking in overflow-checked builds or wrapping silently in release builds.
- `rs/moq-hls/src/export/mpd.rs:141,273,288`: performs unchecked `t + d`, `3 * target`, and truncating `(u128::from(units) * 1_000_000_000 / timescale) as u64` inside `mpd::duration`.

Implementation:
- In `rs/moq-hls/src/export/rendition/snapshot.rs`:
  - Convert `span(row.media).as_millis()` and `row.content.unwrap_or(row.end).as_millis()` via `u64::try_from(...)` (returning a clean error / omitting out-of-range representations rather than silently truncating via `as u64`).
  - Compute `depth` with `t.saturating_add(d).saturating_sub(segments[0].0)`.
- In `rs/moq-hls/src/export/mpd.rs`:
  - Replace `t + d` with `t.saturating_add(d)` and `3 * target` with `target.saturating_mul(3)`.
  - Compute `duration(units, timescale)` using `secs = units / ts` and `subsec_nanos = (u128::from(units % ts) * 1_000_000_000 / u128::from(ts)) as u32` via `Duration::new(secs, subsec_nanos)` instead of truncating total nanoseconds to `u64`.

Verification:
- Unit tests in `rs/moq-hls/src/export/mpd.rs` and `rs/moq-hls/src/export/rendition/` covering:
  - Coarse-timescale timestamps exceeding `u64::MAX` ms fail/handle cleanly without wrapping or panicking.
  - Extreme `(t, d)` and `target` values near `u64::MAX` render valid MPD durations without overflow or underflow.
- Run `quest gate cargo test -p moq-hls`.

Public API: none. Wire: none.

## Related

- [Delete MPEG-DASH MPD export from moq-hls](/quest/0.23/delete-hls-dash.md) - removes DASH MPD export in `0.23`
