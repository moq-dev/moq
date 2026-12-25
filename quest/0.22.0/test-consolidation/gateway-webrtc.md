# [L] Consolidate moq-webrtc tests

## Goal

Cut the repeated real-socket setups and single-case unit tests in `rs/moq-webrtc` (9,775 test LoC, 223 tests, 23.29 slot-seconds on 2026-12-25) while every behavior they check stays checked.

Non-goals: weakening `src/server/mux/model.rs` (`klaw`), `src/server/mux/proof.rs` or the fuzz targets, removing the FFmpeg interop check, or the full `0.24` rewrite ([strict-tests/media](/quest/0.24/strict-tests/media.md)).

## Plan

Decided 2026-12-25 (maintainer): ✅ split the four-crate gateway quest by crate, after `moq-srt` moved onto the simulated network in [moq-dev/moq#13920](https://github.com/moq-dev/moq/pull/13920) (rejected: one PR over every gateway).

- **Keep**: `src/server/mux/model.rs`; `src/server/mux/feed.rs` (`an_ended_feed_closes_every_session` and `a_fed_session_pins_the_pair_ice_selected` have caught real bugs); `ffmpeg_publishes_over_whip`; `publish_resolves_location_after_redirect_without_forwarding_credentials` (a redirect must not carry credentials); and the caps of 100 addresses and 100 candidates.
- **In-process signaling goes on the simulated network**: `Server::simulated` and `src/sim.rs`'s `Peer`, which today only `benches/webrtc_gateway.rs` uses, already run ICE, DTLS and media on kuic's seeded UDP network. Move the tests that call `accept` directly (`src/server/whip.rs`, `src/pacing_test.rs`) and the agent pairs of `src/ice/agent/test.rs` onto them, under `#[kio::test]`. `an_advertised_candidate_keeps_its_port` stays on a real port, since `Server::simulated` takes no `ice_candidates`.
- **HTTP signaling stays on TCP**: the simulated network carries UDP only, so the WHIP and WHEP tests that go through an HTTP client (`src/tests.rs`, `src/tests/clean_end.rs`, `src/client/test.rs`) keep real sockets. Share one setup between them and merge the cases that differ only in direction or codec.
- **Tables**: turn the rendition-selection and codec-preference cases of `src/egress/tests.rs` into one table, and do the same for the single-case tests in `src/sdp.rs` and `src/session.rs`. Leave its fallback and switching tests separate, since each scripts its own sequence.
- Break the code each merged test covers and see it fail, one break at a time.

Report before and after test LoC, test count, slot-seconds and production coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Gateway and GStreamer tests stop waiting on real time](/quest/0.24/strict-tests/media.md) - later rewrite this shrinks
