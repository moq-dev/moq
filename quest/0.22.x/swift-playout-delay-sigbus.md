# [S] Diagnose and fix macOS Swift SIGBUS in testAudioConsumerReportsItsPlayoutDelay

## Goal

`just swift check` passes cleanly on macOS arm64 with no SIGBUS in `testAudioConsumerReportsItsPlayoutDelay`, after capturing an `lldb` crash backtrace and fixing any underlying `moq-ffi`/Swift memory or alignment bug (or failing clearly if the crash was solely caused by an unaccepted Xcode license).

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10944](https://github.com/moq-dev/moq/issues/10944)):
- ✅ Plan in `0.22.x` rather than `0-urgent` until reproduced on a clean macOS arm64 host (rejected: blocking releases immediately in `0-urgent`; closing without checking a deterministic SIGBUS across UniFFI).

Implementation guidance:
- Reproduce `swift/Tests/MoqTests/SmokeTests.swift:1199-1252` (`testAudioConsumerReportsItsPlayoutDelay`) on a clean macOS arm64 host with accepted Xcode license and capture a full `lldb` backtrace (`bt all`).
- **Escalation rule**: If the SIGBUS reproduces on a clean macOS arm64 host (or `Platform` macOS CI), treat it as a real `moq-ffi`/Swift memory-safety bug and promote or fix urgently (see `quest/0-urgent/README.md`).
- Inspect the UniFFI `Audio.Consumer` / `Duration` FFI boundary (`rs/moq-ffi/src/audio.rs` and generated Swift bindings) if the crash lands in Rust/FFI code, fix the root cause, and add a targeted regression test.
- If the crash is confirmed to happen only under an unaccepted Xcode license and passes cleanly once accepted, verify `just swift check` on a clean macOS host, improve the preflight check if it silently lets a broken SDK proceed, and document the finding in the PR.

Public API: none. Wire: none.

## Hosts

- macos - reproduces on macOS arm64 (`just swift check`)

## Closes

- [#10944](https://github.com/moq-dev/moq/issues/10944)
