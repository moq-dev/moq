# [XS] Remove deprecated single-Bytes send_datagram in 0.23

## Goal

Remove the deprecated single-`Bytes` `kixel_net::transport::poll::Session::send_datagram` method (re-exported as `moq_net::transport::poll::Session`) in `0.23` and drop the fallback default body on `send_datagram_buf`, leaving `send_datagram_buf(&self, payload: &mut dyn bytes::Buf, options: SendOptions<'_, Self::Group>)` as the sole required datagram send method across `kixel-net`, `moq-net`, `moq-tokio`, `moq-uring`, `qmux`, and test transports so callers and embedders that migrated in `0.22.x` require zero changes in `0.23`.

Non-goals: renaming `send_datagram_buf` (avoids breaking `0.22.x` adopters twice); wire changes; changing datagram model semantics.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ introduce `send_datagram_buf` additively in `0.22.x` as the permanent method name and remove only the deprecated single-`Bytes` `send_datagram` method (plus the default concatenating body on `send_datagram_buf`) in `0.23` (`AGENTS.md` breaking-phase cleanup).

1. Remove the deprecated `Session::send_datagram(&self, payload: Bytes, ...)` method from `kixel_net::transport::poll::Session` (`rs/kixel-net/src/transport.rs`) and its implementations (`rs/kixel-net/src/transport/memory.rs`, `rs/moq-net/src/transport/boxed.rs`, `rs/moq-tokio`, `rs/moq-uring`, `rs/qmux`, and test/fuzz transports).
2. Remove the default concatenating implementation body from `Session::send_datagram_buf` so every `Session` implementer provides the `Buf`-based method directly.
3. Document the removal of deprecated `Session::send_datagram` in `rs/kixel-net/MIGRATE.md` / `rs/moq-net/MIGRATE.md` and PR `## Impact`.
4. Verify with `just check` and `just test interop --all`.

Public API: breaking in `0.23` (removes deprecated `Session::send_datagram`; `Session::send_datagram_buf` becomes required without changing its name or signature). Wire: none.

## Required

- [Add zero-copy vectored send_datagram_buf to kixel-net and moq-net transport](/quest/0.22.x/datagram-zero-copy-slices.md) - introduces `send_datagram_buf` and migrates callers first
