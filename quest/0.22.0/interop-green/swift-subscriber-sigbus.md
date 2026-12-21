# [M] Fix macOS arm64 SIGBUS in Swift interop subscriber after relay grant

## Goal

Capture a macOS arm64 backtrace of the Swift interop subscriber `SIGBUS` (signal 10) after relay grant and fix the crash so `just test interop --publishers rust --subscribers swift` passes.

## Plan

Imported 2026-12-20 from [#12690](https://github.com/moq-dev/moq/issues/12690).

Observed on macOS arm64: `just test interop --all` reproduced a bus error (signal 10) in the Swift subscriber (built by `test/interop/clients/swift/build.sh`) after relay grant across Rust, Python, Go, Kotlin, and Swift publishers, while other subscribers succeeded against the same publishers.

Steps:
- Reproduce with `just test interop --publishers rust --subscribers swift` on macOS arm64 and capture a crash backtrace (`lldb` or macOS crash report) during audio subscription.
- Root-cause the fault across `swift/`, UniFFI bindings, `rs/moq-ffi`, and audio decode/playout, and check whether [#10944](https://github.com/moq-dev/moq/issues/10944) (`MoqTests` `SIGBUS` in `testAudioConsumerReportsItsPlayoutDelay`) shares the same cause (only close [#10944](https://github.com/moq-dev/moq/issues/10944) if proven identical).
- Fix the crash at its root cause, add a regression check, and verify `just test interop --publishers rust --subscribers swift` (plus `just test interop --all` Swift subscriber cells) passes on macOS arm64.

Public API: none. Wire: none.

## Hosts

- macos - reproduces on macOS arm64
- aarch64 - reproduces on macOS arm64

## Closes

- [#12690](https://github.com/moq-dev/moq/issues/12690)
