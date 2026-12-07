# [S] Remove fatal 1024-gap connection close in kuic stream assembler

## Goal

`kuic`'s stream assembler never terminates a QUIC connection with `INTERNAL_ERROR("too many gaps in stream buffer")` due to legitimate packet loss within a stream receive window the receiver itself granted, while maximizing usable chunk headroom and keeping per-stream assembler memory bounded against small-frame DoS.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10984](https://github.com/moq-dev/moq/issues/10984)):
- ✅ Plan in `0.22.x-later` (rejected: closing under upstream `quinn-proto`'s 1024 cap).
- ✅ Eliminate the fatal connection error (`TooManyChunks` -> `INTERNAL_ERROR`) rather than returning an error at a fixed 1024-gap cliff: maximize chunk headroom within bounded memory (for example via automatic chunk sizing/splitting or bounded storage derived from the granted receive window and prior Quinn assembler work), without requiring a fatal error path (rejected: refusing/dropping frames without ACKing at 1024 chunks; documenting the 1024 cap only).

Implementation guidance:
- Currently `rs/kuic/src/connection/assembler.rs:170-176,340,352` hardcodes `MAX_CHUNKS = 1024` and `rs/kuic/src/connection/streams/recv.rs:226-230` (and `connection/mod.rs:2996-2999` for CRYPTO) maps `Err(TooManyChunks)` to `TransportError::INTERNAL_ERROR("too many gaps in stream buffer")`, terminating the connection. Shipped MoQ runtimes (`moq-tokio`, `moq-uring`) default every stream receive window to 4 MiB (~3,495 1200 B packets) and peer links widen connection windows to 64 MiB, so this is reachable in production as well as `bench/cc-sim` (where all 3 seeds trip it).
- Check the prior Quinn assembler issue/PR history and design `Assembler` so it maximizes gap capacity within the stream's granted receive window (for example automatically sizing/splitting chunks or dynamically bounding per-gap metadata from the granted receive window while still bounding memory against adversarial 1-byte alternating frames) and never requires closing a connection with `INTERNAL_ERROR` on legitimate gaps.
- Add unit tests covering > 1,024 out-of-order gaps inside 4 MiB and 64 MiB stream receive windows (verifying zero connection errors and exact reassembly) plus adversarial 1-byte alternating-gap memory-bound tests.
- Follow `rs/kuic/AGENTS.md` (before/after Callgrind and hardware measurement on `rs/kuic/benches/`).

Public API: none. Wire: none.

## Closes

- [#10984](https://github.com/moq-dev/moq/issues/10984)
