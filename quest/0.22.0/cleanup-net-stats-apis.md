# [S] Clean up unpublished moq-net and @moq/net stats, track-listing, and route wrappers

## Goal

Dead/superseded unpublished stats APIs (`Config::track_activity`, `Report::track_activity`, `TrackActivityEntry`, `Content::datagrams`) and duplicate unpublished track-listing / route wrappers (Rust `Tracks::poll_next_update` / `next_update`, JS `Broadcast.Tracks.nextUpdate()` / `TracksUpdate`, and JS `Connection.routes()`) are removed or made internal before the `0.22.x` patch release.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit):
- ✅ Delete `moq_net::stats::Config::track_activity`, `Report::track_activity`, `TrackActivityEntry` ([moq-dev/moq#12105](https://github.com/moq-dev/moq/pull/12105), superseded by `with_activity_windows` [moq-dev/moq#12144](https://github.com/moq-dev/moq/pull/12144) which `moq.pro` uses; zero callers in `moq` or `moq.pro`) and always-zero `Content::datagrams` + `Content::serialize_stale` ([moq-dev/moq#12135](https://github.com/moq-dev/moq/pull/12135)) (rejected: keeping dead/superseded stats fields).
- ✅ Hide JS `Broadcast.Tracks.nextUpdate()` / `TracksUpdate` ([moq-dev/moq#12326](https://github.com/moq-dev/moq/pull/12326)) on internal `hooks`, drop unused `fallow-ignore`d JS `Connection.routes()` ([moq-dev/moq#12284](https://github.com/moq-dev/moq/pull/12284)), and keep Rust track-inventory recovery ([moq-dev/moq#12164](https://github.com/moq-dev/moq/pull/12164)) internal (or opt-in at cursor creation) instead of shipping duplicate `Tracks::poll_next` vs `poll_next_update` (rejected: freezing duplicate public `next` vs `nextUpdate` methods in `0.22.x`).

Steps:
- In `rs/moq-net/src/stats.rs`: remove `Config::track_activity`, `Config::with_track_activity`, `Report::track_activity`, `TrackActivityEntry`, and all associated tracking state/tests; remove `Content::datagrams` and `Content::serialize_stale` (confirming `Traffic::stale` and `Traffic::dropped` serialize cleanly). Keep `Config::with_activity_windows` / `Registry::activity_windows` (`#12144`) and `Config::track_excluded_egress` (`#12106`/`#12131`/`#12141`) intact.
- In `rs/moq-net/src/model/listing.rs` (and lite relay callers): keep track-inventory loss/recovery working across relays via an internal `pub(crate)` method (or explicit cursor-creation option if external relay embedders need it) and remove the duplicate public `Tracks::poll_next_update` / `next_update` + `TracksEvent::Incomplete` split (file a `0.23` follow-up only if external callers genuinely need `TracksEvent::Incomplete` directly on `poll_next`).
- In `js/net/src/listing.ts` and `js/net/src/connection/pool.ts`: move `nextUpdate()` / `Incomplete` onto internal `hooks` (for `lite/publisher.ts` and `resume.ts`), remove public `Broadcast.Tracks.nextUpdate` and `Broadcast.TracksUpdate`, and delete unused `Connection.routes()` (keeping `Origin.{Consumer,Producer}.routes()`). Regenerate `js/net/api/index.api.md`.
- Verify `just api-diff --deny --changed=origin/release rust js` passes cleanly.

Public API: removes unpublished `moq_net::stats::{TrackActivityEntry, Config::track_activity, Config::with_track_activity, Report::track_activity, Content::datagrams}`, `moq_net::broadcast::{Tracks::next_update, Tracks::poll_next_update, TracksEvent::Incomplete}`, `@moq/net` `Broadcast.Tracks.nextUpdate`, `Broadcast.TracksUpdate`, and `Connection.routes`. Wire: none.
