# [XS] Handle kodecs-rtmp 0.4 PlaybackFinished in moq-rtmp pull

## Goal

Bump `kodecs-rtmp` to `0.4` in the workspace (`Cargo.toml`, `Cargo.lock`, `rs/Cargo.nix`), handle `ClientSessionEvent::PlaybackFinished` as a clean remote end in `rs/moq-rtmp/src/dial.rs::pull_results` while keeping `NetStream.Play.Stop`, and add a regression test verifying clean pull completion and linger.

Non-goals: changing public `moq-rtmp` API or wire behavior beyond adopting `kodecs-rtmp` 0.4.

## Plan

Tracked in [moq-dev/moq#11596](https://github.com/moq-dev/moq/issues/11596).

[moq-dev/kodecs#315](https://github.com/moq-dev/kodecs/pull/315) (published in `kodecs-rtmp` `0.4.0`) changes how a playing RTMP client ends playback and handles refused `createStream` calls:
- Receiving `NetStream.Play.Complete` now raises `ClientSessionEvent::PlaybackFinished` (returning the session to `Connected`) instead of `ClientSessionEvent::UnhandleableOnStatusCode`.
- A refused `createStream` now raises `PublishRequestRejected` or `PlaybackRequestRejected`, removing `ClientSessionError::CreateStreamFailed` (which `moq-rtmp` does not match).

In `rs/moq-rtmp/src/dial.rs`, `pull_results` currently ends a pull on `ClientSessionEvent::UnhandleableOnStatusCode { code, .. } if code == "NetStream.Play.Complete" || code == "NetStream.Play.Stop"` and falls through `other => tracing::trace!(kind = event_kind(&other), ...)`. Updating only `event_kind` to satisfy the compiler on `kodecs-rtmp` `0.4` would silently ignore `NetStream.Play.Complete` in `pull_results` so pulls never finish cleanly.

Steps:
- Bump `kodecs-rtmp` in workspace `Cargo.toml` to `0.4`, refresh `Cargo.lock`, and regenerate `rs/Cargo.nix` (`just rs cargo-nix`).
- In `rs/moq-rtmp/src/dial.rs::pull_results`, match `ClientSessionEvent::PlaybackFinished` as a clean remote end (`return Ok(true)`), keeping the `NetStream.Play.Stop` arm on `UnhandleableOnStatusCode`, and add `ClientSessionEvent::PlaybackFinished => "PlaybackFinished"` to `event_kind` (also check `await_event` / `Forward::flush`, which already match `PublishRequestRejected` and `PlaybackRequestRejected`).
- Reuse the existing `a_finished_broadcast_lingers_across_rtmp` test for end-to-end linger coverage (the server's `finish_playing()` emits `NetStream.Play.Complete`), and add a direct `ClientSessionEvent::PlaybackFinished` unit test in `rs/moq-rtmp/src/dial.rs` alongside the existing `NetStream.Play.Stop` status-code test.

Public API: none. Wire: none.

## Closes

- [#11596](https://github.com/moq-dev/moq/issues/11596)
