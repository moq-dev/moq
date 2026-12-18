# [S] Revert one-port SRT demux until kodecs#354 and rtc-feed land

## Goal

[moq-dev/moq#12269](https://github.com/moq-dev/moq/pull/12269) (`moq_srt::Server::feed`, unconditional `moq-tokio` dependency in `moq-srt`, `kuic_sock::demux::SrtOwner` / `Route::Srt`, `moq_tokio::quic::demux::Srt`, and `moq_relay::Relay::srt`) is cleanly reverted so `0.22.x` does not ship a half-baked one-port SRT surface while silent-peer aborts (`moq-dev/kodecs#354`) and `one-port/rtc-feed.md` remain open.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ revert `#12269` and re-land it in [quest/0.22.x/one-port/srt-demux.md](/quest/0.22.x/one-port/srt-demux.md) with `moq-tokio` gated behind a `demux` feature once `kodecs#354` ships (rejected: keeping `#12269` on `main` with silent-peer aborts broken; feature-gating only). Verified `moq-dev/moq.pro` `rs/edge/src/srt.rs` uses `Server::bind` and `moq.pro`'s `m3/one-port/edge.md` waits on both `rtc-feed.md` and `srt-demux.md`.

Steps:
- Revert `#12269`'s changes in `rs/kuic-sock`, `rs/moq-tokio`, `rs/moq-relay`, `rs/moq-srt` (removing `moq-tokio` from `rs/moq-srt/Cargo.toml`), tests, and docs, while preserving subsequent SRT fixes (such as `#12497` timer driving).
- Verify `just api-diff --deny --changed=origin/release rust` passes cleanly and `moq-srt` builds standalone without `moq-tokio`.

Public API: removes unpublished `kuic_sock::demux::{SrtOwner, Flows::srt_owner, Route::Srt}`, `moq_tokio::quic::demux::{Srt, Demux::srt}`, `moq_relay::Relay::srt`, and `moq_srt::Server::feed`. Wire: none.

## Related

- [Serve SRT on the shared QUIC demux and abort silent SRT peers](/quest/0.22.x/one-port/srt-demux.md) - re-lands this behind a `demux` feature once `kodecs#354` ships
