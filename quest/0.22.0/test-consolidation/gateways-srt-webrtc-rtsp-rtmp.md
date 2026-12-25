# [L] Consolidate uncovered gateway test suites (moq-srt, moq-webrtc, moq-rtsp, moq-rtmp)

## Goal

Cut ~10.3k LoC and ~36-42 slot-seconds across the four uncovered gateway crates (`rs/moq-srt` 5.2kL / 50.5s, `rs/moq-webrtc` 9.8kL / 23.3s, `rs/moq-rtsp` 2.3kL / 7.9s, `rs/moq-rtmp` 3.6kL / 2.4s) by consolidating redundant real-socket/subprocess setups and single-case unit piles into parameterized behavioral tests while preserving all `klaw` models and FFmpeg/libsrt interop checks.

Non-goals: touching `rs/moq-srt/src/server/test.rs:555-622` (`semantic_export_follows_a_slow_publisher_clock`, owned by [srt-slow-clock-export-speed](/quest/0.22.0/test-flakes-9/srt-slow-clock-export-speed.md)), weakening `rs/moq-webrtc/src/server/mux/model.rs` (`klaw`), `rs/moq-webrtc/src/server/mux/feed.rs`, or FFmpeg interop checks (`ffmpeg_publishes_over_whip`, `accept_libsrt`, `call_ffmpeg_key_sizes`), or doing the full `0.24` Vango rewrite ([strict-tests/media](/quest/0.24/strict-tests/media.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` empirical test audit): ✅ consolidate the four uncovered staying Rust gateway crates in `0.22.0` to cut ~36-42 slot-s/PR now and shrink `0.24/strict-tests/media.md` (rejected: skipping uncovered staying Rust crates).

Approach by crate:

1. **`rs/moq-srt`** (5,150 LoC, 117 tests, 50.49 slot-s -> ~20-26 slot-s, -2.6k LoC):
   - Collapse the four separate real-`libsrt` subprocess tests in `rs/moq-srt/src/server/test.rs` (`accept_libsrt` 3.48 s, `accept_libsrt_on_the_quic_port` 3.45 s, `accept_libsrt_minimum_key_size` 2.23 s; keep `uring::accept_libsrt` for `just rs uring`) into one parameterized real-socket `libsrt` smoke + key-size check, and move non-interop `server/test.rs` / `pull_test.rs` unit permutations onto `kodecs-srt`'s simulated network (`kio::clock::sim`).
   - Keep `rejecting_a_stream_id_logs_no_credentials` (credential-redaction guard) and leave `semantic_export_follows_a_slow_publisher_clock` to `srt-slow-clock-export-speed.md`.
2. **`rs/moq-webrtc`** (9,775 LoC, 223 tests, 23.29 slot-s -> ~17.5 slot-s, -4.5k LoC):
   - **Empirical `"good tests"` & security guardrails (KEEP)**: preserve `server/mux/model.rs` (834 L `klaw`, caught bugs in 2 `azure-arm` sessions), `server/mux/feed.rs` (`an_ended_feed_closes_every_session`, `a_fed_session_pins_the_pair_ice_selected`, caught bugs on `azure-x64`), `tests::ffmpeg::ffmpeg_publishes_over_whip` (1.28 s), `src/tests/clean_end.rs:57` (`publish_resolves_location_after_redirect_without_forwarding_credentials`, redirect credential-stripping guard), and ICE/address-bound security checks (100-address / 100-candidate caps).
   - Consolidate `src/egress/tests.rs` (1,463 L / 32 tests) rendition-selection and codec-preference unit cases into one declarative table test, and collapse repetitive real-socket setups across `src/tests.rs` (832 L, 8 `host_time()`), `src/tests/clean_end.rs` (388 L, 7 `host_time()`, 2.03 s), `src/ice/agent/test.rs` (536 L), `src/sdp.rs:473-981` (509 L), and `src/session.rs:1129-1609` (481 L).
3. **`rs/moq-rtsp`** (2,263 LoC, 72 tests, 7.86 slot-s, **41 `host_time()` calls** -> -1.5k LoC, -5.5 slot-s):
   - Consolidate `rs/moq-rtsp/src/client/test.rs:1-1913` (55 real-socket tests against `fake::Server`) into a concise codec/timeline/reconnect behavioral matrix over a shared/in-memory transport where real sockets are not the point. **KEEP** credential/error-redaction guards `an_error_never_shows_a_query` (`client/test.rs:1613`) and `an_error_never_shows_a_malformed_sdp` (`client/test.rs:1630`).
4. **`rs/moq-rtmp`** (3,608 LoC, 83 tests, 2.36 slot-s -> -1.7k LoC, -1.0 slot-s):
   - Consolidate repetitive handshake/chunk/publish/dial unit cases in `rs/moq-rtmp/src/server.rs:1988-3869` (1,882 L / 37 tests) and `src/dial.rs:818-1366` (553 L) into one ingest + dial table suite. **KEEP** credential-redaction guard `connect_and_publish_logs_leak_no_credentials` (`server.rs:2335`).
5. **Validation**: run `just ci` via `quest gate`, reporting per-crate before/after test LoC, test count, slot-seconds, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Speed up moq-srt semantic_export_follows_a_slow_publisher_clock](/quest/0.22.0/test-flakes-9/srt-slow-clock-export-speed.md) - owns the 5.38 s slow-clock export test
- [Gateway and GStreamer tests stop waiting on real time](/quest/0.24/strict-tests/media.md) - later Vango rewrite shrunk by this quest
