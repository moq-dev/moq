# [S] `just check` passes on macOS for a change that selects every crate

## Goal

On an Apple Silicon Mac, `just check` for a change that selects the whole Rust
workspace (any `Cargo.lock` change does) passes, as it does on Linux, so a Mac
author can run the local checks the merge queue expects before pushing.

## Plan

Seen 2026-12-02 on macOS (Darwin 27.2, aarch64) at main `1e00755fcc`, running
`quest gate just check` for a change whose only Rust file was
`rs/moq-net/verify-verus/Cargo.lock`. Two failures, both independent of that
change:

- `test rs`: `moq-rtmp receive::tests::receive_follows_the_limit_after_the_stream_is_open`
  fails deterministically at `rs/moq-rtmp/src/receive.rs:253` (left 294080,
  right 32768). The test sets `SO_RCVBUF` to 32 KiB and asserts it is unchanged
  after a read, but Darwin's receive-buffer autotuning grows it anyway; Linux
  stops autotuning once the size is set. Decide from what `Receive` relies on:
  if it only needs the size to stay at or under what it set while the cap is
  open, assert that; if it needs autotuning off, find Darwin's equivalent or
  document that the cap is approximate there.
- `check rs_cross`: `sh/rs/select.sh cross` fails building `alloca v0.4.0`
  (`error: LTO requires using LLD` from the mbx C compiler shim with `-flto`).
  Find which target and linker the cross lint picks on a Mac and either supply
  LLD from the dev shell or skip that target on macOS hosts, loudly.

## Hosts

- macos - both failures reproduce only there
