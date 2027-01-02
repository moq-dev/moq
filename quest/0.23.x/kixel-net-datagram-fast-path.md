# [S] Lock-minimized zero-copy datagram driver fast path in rs/kixel-net

## Goal

Collapse `rs/kixel-net/src/datagram/driver.rs`'s per-datagram hot path from 4 `self.open` mutex acquisitions and a fresh un-preallocated `wire::Encoder` `Vec<u8>` allocation/copy per datagram down to single-lock batch draining and zero-copy/pre-sized header framing, backed by a `swole` datagram throughput benchmark targeting a ~500–1,500 instructions/datagram userspace driver floor.

Non-goals: changing Kixel datagram wire format (`drafts/draft-lcurley-kixel.md`), browser `@kixel/net` datagrams ([kixel-net-unicast-datagram.md](/quest/0.23.x/kixel-net-unicast-datagram.md)), or breaking `kixel-net` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ plan a dedicated `[S]` hot-path quest for `rs/kixel-net`'s datagram driver alongside `relay-fast-path`'s QUIC/stream optimizations.

### Verified baseline

`rs/kixel-net/src/datagram/driver.rs:136-188`:

- `poll_turn` acquires `self.open` four separate times for a single datagram turn: (1) check `line.is_empty()` (`:137`), (2) `pop_front()` (`:145`), (3) decrement `open.rank -= 1` inside `send()` (`:176`), and (4) `push_back()` (`:156`).
- `send()` (`:171-186`) allocates `wire::Encoder::default()` (un-preallocated `Vec<u8>`), copies the datagram header plus the full payload into it, and converts `Vec<u8> -> Bytes::from(...)` on every single datagram.
- No datagram driver microbenchmark or instruction-per-datagram floor exists today.

### Physics floor & approach

- **Hardware floor**: Framing a 1-hop Kixel datagram (1–16 B varint header + `Bytes` payload) into an outbound datagram sink should take ≤1 lock acquisition per batch turn, 0–1 small stack/pooled buffer writes (0 payload copies where transport accepts vectored slices, or 1 pre-sized reusable `BytesMut` slab split where contiguous `Bytes` is required), and ~500–1,500 instructions/datagram in userspace.
- **Implementation**:
  1. Refactor `poll_turn` to acquire `self.open` once per batch/turn (popping ready work and updating `rank` atomically without unlock/relock ping-pong; keeping lock hold strictly O(1) and never held across transport `.await` or callbacks).
  2. Replace `wire::Encoder::default()` per-datagram `Vec<u8>` allocation with either a pre-sized pooled `BytesMut` slab (reserving exact `header_len + payload.len()` and splitting via `.split().freeze()`, amortized to ~0 heap allocs/datagram) or vectored `[stack_header, payload]` send if `kixel-net`'s transport trait supports it without breaking public API.
  3. Add a `swole` benchmark in `rs/kixel-net/benches/` measuring steady-state 128 B and 1,200 B datagram turns (allocations/datagram, cycles/datagram, and instructions/datagram via `swole sim`).
  4. Verify with `just rs fast kixel-net`, `just bench origin/main -- -p kixel-net`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Relay data-plane 10x to 100x fast path](/quest/0.23.x/relay-fast-path/README.md) - sibling relay hot-path instruction-floor epic
- [Kixel-net unicast datagrams](/quest/0.23.x/kixel-net-unicast-datagram.md) - JS `@kixel/net` browser datagram counterpart
