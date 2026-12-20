# [M] Delete MPEG-DASH MPD export from moq-hls

## Goal

Remove hand-written MPEG-DASH MPD generation (`manifest.mpd` route, `Resource::Manifest`, `Broadcaster::manifest()`, `rs/moq-hls/src/export/mpd.rs`, and DASH-only helpers/tests/docs) from `rs/moq-hls`, keeping `moq-hls` focused solely on HLS (live and archive VOD) over CMAF segments.

Non-goals: removing HLS multivariant/media playlists, CMAF segment generation, `moq-hls` import, or archive VOD support.

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` feature audit): ✅ delete DASH MPD export from `moq-hls` and keep HLS only (rejected: keeping DASH MPD export alongside HLS). Why: zero internal downstreams serve DASH (`moq.pro/rs/edge/src/hls.rs` serves HLS only), and CMAF HLS already covers Safari, Chrome (`hls.js`), iOS, and Android. Placed in `0.23` because removing `Resource::Manifest`, `Broadcaster::manifest()`, and `GET /{broadcast}/manifest.mpd` is a public API break on `moq-hls 0.22.0`.

Steps:
- Delete `rs/moq-hls/src/export/mpd.rs` and remove `mod mpd`, `Broadcaster::manifest()`, `Resource::Manifest`, and any DASH-only `Rendition::representation()` / time-addressed DASH helpers in `rs/moq-hls/src/export/`.
- Remove the `application/dash+xml` / `/manifest.mpd` handler and tests from `rs/moq-hls/src/server/` and `rs/moq-hls/tests/` (including the DASH timeline checks and stale `/quest/m3/dash-reconfigure.md` exemption comments in `rs/moq-hls/tests/integration/conformance.rs`).
- Update `rs/moq-hls/Cargo.toml` description, `rs/moq-cli/src/hls.rs` help text (if it mentions DASH/`manifest.mpd`), and `doc/bin/hls.md`. Document the removal in the PR’s `## Impact` section for the 0.23 cut’s `rs/moq-hls/MIGRATE.md`.
- Run `cargo nextest run -p moq-hls -p moq-cli` and `just check`.

Public API: breaking removal of `moq_hls::export::Resource::Manifest`, `Broadcaster::manifest()`, and the `/manifest.mpd` HTTP route. Wire: none.
