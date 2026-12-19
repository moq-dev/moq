# [M] Serve SRT on the shared QUIC demux and abort silent SRT peers

## Goal

`moq-srt` can serve SRT connections fed from `kuic_sock::demux` / `moq_tokio::quic::demux` / `moq_relay::Relay::srt` (with `moq-tokio` gated behind an opt-in `demux` Cargo feature so standalone SRT callers do not pull QUIC/TLS/HTTP), AND an SRT ingest whose peer goes silent aborts its broadcast instead of finishing it cleanly in both the server and `Client` pull (`serve_publish`).

## Plan

Updated 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ revert [moq-dev/moq#12269](https://github.com/moq-dev/moq/pull/12269) from `0.22.0` and re-land it here once upstream `kodecs-srt` fixes silent-peer aborts (rejected: keeping `#12269` on `main` with silent-peer aborts broken and an unconditional `moq-tokio` dep while `one-port/rtc-feed.md` is still open).

- **Re-land shared-socket SRT demux from `#12269`**: restore `kuic_sock::demux::{SrtOwner, Flows::srt_owner, Route::Srt}`, `moq_tokio::quic::demux::{Srt, Demux::srt}`, `moq_relay::Relay::srt`, and `moq_srt::Server::feed`, **gating `Server::feed` and `dep:moq-tokio` in `rs/moq-srt/Cargo.toml` behind an opt-in `demux` feature** (avoiding an unconditional `moq-tokio` dependency for standalone SRT callers).
- **Abort silent SRT ingests**: decided 2026-11-28 (maintainer) to record the close cause in `kodecs-srt`'s state machine ([moq-dev/kodecs#354](https://github.com/moq-dev/kodecs/issues/354)). Once released, `moq-srt`'s `Connection` task (`rs/moq-srt/src/srt.rs`) reports the cause with the end of its stream, and `serve_publish` finishes the broadcast only on a valid peer Shutdown control packet (aborts on silence past the peer idle timeout).
- Test both with a mocked clock (`now` input on the sans-io driver): peer Shutdown finishes the broadcast, and silence past the idle timeout aborts it.

Public API: additive (`kuic_sock::demux::SrtOwner`, `moq_tokio::quic::demux::Srt`, `moq_relay::Relay::srt`, feature-gated `moq_srt::Server::feed`). Wire: none.

## Waiting

- moq-dev/kodecs: `kodecs-srt` reports why a connection closed
  ([moq-dev/kodecs#354](https://github.com/moq-dev/kodecs/issues/354)), in a
  published release. Check: crates.io lists a `kodecs-srt` whose `Connection`
  exposes the close cause.

## Required

- [Revert one-port SRT demux until kodecs#354 and rtc-feed land](/quest/0.22.0/revert-one-port-srt-demux.md) - reverts `#12269` ahead of the next patch cut
