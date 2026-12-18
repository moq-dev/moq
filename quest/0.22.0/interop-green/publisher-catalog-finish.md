# [S] Interop publishers finish their catalog on a normal shutdown

## Goal

Every interop publisher client finishes `catalog.json`, as it already
finishes its media tracks, before releasing its producers on a normal
shutdown, with or without a finish acknowledgement. `just test interop --all`'s
unfinished-track log scan (`test/interop/interop.sh`) then stays clean. The
finish-mode linger and acknowledgement cases keep their behavior, and the scan
still fails a track dropped unfinished.

## Plan

Imported 2026-12-17 from [#12096](https://github.com/moq-dev/moq/issues/12096):
a Linux ARM64 `just test interop --all` failed only its final scan, on
`pub-kt.log`'s
`track::Producer dropped without finish() track=catalog.json`.

Every native publisher finishes the catalog only in finish mode. Normal
shutdown skips it in:

- `test/interop/clients/kt/src/main/kotlin/Main.kt`: `if (ack == null) return`
  before `catalog.finish()`.
- `test/interop/clients/swift/main.swift`: `guard let ack = options.ack else`
  closes the broadcast and returns first.
- `test/interop/clients/go/main.go`: `if finishAck == "" { return nil }`
  first.
- `test/interop/clients/python/interop.py` and
  `test/interop/clients/cpp/main.cpp`: `catalog.finish()` sits inside the
  finish-ack branch.

Steps:

- In each, finish the catalog on every normal exit after the media tracks,
  keeping only the linger, `finish ready` report and acknowledgement behind
  finish mode. Check the `rust`, `js` and `js-native` publishers the same
  way.
- Verify with `just test interop --all` (these are `moq-ffi` clients, per
  `AGENTS.md`). Confirm the scan still catches a publisher that skips
  `finish()` by dropping one locally.

Public API: none. Wire: none.

## Closes

- [#12096](https://github.com/moq-dev/moq/issues/12096)
