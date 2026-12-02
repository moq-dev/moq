# [XS] moq-rtmp's receive-limit test passes on macOS

## Goal

`receive_follows_the_limit_after_the_stream_is_open` in
`rs/moq-rtmp/src/receive.rs` passes on a macOS host, so a local `just check`
or `just ci` whose diff selects `moq-rtmp` gives a clean verdict there, and it
still fails if `Receive` rewrites the socket's receive buffer. Non-goals:
changing `Receive`, or its behaviour on Linux.

## Plan

One of the macOS-only failures collected in
[#10146](https://github.com/moq-dev/moq/issues/10146); kept as a quest by the
maintainer in its `/quest-import` (2026-12-01).

The test sets `SO_RCVBUF` to 32 KiB, then asserts `recv_buffer_size()` equals
that initial value after each read. It guards the maintainer's decision on
[moq-dev/moq#10041](https://github.com/moq-dev/moq/pull/10041) to leave
receive buffer sizing to TCP (rejected: a fixed `SO_RCVBUF` sized near the
burst, which an earlier head of that PR did). macOS's TCP receive autotuning
changes the reported size as data arrives, so equality fails there.
Reproduced 2026-12-02 on Darwin 27.2 (aarch64) at main `1e00755fcc`: the
size read after the handshake is 294080 against 32768 set
(`receive.rs:253`), failing every run.

- Reproduce on a macOS host first and record what the size does across the
  reads.
- Either way, replace the three size assertions with a guard that doesn't
  read the reported size, rather than branching on the OS: a lower bound
  passes a regression to a larger fixed buffer, which the decision also
  rejects, and deleting them drops the guard. For example, check that the
  receive path never sets `SO_RCVBUF` (no `set_recv_buffer_size` call in
  `rs/moq-rtmp`'s receive code); the rest of the test still covers the
  pacing.

## Hosts

- macos - the failure is macOS TCP autotuning
