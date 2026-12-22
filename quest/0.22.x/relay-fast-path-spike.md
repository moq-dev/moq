# [M] Spike: lock-free SPMC fanout ring and live-edge fast path

## Goal

A measured verdict on replacing per-viewer pulls from shared `Mutex<TrackState>` / `resume::Reader` with a lock-free SPMC append-only group/frame log plus a per-worker dense live-subscriber push slab. The spike runs on `chat`, `fanout`, and `video-heavy` at 1, 4, and 16 workers, reports instructions/frame, futex wait, CPU cores, RSS, and p50/p99 latency against `main`, and settles whether any remaining overlapping [m4/perf](/quest/m4/perf/README.md) quests retire.

Non-goals: merging prototype code directly (the spike is a draft PR whose numbers and verdict land in this epic's plans); changing wire protocols or public API.

## Plan

Decided 2026-12-21 (maintainer, repository audit): ✅ moved from `m4` into `0.22.x`, ahead of [track lock passes](/quest/0.22.x/relay-track-lock.md), which now waits for this verdict (rejected: leaving it in `m4` while the lock work runs). Fresh [profiles](https://github.com/moq-dev/moq/issues/12928) put the ceiling at 1.8 to 1.9x at 8 to 16 workers, and show the track model's own work roughly doubled since before 0.22.0.

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster): ✅ supersede `relay-per-thread` behind this measured fast-path spike (rejected: keeping `relay-per-thread` as a competing spike; leaving existing perf quests untouched).

Why this replaces `relay-per-thread`:

- The 2026-11-01 `cluster` and `replica` spikes (from the former `kio-channel-contention` epic, deleted 2026-12-07) eliminated cross-core futex wait (9.5 to 2.2 cores on 16-worker `chat`), but paid ~140k user instructions per inter-worker `moq-lite` hop (regressing `video-heavy` by +73 to +78% user instructions at 4 and 16 workers) and `O(W^2)` announce heap (886 KB/broadcast at 16 workers).
- A lock-free SPMC ring + per-worker live-subscriber slab achieves zero cross-core mutex contention and zero inter-worker `moq-lite` serialization hops with `O(1)` shared announce state.

What to prototype and measure:

1. Publisher appends immutable group/frame descriptors into a lock-free SPMC log and coalesces worker notifications per `(worker, track)` (at most one pending notification bit/entry per worker and track, never one queue item per frame, so a busy worker's notification backlog stays bounded regardless of publisher rate).
2. Each worker maintains a dense local slab of steady-state live subscribers per track (single active route, live edge, standard max-age). On notification, the worker drains the shared SPMC log from its per-track cursor in one tight loop with zero mutexes, zero `Cursor::probe`/`Misses::judge`, and zero `resume::Reader`/`Record` state, rechecking the committed cursor after clearing/rearming the pending notification and before parking so no final frame can be stranded; if eviction overtakes a lagging reader's cursor, or a viewer seeks/holds non-live ranges/hits a route switch, that reader deopts cleanly to the existing `resume::Subscriber` path.
3. Measure before and after on a quiet host with `just bench-profile instructions`, `just bench-profile lock`, and `just bench-fanout` across `chat`, `fanout`, and `video-heavy` at 1, 4, and 16 workers (both `tokio-workers` and `io-uring-workers`), and include a comparison row against the replica spike's per-track on-demand replication baseline ([moq-dev/moq#7533](https://github.com/moq-dev/moq/pull/7533)) so that deferred comparison is settled with numbers.
4. Gate criteria: must beat `main` decisively on `chat` and `fanout` at 4 and 16 workers (target: cut origin + futex share from ~88k to 102k down toward ~1k to 5k instr/frame) and must **not** regress `video-heavy` (low fan-out).
5. Record the numbers in [the epic README](/quest/0.24/relay-fast-path/README.md), update [SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) with any design refinements, and decide which remaining `m4/perf/` quests retire. On a win, narrow [Track lock passes](/quest/0.22.x/relay-track-lock.md) to bounded reads and its lost-group recheck, which the fast path doesn't cover.

Public API: none (spike). Wire: none.

## Required

- [Join wake](/quest/0.22.x/join-wake.md) - removes a cost the spike's baseline would otherwise include
- [Idle session polls](/quest/0.22.x/idle-session-polls.md) - removes a cost the spike's baseline would otherwise include

## Related

- [Track lock passes](/quest/0.22.x/relay-track-lock.md) - lock work on the pull path; a win here narrows it to bounded reads
