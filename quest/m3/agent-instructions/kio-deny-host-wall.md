# [L] Deny unmocked kio::clock::wall() reads in unit tests

## Goal

Make unit tests that resolve `kio::clock::wall()` to the unpaused host fallback (without an installed `Manual` clock, `Sim`, paused Tokio, or an explicit `kio::clock::host_time()` opt-out) fail under `just rs test`, closing the host-clock leak observed in 2/9 ablation replicates (`B3`, `C3`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Turn the recurring unmocked `kio::clock::wall()` failure mode from the ablation into an automated test guard rather than prose (rejected: relying on `REVIEW.md` or `AGENTS.md` reminders).

Decided 2026-12-07 (maintainer, [moq-dev/moq#10995](https://github.com/moq-dev/moq/pull/10995#issuecomment-7499479292)):

- ✅ Land the guard dormant and split the remaining work per root cause, each group below its own independently landable PR (rejected: fixing all 1191 caught tests in the guard's PR).

Landed: `kio` exits a test process on a host wall read when `KIO_DENY_HOST_WALL=1` is set (the `runtime_wall()` unpaused fallback, `Clock::current()` captured on the host, and a bare `Deadlines` queue; paused Tokio, `Manual`, `Sim`, and `host_time()` pass; also without the `runtime` feature). `rs/justfile` does not set it yet.

Remaining: set `KIO_DENY_HOST_WALL=1` beside `KIO_DENY_HOST_TIMERS=1` in `rs/justfile` (and clear it wherever a test clears `KIO_DENY_HOST_TIMERS` from a spawned process), in the PR that fixes the last group. Fix each test at the root. A 2026-12-07 run caught 1191 tests; grouped by the first non-`kio` frame:

- `moq_mux::clock::Timeline::start` (581, via `moq_mux::Clock::new()`/`arrival()` sampling the host wall in plain `#[test]`s across `moq-mux`, `moq-hls`, `moq-transcode`, `moq-video`, `moq-audio`, `moq-webrtc`, `moq-rtsp`, `moq-srt`, `moq-cli`), plus `moq_mux::clock::host_wall` (3): run them on a mocked clock or replace `fake_host_wall`'s thread-local with one.
- `kuic::connection::Conn::populate_packet` (388) and `kuic::endpoint::Endpoint::retry` (11): the sans-io connection and endpoint stamp NEW_TOKEN and Retry tokens with `kio::clock::wall()` while the `Pair` harness drives explicit instants and installs no wall clock; `kuic::bloom_token_log` tests (4) call `Wall::now()`.
- `moq_uring::quic::driver::endpoint::Inner::demux` (38) and `qlog::Sink::directory` (7): real-socket integration tests (`host_time()`) or mocked unit tests.
- `moq-auth` (~100: `Grant::deadline`, `Key::verify`, `serve::Policy::verify`, test `create_test_claims` helpers) and `moq-relay` integration auth helpers (~20).
- Smaller: `moq_bench::stats::Latency::snapshot` (9), `moq_net::stats::Scope::announce` (6), `moq_relay::session::Registry::register` (4), `moq_audio::decode::Consumer::next` (4), `moq_hls::export` (4), `moq_net::lite::publisher::AuthServe::write` (2).
- `kio::clock::origin()` (the anchor behind `moq_net::Timestamp` and `moq-stats`' `since_epoch`) still reads the host wall unguarded; guard it too, then rerun the census.

Public API: none (additive env var in `kio`'s test harness). Wire: none.
