# [L] Lock-free SPMC datagram fanout ring

## Goal

Replace `moq_net::model::datagram::State`'s exclusive `kio::Shared<State>` (`std::sync::Mutex`) + `VecDeque<Stored>` + double-lock `unread -= 1` / `trim` reader loop with a lock-free power-of-2 SPMC ring buffer and coalesced per-worker wakeups so `moq-lite-07` `DATAGRAMS` (`0x9`) fan out across 16–64 worker cores with zero mutex serialization and zero heap allocations per datagram.

Non-goals: changing wire format or datagram semantics; stream-track SPMC fanout (owned by [spmc-fanout](/quest/0.24/relay-fast-path/spmc-fanout.md)); vectored transport framing (owned by [Add zero-copy vectored send_datagram_buf](/quest/0.22.x/datagram-zero-copy-slices.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ bring the lock-free SPMC ring architecture to datagram tracks alongside `relay-fast-path`'s stream-track SPMC rewrite so `moq-lite-07` `DATAGRAMS` (`0x9`), explicitly called out by `relay-fast-path/README.md` as the zero-HoL fast path, no longer serializes every viewer behind one exclusive `Mutex`.

### Traced baseline

- `rs/moq-net/src/model/datagram.rs:300-310, 463-473`: `Producer::push` locks `kio::Shared<State>` (`rs/kio/src/channel.rs:45`, an exclusive `std::sync::Mutex`), pushes to `VecDeque<Stored>`, and wakes all *N* consumers.
- `rs/moq-net/src/model/datagram.rs:766-820`: Every consumer acquires that same exclusive `Mutex` **twice** per datagram in `poll_recv_wire`: once to read `clock.now()`, decrement `stored.unread -= 1` via `RefCell::borrow_mut()`, and call `held.trim(now)`; then immediately again on the next poll to observe `Pending`, call `clock.now()` + `trim(at)`, and acquire the inner `waiters` mutex to park.

### Approach

1. **Lock-free power-of-2 SPMC ring**: Store datagram slots in a bounded power-of-2 ring buffer (`AtomicU64` publish sequence per slot using acquire/release seqlock or epoch-reclaimed `Arc<Slot>` / immutable ring entries so writers never block readers and readers never mutate shared `unread` counters).
2. **Lazy expiry & drop semantics**: Consumers check slot timestamp expiry locally against the coarse clock without mutating shared ring state; old slots are overwritten naturally as the writer's sequence advances (dropping any stale payload when overwritten or when the track closes).
3. **Coalesced wakeups**: Wake readers using atomic pending flags / coalesced per-worker notifications (matching `spmc-fanout`'s clear-then-recheck wake protocol so no final datagram or track end can strand).
4. **Control plane separation**: Keep low-frequency metadata (`info`, `end`, `priorities`, `listed`) out of the hot datagram read/write path.
5. **Verification & benchmarks**: Model-check lock-free slot publication, overwrite races, track close/abort ordering, and wake/park liveness with `klaw`. Measure before/after on `session_delivery_datagram` (swept over publishers × viewers) and a multi-worker datagram fanout sweep at 1, 4, 8, and 16 workers, plus `just check` and `just test interop --all`.

Public API: none. Wire: none.

## Related

- [Add zero-copy vectored send_datagram_buf to kixel-net and moq-net transport](/quest/0.22.x/datagram-zero-copy-slices.md) - removes the per-viewer `encode_bytes` payload copy on the same hot path
- [Spike: writer-side single-TrackLog failover and lock-free SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - stream-track counterpart sharing the coalesced-wake design
