# [S] Run moq-video Windows Media Foundation enumeration off shared STA blocking threads

## Goal

`moq-video` Windows camera, display, and window enumeration (and any other `ComGuard`-based blocking work) succeeds reliably even after `moq-audio` / `cpal` WASAPI has initialized shared Tokio blocking threads as COM STA, without failing with `RPC_E_CHANGED_MODE`.

Non-goals: changing `cpal` COM initialization or public `moq-video` APIs.

## Plan

Consumer: `moq-dev/studio` (`moq-dev/studio#295`), tracked in [moq-dev/moq#10285](https://github.com/moq-dev/moq/issues/10285).

`ComGuard::new` (`rs/moq-video/src/mf.rs`) calls `CoInitializeEx(None, COINIT_MULTITHREADED)` on the calling thread, while `capture::{cameras, displays, windows}` (`rs/moq-video/src/capture/mod.rs`) dispatch through `tokio::task::spawn_blocking`, sharing the pool that `cpal` WASAPI puts in STA mode.

Steps:
- Dispatch Windows Media Foundation / WinRT `ComGuard` work onto `moq-video`-owned MTA thread(s) (never `tokio::task::spawn_blocking`), and audit synchronous `Encoder::new` / `Decoder::new` entry points for STA-caller hazards.
- Add a Windows regression test on a `current_thread` Tokio runtime that lists audio devices via `cpal` / `moq-audio` and then enumerates cameras, displays, and windows via `moq-video`.

Public API: none. Wire: none.

## Hosts

- windows - requires Windows COM / Media Foundation / WASAPI to test

## Closes

- [#10285](https://github.com/moq-dev/moq/issues/10285)
