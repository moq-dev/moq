# [M] Mock the moq-mux clock in tests

## Goal

No test reaches the host wall through `moq_mux::clock::Timeline::start` (581 tests, via `moq_mux::Clock::new()`/`arrival()` sampling the host wall in plain `#[test]`s across `moq-mux`, `moq-hls`, `moq-transcode`, `moq-video`, `moq-audio`, `moq-webrtc`, `moq-rtsp`, `moq-srt`, `moq-cli`) or `moq_mux::clock::host_wall` (3) under `KIO_DENY_HOST_WALL=1`.

## Plan

- Run these tests on a mocked clock (`Manual` or paused Tokio), or replace `fake_host_wall`'s thread-local with one, fixing the shared helpers rather than each test.
