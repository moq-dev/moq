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

Decided 2026-12-21 (quest advise, [#12647](https://github.com/moq-dev/moq/pull/12647)):
land no lifetime change without a stack. A process-wide user count around
`MFStartup`/`MFShutdown` was tried and removed: Media Foundation already counts
those calls per process and `ComGuard` balances them, so the count changed
nothing.

Noted 2026-12-21: no access violation or heap corruption in 32 more in-process
runs on the reporting machine, so there is still no stack.

| Tree | Plain | `cdb -hd` | `cdb` (debug heap) | Loop of `mediafoundation frame d3d11`, plain |
| --- | --- | --- | --- | --- |
| main `6ab68cfb83` | 4 | 2 | 2 | 9 |
| #11880's base `eecd03aef7` | 3 | 2 | 1 | 9 |

Two conditions were not covered, and neither is ruled out or shown to matter:
an SSH session, which the original report used (these runs used the interactive
desktop), and full page heap, which needs an administrator. The Application
event log, which reaches back past the report, holds no crash of a `moq_video`
binary.

No camera is needed, contrary to the 2026-12-16 guess. The reproducer runs no
ignored tests, and the only Windows test that opens a camera,
`mediafoundation_camera_texture`, is ignored, so the 0x8007001F reads happened
outside the crashing process.

To capture the stack, unpack `amd64/cdb.exe` from the x64 package inside the
[WinDbg bundle](https://aka.ms/windbg/download) (no install needed), build with
`cargo test -p moq-video --features capture --lib --no-run`, and run the
executable it prints from PowerShell:

```powershell
$env:_NT_SYMBOL_PATH = "srv*C:\symbols*https://msdl.microsoft.com/download/symbols"
cdb.exe -hd -g -G -lines -xd av -c ".lastevent; .exr -1; .ecxr; kb 60; ~*kb 40; .dump /ma /o crash.dmp; q" <test.exe>
```

It stops on an unhandled access violation or detected heap corruption and prints
every thread; a control program with each fault confirmed both. `-hd` keeps the
normal heap; drop it for the debug heap, which checks blocks for overruns but
changes timing. As an administrator, `gflags /p /enable <test.exe name> /full`
turns on full page heap (`/disable` afterwards).

Compare any stack with [#12868](https://github.com/moq-dev/moq/issues/12868): the
encoder used to release its asynchronous MFT without shutting it down. A stack
from a build before that fix may show it; nothing links it to this crash yet.

## Waiting

- Maintainer (action): on the `windows` host, run the `cdb` recipe in `## Plan` from an SSH session, with full page heap if possible. A crash gives the stacks that choose the fix; if those runs stay clean too, decide whether to drop this quest as unreproducible.

## Hosts

- windows - native crash in the Windows test binary
