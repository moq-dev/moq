# [M] Shed per-session live edges in js/net and detach small slices in Reader

## Goal

Bound the total live-edge bytes a peer can make a `js/net` session retain across all received tracks (mirroring Rust's per-session `session::Limits::live_edges`), and stop small cached frames from pinning oversized transport `ArrayBuffer`s in `Reader.#slice()`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` resilience & observability audit):
- ✅ Keep `Limits` `@internal` in `0.22` (`js/net/src/util/limits.ts`) with safe defaults (`liveEdges` per-session live-edge shedding plus `COPY_WHOLE = 2 KiB` slice copy in `Reader.#slice()`), deferring public `Limits` knobs until a caller needs them (rejected: exposing `limits?: Limits` publicly on `ConnectProps`/`Session` in `0.22.x`; skipping `js/net` byte bounds).

Verified state on `main`:
- In Rust, `session::Limits::live_edges` (`rs/moq-net/src/session.rs:1714-1741`, defaulting to `Some(256 << 20)`) bounds the newest group of every track received on a session, shedding lowest-priority / stalest live edges because `cache::Pool` never evicts a live track's newest group (`protects()`). Separate non-live pool capacity (`cache::Config::with_capacity`, `rs/moq-net/src/model/cache.rs:117-134`) defaults to unbounded.
- In `js/net`, `BroadcastState.pool` (`js/net/src/broadcast.ts:83`) creates one idle-expiry-only `cache.Pool` per broadcast (`js/net/src/cache.ts:1-6`), and `js/net/src/util/limits.ts:38-42` omits `liveEdges`. Because every track's newest live group (up to `TAIL_BYTES = 32 MiB`, `js/net/src/group.ts:43`) is spared from idle expiry, a peer publishing across many tracks can exhaust browser or Node memory even with pool-level eviction.
- `js/net/src/stream.ts:374-383`: `Reader.#slice(size)` returns a `Uint8Array` view directly over `this.#buffer.buffer` without Rust's `COPY_WHOLE = 2 * 1024` copy threshold (`rs/moq-net/src/coding/reader.rs:267,693`), pinning the entire transport read `ArrayBuffer` for every small cached frame.

Implementation:
- Add `@internal` `liveEdges: 256 << 20` (matching Rust `moq_net::session::Limits::default().live_edges`) to `LIMITS` in `js/net/src/util/limits.ts`.
- Port per-session live-edge byte accounting and shedding to `js/net` (tracking the live-edge bytes of tracks received on the session across broadcasts, and shedding lowest-priority, longest-idle live edges first when total live-edge bytes exceed `LIMITS.liveEdges`, matching `rs/moq-net/src/session.rs:1714-1728`).
- Preserve all cache correctness invariants from `AGENTS.md`: never invent content, skips, or track ends, never serve a partial group as whole, and resolve timeline anchors (`Time`, `Oldest`, `Live`) locally only when held state proves the boundary.
- In `js/net/src/stream.ts:374` (`Reader.#slice`), copy slices up to `COPY_WHOLE = 2 * 1024` bytes (when smaller than the backing buffer) into a standalone `Uint8Array` so small frames detach from large transport `ArrayBuffer`s.

Verification:
- Deterministic unit tests in `js/net/src/`:
  - Publishing live groups across multiple tracks on one session past the `liveEdges` budget sheds lowest-priority / stalest live edges while keeping total session live-edge bytes within budget and never serving a partial group as complete.
  - Slicing a small frame (`<= 2 KiB`) from a large transport chunk returns a `Uint8Array` whose `.buffer.byteLength === slice.byteLength`, while large frames avoid unnecessary copies.
- Run `quest gate just js check` and `quest gate just js test`.

Public API: none (`Limits` and internal session accounting remain `@internal`). Wire: none.

## Related

- [Fix js/net stream/close leaks and bound @moq/hang #unjoined gaps](/quest/0.22.0/js-net-teardown-and-hang-unjoined-bound.md) - also edits `js/net/src/stream.ts`
