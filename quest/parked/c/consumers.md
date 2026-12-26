# [S] C consumers on the generated API

## Goal

The C interop client (`test/interop/clients/c`) and the `doc/lib/c` samples use
the generated `moq-c` API and pass `just test interop --all` and the doc-sample
build. Nothing in the repository calls the hand-written ABI any more except
the smoke client (`test/smoke/clients/c`), which
[Published generated C](/quest/parked/c-publish.md) moves.

## Plan

- Port the interop client first; it is the smallest real consumer and proves
  the callback and dispatcher shape end to end. It skips a disabled audio
  rendition through the generated record's `enabled`, as js-native does; the
  hand-written ABI has only `moq_consume_video_enabled` (decided 2026-10-23).
  It stays subscribe-only (decided 2026-10-31): the C++ interop client already
  covers moq-ffi's publish path, so a C publish lane would grow the matrix for
  little new coverage.
- Rewrite `doc/lib/c` around the generated API, including a sample that runs
  callbacks on the host's own loop through `moq_set_dispatcher`.

Waits for the [snek ffi v2 cutover](/quest/parked/snek-ffi-v2.md) (required by
the parent [Generated C bindings](/quest/parked/c/README.md) after retiring
`quest/0.23/ffi-exporter.md` in
[moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)). Until then,
`libmoq` ships the hand-written C API and proves it with this interop client
and the current `doc/lib/c`, and `doc/` describes only what ships, so either
half landing first drops the shipping crate's proof and documents an unpublished
API. The `snek ffi` v2 switch settles the generated GLib-style C type names
(`moq_session` becomes `MoqSession`), so porting before it would be written
twice; `c/moq/test/probe.c` takes that rename with the switch.

The generated API covers everything the client does, publishing included: the
C++ interop client already drives the same moq-ffi surface both ways.

`test/smoke/clients/c` checks the published archive with the hand-written ABI,
so it can move only once the generated archive publishes, after this quest;
[Published generated C](/quest/parked/c-publish.md) owns that move
(decided 2026-10-31).
