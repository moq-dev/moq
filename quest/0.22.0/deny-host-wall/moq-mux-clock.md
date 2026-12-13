# [M] Mock the moq-mux clock in tests

## Goal

No test reaches the host wall through `moq_mux::clock::Timeline::start` (581 tests, via `moq_mux::Clock::new()`/`at()`/`arrival()` sampling the host wall in plain `#[test]`s across `moq-mux`, `moq-hls`, `moq-transcode`, `moq-video`, `moq-audio`, `moq-webrtc`, `moq-rtsp`, `moq-srt`, `moq-cli`) or `moq_mux::clock::host_wall` (3) under `KIO_DENY_HOST_WALL=1`.

## Plan

Decided 2026-12-12 (maintainer, /quest-run): ✅ use `kio::clock::Deadlines::with_wall` in synchronous shared helpers and `export_timing_test.rs`'s `Live::new`, delete `HOST_WALL`/`fake_host_wall` and migrate their callers to `#[kio::test]` + `kio::clock::sim::step_wall` + `kio::clock::sleep(..).await`, pause pure in-memory async tests, mock plain `#[test]`s calling `Clock::at()`, and opt real-socket/real-process tests out with `kio::clock::host_time()` (rejected: making `fake_host_wall` install a `Manual` clock, which panics in plain `#[test]`s and on repeat installs, misses already-captured clocks, and breaks `tokio::time::advance`).

- Enter a `kio::clock::Deadlines::with_wall(...)` queue in synchronous shared test helpers (such as `run_fmp4_with`, `video_config_result`, `import_ts`, and `sample`) and in `rs/moq-mux/src/container/ts/export_timing_test.rs`'s `Live::new`, fixing the shared helpers rather than each test.
- Delete `HOST_WALL`, `fake_host_wall`, and the `#[cfg(test)]` override in `clock::set()` (`rs/moq-mux/src/clock.rs`), and migrate the ~10 tests calling `fake_host_wall` (`clock.rs`, `catalog/producer.rs`, `stats.rs`, `container/ts/export_test.rs`) to `#[kio::test]` + `kio::clock::sim::step_wall` + `kio::clock::sleep(..).await` (do not make `fake_host_wall` install a `Manual` clock).
- Give plain `#[test]`s calling `Clock::at()` (`rs/moq-mux/src/clock.rs`) a mocked clock too.
- Switch pure in-memory async tests to `#[tokio::test(start_paused = true)]` or `#[kio::test]`.
- Opt real-socket/real-process tests (`moq-rtsp` `client.rs`, `moq-cli` integration `identities`/`rtsp`, `moq-srt`, `moq-webrtc`) out with `kio::clock::host_time()` (or `Manual::install` where timeouts are stepped).

## Required

- [Give a kio Deadlines queue its own wall time](/quest/0.22.0/deny-host-wall/deadlines-wall.md) - adds `kio::clock::Deadlines::with_wall` for synchronous test helpers and `export_timing_test.rs`'s `Live::new`
