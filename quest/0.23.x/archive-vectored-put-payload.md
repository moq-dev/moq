# [S] Emit vectored PutPayload directly from moq-archive Object::encode

## Goal

Eliminate the double multi-MB payload copy in `rs/moq-archive/src/layout.rs` (`Object::encode`) by returning a vectored chunk sequence (`[table.freeze(), frame0.payload, frame1.payload, ...]`) passed straight into `object_store::PutPayload::from_iter`, pushing archive object serialization to its 0× payload-copy hardware floor (header table copy only, ≤2 allocations per archived object) with unchanged on-disk object bytes.

Non-goals: changing archive object binary layout (`rs/moq-archive/src/layout.rs`), compression, or public `moq-archive` APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ plan a standalone `[S]` quest removing `moq-archive`'s 2× multi-MB serialization copy up to `CEILING` (32 MiB).

### Verified baseline

- `rs/moq-archive/src/layout.rs:250-281`: `Object::encode` allocates an un-preallocated `payload = BytesMut::new()`, copies every frame via `payload.extend_from_slice(&frame.payload)` (`:272`), and then copies the entire multi-MB `payload` a second time onto `table` via `table.extend_from_slice(&payload)` (`:279`).
- `rs/moq-archive/src/store.rs:118-122` (`Store::write`, called from `rs/moq-archive/src/producer/track.rs:1130`): wraps that single `Bytes` straight into `PutPayload::from(bytes)`, even though `object_store::PutPayload` natively accepts vectored `Bytes` chunks (`PutPayload::from_iter`).

### Physics floor & approach

- **Hardware floor**: 0× payload byte copies (only the compact frame-offset header table is encoded and copied), 1 header allocation per object regardless of object size up to 32 MiB.
- **Implementation**:
  1. Refactor `Object::encode` (or add a vectored encoder used by `producer/track.rs` / `store.rs`) to compute frame offsets while building `table: BytesMut` with exact reserved capacity, then yield `[table.freeze()]` chained with each `frame.payload.clone()` (O(1) `Bytes` refcount bump) into `PutPayload::from_iter`.
  2. Keep any contiguous-bytes test helper built on top of the vectored chunks without reintroducing extra copies in production writes.
  3. Add a `swole` microbenchmark in `rs/moq-archive/benches/` comparing before/after allocations and cycles for 64 KiB, 2 MiB, and 16 MiB objects; verify byte-for-byte identity against `Object::decode` round-trip tests, `just rs fast moq-archive`, and `just ci`.

Public API: none (internal `layout`/`store` serialization). Wire/storage format: none (identical bytes).

## Related

- [Adopt kodecs-mp4 in moq-mux](/quest/0.23.x/kodecs-mp4.md) - sibling zero-copy/vectored container serialization win in `rs/moq-mux`
