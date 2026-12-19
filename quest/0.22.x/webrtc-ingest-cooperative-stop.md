# [M] Finish WHIP and WHEP-pull ingests on Ingest::stop

## Goal

Track WHIP ingest sessions in `rs/moq-webrtc` so `Ingest::stop` finishes them cleanly without lingering (`moq import webrtc --listen` awaits them before detach), and add an additive `Ingest`-taking WHEP pull API (deprecating old `Client::pull` under `phase = "additive"`) so `moq import webrtc --connect` finishes cleanly on stop too.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12561](https://github.com/moq-dev/moq/issues/12561)):

- ✅ Cover both WHIP and WHEP now via an additive `Ingest`-taking pull API plus `#[deprecated]` on old `Client::pull` under `phase = "additive"` (rejected: WHIP-only now + deferring breaking `0.23` pull change; closing).

Context: [moq-dev/moq#12496](https://github.com/moq-dev/moq/pull/12496) (implementing `/quest/0.22.0/cli-import-cooperative-stop.md`) adds `pub stop: moq_mux::Stop` on `moq_mux::Ingest` for RTMP, SRT, RTSP, HLS, stdin, and capture, and intentionally left WebRTC out (`// WebRTC sessions don't take the stop yet, so they end with the session.` in `rs/moq-cli/src/main.rs`), filing `#12561` for WHIP and WHEP. If `#12496`'s cooperative stop surface on `moq_mux::Ingest` changes before landing, adapt to the landed `Ingest` stop handle (or add `Ingest::stop` additively in `moq-mux` if absent).

Steps:

- **WHIP (`rs/moq-webrtc/src/server/whip.rs`, `rs/moq-webrtc/src/server/mod.rs`)**:
  - Have `AcceptedSession::run` react to `request.ingest.stop` like a `DELETE`: end the session, call `session.finish()?`, and skip `moq_mux::Linger` on stop-initiated shutdown (preserving `--linger` on natural peer end or `DELETE`).
  - Track spawned WHIP ingest sessions instead of detached `tokio::spawn(session.run())` so the server exposes a wait/drain handle and `moq import webrtc --listen` joins the awaited ingest set in `rs/moq-cli/src/main.rs` (`spawn_import`).
- **WHEP pull (`rs/moq-webrtc/src/client/mod.rs`, `rs/moq-webrtc/src/client/whep.rs`)**:
  - Add an additive `Ingest`-taking pull API on `moq_webrtc::Client` (finishing media and catalog tracks cleanly without lingering when `ingest.stop` fires), deprecate `Client::pull(&self, url, broadcast, catalog)` under `phase = "additive"`, and switch `moq import webrtc --connect` in `rs/moq-cli` to the new API.
- **Verification**:
  - Add automated tests for both WHIP (`--listen`) and WHEP pull (`--connect`) verifying a reader observes `Ok(None)` on media and catalog tracks after `Ingest::stop` fires, with `--linger` set far above the test timeout budget to confirm linger is skipped.
  - Verify `just api-diff --deny --changed=origin/release rust` (additive only).

Public API: additive `Ingest`-taking WHEP pull method and WHIP ingest drain/wait handle in `moq-webrtc`; `#[deprecated]` on `Client::pull` (building on `moq_mux::Ingest::stop` landed by [moq-dev/moq#12496](https://github.com/moq-dev/moq/pull/12496)). Wire: none.

## Required

- [Cooperatively stop moq import on Ctrl-C/SIGTERM and finish active tracks](/quest/0.22.0/cli-import-cooperative-stop.md) - [moq-dev/moq#12496](https://github.com/moq-dev/moq/pull/12496) lands `moq_mux::Stop` on `moq_mux::Ingest` and awaited `spawn_import` teardown in `moq-cli`, deferring WebRTC to this quest

## Closes

- [#12561](https://github.com/moq-dev/moq/issues/12561)
