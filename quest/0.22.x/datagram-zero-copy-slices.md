# [M] Add zero-copy vectored send_datagram_buf to kixel-net and moq-net transport

## Goal

Add an additive default method `send_datagram_buf(&self, payload: &mut dyn Buf, options: SendOptions<'_, Self::Group>)` on the defining `kixel_net::transport::poll::Session` trait (`rs/kixel-net/src/transport.rs`, re-exported as `moq_net::transport::poll::Session`), implement it zero-copy across `kixel-net` (`memory`), `moq-net` (`boxed.rs`), `moq-uring`, `moq-tokio`, and `qmux` (whose inner `kuic` drivers already take `impl Buf` and preserve `Bytes` refcounts via `Buf::copy_to_bytes`), store small headers inline in `kuic::frame::OutgoingDatagram` so neither the 3-10 byte varint header nor the payload allocates, switch `DatagramSend::send` (`rs/moq-net/src/lite/publisher/datagrams.rs`) from heap-allocating `body.encode_bytes` to `(&hdr[..hdr_len]).chain(datagram.payload)`, and deprecate single-`Bytes` `send_datagram` for removal in `0.23` (keeping `send_datagram_buf` as the permanent method name so callers and embedders migrate once).

Non-goals: changing wire format or datagram semantics; replacing `datagram::State`'s exclusive mutex with a lock-free SPMC ring (owned by [Lock-free SPMC datagram fanout](/quest/0.24/relay-fast-path/datagram-spmc-fanout.md)); removing `send_datagram` before `0.23` (owned by [Remove deprecated single-Bytes send_datagram in 0.23](/quest/0.23/datagram-replace-send-api.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ add vectored `send_datagram_buf` additively in `0.22.x` and deprecate single-`Bytes` `send_datagram` for removal in `0.23`, keeping `send_datagram_buf` as the permanent target name per `AGENTS.md`'s additive-phase API rule so embedders never migrate twice (rejected: waiting until `0.23` to replace `send_datagram` in-place only; renaming `send_datagram_buf` back to `send_datagram` in `0.23`).

### Verified baseline

- `rs/kixel-net/src/transport.rs` defines `transport::poll::Session` (re-exported by `rs/moq-net/src/transport.rs`), with in-tree adapters in `rs/kixel-net/src/transport/memory.rs`, `rs/moq-net/src/transport/boxed.rs`, `rs/moq-uring`, `rs/moq-tokio`, and `rs/qmux`.
- `rs/moq-net/src/lite/publisher/datagrams.rs` (`DatagramSend::send`) calls `body.encode_bytes(self.version)` (`rs/moq-net/src/lite/datagram.rs`), allocating a fresh heap buffer and copying the entire datagram payload once per viewer solely to prepend a 3-10 byte varint header (`type | subscribe | timestamp`).
- `rs/kuic/src/frame.rs` (`OutgoingDatagram::new(mut data: impl Buf)`) already collects chunks into `TinyVec<[Bytes; 2]>` via `data.copy_to_bytes(chunk)`, which is zero-copy when a chunk is already a `Bytes`, and `moq-uring` / `moq-tokio` QUIC drivers already take `data: impl Buf`. A raw `&[&[u8]]` slice API would erase `datagram.payload`'s `Bytes` refcount and force a copy inside `kuic`; taking `&mut dyn Buf` preserves `Bytes` chunks end-to-end across `boxed.rs` and every transport. Any future datagram deadline (from [quic-deadline](/quest/0.22.x/quic-deadline.md)) travels inside `SendOptions` on this single `Buf`-based method.

### Implementation

1. Add `send_datagram_buf(&self, payload: &mut dyn bytes::Buf, options: SendOptions<'_, Self::Group>) -> Result<(), Self::Error>` with a default implementation (`let bytes = payload.copy_to_bytes(payload.remaining()); self.send_datagram(bytes, options)`) on `kixel_net::transport::poll::Session` (`rs/kixel-net/src/transport.rs`), implement it in `rs/kixel-net/src/transport/memory.rs`, and forward `&mut dyn Buf` through `rs/moq-net/src/transport/boxed.rs` without allocating. Mark `send_datagram` `#[deprecated]` pointing to `send_datagram_buf`.
2. Override `send_datagram_buf` zero-copy in `moq-uring`, `moq-tokio` (including `web::Session`, `link::Session`, and `handover`), and `qmux` by forwarding `&mut payload` directly into `kuic`'s `send_datagram` (`impl Buf`), preserving `Bytes` chunks via `Buf::copy_to_bytes`.
3. In `rs/kuic/src/frame.rs` (`OutgoingDatagram`), keep an inline small-header prefix (e.g., `[u8; 32]` + length) ahead of `TinyVec<[Bytes; 2]>` so chaining a 3-10 byte stack header in front of `Bytes` costs zero heap allocations even for the header chunk.
4. Update `DatagramSend::send` in `rs/moq-net/src/lite/publisher/datagrams.rs` (and IETF datagram egress if it shares the same copy) to encode the varint header into a stack array (`[u8; 32]`) and pass `&mut (&hdr[..hdr_len]).chain(datagram.payload)` to `self.session.send_datagram_buf(...)`.
5. Verify total allocations and payload copies per viewer across the full send path (including `kuic`'s datagram queue) using `session_delivery_datagram` and a `kuic` allocation check, plus `just check` and `just test interop --all`.

Public API: additive `kixel_net::transport::poll::Session::send_datagram_buf` default method (re-exported via `moq_net::transport::poll::Session`); `Session::send_datagram` deprecated for removal in `0.23`. Wire: none.

## Related

- [Remove deprecated single-Bytes send_datagram in 0.23](/quest/0.23/datagram-replace-send-api.md) - removes deprecated single-`Bytes` `send_datagram` and drops the default body on `send_datagram_buf` in `0.23`
- [Lock-free SPMC datagram fanout](/quest/0.24/relay-fast-path/datagram-spmc-fanout.md) - eliminates `datagram::State`'s exclusive mutex behind this zero-copy egress path
- [QUIC stream deadlines](/quest/0.22.x/quic-deadline.md) - any datagram deadline option travels in `SendOptions` on `send_datagram_buf`
