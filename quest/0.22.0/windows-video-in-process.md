# [M] Fix the Windows video library crash when tests share a process

## Goal

The Windows `moq-video` library tests can share a process without an access
violation or heap corruption. Preserve nextest isolation in CI.

## Plan

[Windows capture verification](https://github.com/moq-dev/moq/pull/11880)
ran `cargo test -p moq-video --features capture --lib` on Windows 11. The
unchanged base exited with STATUS_ACCESS_VIOLATION and the branch with
STATUS_HEAP_CORRUPTION during encoder and frame tests. Under nextest, all
non-ignored cases except the [known bitrate failure](/quest/0.22.0/mf-h264-bitrate-cap.md)
passed individually.

Decided 2026-12-14 (afk, /quest-afk): isolate the crashing pair or lifecycle
with a debugger and fix the native resource lifetime or synchronization at
fault. Exercise the reproducer in one process without adding retries or
serializing the suite.

Noted 2026-12-16 ([#12302](https://github.com/moq-dev/moq/pull/12302)): the
access violation did not reproduce in 13 in-process runs of the reproducer on
the reporting machine (9 on main, 4 on #11880's base `eecd03aef7`), with the
same GPUs and drivers. The camera returned 0x8007001F on every read around
then, so the crash may depend on that device state. #12302 fixes a separate,
test-only NVIDIA driver lock-order deadlock in the `render` GPU tests, which
the reproducer does not compile, and leaves this quest open. If the crash
recurs, dump every thread's stack from the dying process.

## Hosts

- windows - native crash in the Windows test binary
