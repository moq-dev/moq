# Relay data-plane 10x to 100x fast path

## Goal

Cut `moq-relay`'s CPU instructions per delivered frame and byte by 10x to 100x toward the transport/crypto hardware floor (~1.5k to 3k instructions/frame for 300 B AEAD + QUIC + UDP, from today's ~164k to 219k at 8 workers and 427k+ kernel instructions alone at 16 workers), so a single relay core serves orders of magnitude more viewers and Gbps while preserving full wire compatibility with published MoQ drafts.

Non-goals: wire changes to `moq-lite-07-wip` (frozen for `0.22.0`); rotating track streams (dropped due to loss-case head-of-line blocking unless post-stack profiles prove per-group streams dominate); client/browser media latency; merge-queue policy changes.

## Plan

Baseline (2026-11-28, from [release-perf.md](/.github/release-perf.md), [relay-cpu-bisect.md](/.github/relay-cpu-bisect.md), [kio channel contention](/quest/m5/kio-channel-contention/README.md), and [relay-allocs](/quest/m4/perf/relay-allocs.md)):

| Layer | Current (`chat` / `fanout`, 8 tokio workers) | Target after this epic | Target after [AF_XDP QUIC](/quest/m5/quic-af-xdp.md) |
| --- | ---: | ---: | ---: |
| Origin (`moq_net::model`, locks, probes, `resume`) | 88.5k to 102.4k (47%) | ~0.5k to 1.5k | ~0.5k to 1.5k |
| Session (`lite`, `kio`, `boxed.rs`, `GroupServe`, allocs) | 49.5k to 66.1k (26 to 30%) | ~1.5k to 3k | ~1.5k to 3k |
| Transport (`kuic`, crypto, driver, UDP) | 49.8k to 51.0k (23 to 27%) | ~3k to 6k | ~1.0k to 2.0k |
| Total per delivered frame | 164k to 219k (427k+ kernel at 16w) | ~5k to 10k (~25x to 50x) | ~2k to 3.5k (~55x to 100x) |

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- Scope: ✅ target both `moq-relay`'s media data plane and developer feedback loops (rejected: relay only, dev loops only, client/browser latency, `quest` CLI, drop).
- Wire amortization: ✅ drop persistent rotating track streams for now; revisit `lite-08` wire amortization only if post-stack relay or browser `WebTransport` profiles prove per-group stream creation or `MAX_STREAMS` still dominates (rejected: keeping a measurement-only spike; designing rotating track streams in `lite-08`; adding wire amortization to `lite-07-wip`). Rotating streams introduce ~1 RTT of head-of-line blocking on packet loss, slab-pooled `kuic` makes 1-packet uni streams cheap (~200 to 500 instructions), and `moq-lite-07` already ships unreliable `DATAGRAMS` (`0x9`) with zero stream state and zero HoL blocking.
- Existing `relay-per-thread` conflict: ✅ supersede `quest/m5/kio-channel-contention/relay-per-thread.md` (deleted in this planning PR) behind the [SPMC fast-path spike](/quest/m4/relay-fast-path/spike.md) (rejected: keeping `relay-per-thread` as a competing spike; leaving existing perf quests untouched). Inter-worker `moq-lite` memory hops paid ~140k instructions/hop and `O(W^2)` announce memory.
- Unboxed concrete egress scope: ✅ cover `UringQuic`, `TokioQuic`, and `qmux` (WebSocket/TCP) in the concrete egress enum, keeping `Boxable` fallback for custom and IETF transports and per-viewer deopt to `resume::Subscriber` (rejected: QUIC only without `qmux`; `moq-uring` only).

Execution order:

1. [Spike](/quest/m4/relay-fast-path/spike.md) validates the lock-free SPMC fanout ring + live-edge fast path on `chat`, `fanout`, and `video-heavy` across 1, 4, and 16 workers (comparing against `main` and the replica spike baseline from [moq-dev/moq#7533](https://github.com/moq-dev/moq/pull/7533)) and decides which overlapping `m4/perf/` and `m5/kio-channel-contention/` quests retire.
2. [SPMC fanout](/quest/m4/relay-fast-path/spmc-fanout.md) lands the lock-free fanout ring and live-edge fast path with `kla` verification of deopt/promotion invariants.
3. [Unboxed egress](/quest/m4/relay-fast-path/unboxed-egress.md) lands pre-encoded wire group buffers, concrete `UringQuic`/`TokioQuic`/`qmux` egress, and one-shot complete-group push.
4. [Concrete AEAD, slab-pooled streams, and O(1) scheduler in kuic](/quest/m4/relay-fast-path/quic-engine.md) collapses the `kuic` crypto and stream-scheduler layer, followed by [moq-uring zero-copy RX and worker-fused TX](/quest/m4/relay-fast-path/uring-driver-fast-path.md) for the `io_uring` driver layer (independent of steps 2 and 3).
5. Once all children merge, this epic's closing PR runs the full end-to-end paired comparison (`just bench-profile instructions` + `just bench-runtime` + `just bench` across `chat`, `fanout`, `video`, and `video-heavy` at 1, 4, and 16 workers), retires any remaining superseded quests in [m4/perf](/quest/m4/perf/README.md), and records whether userspace crossed the <10k instr/frame threshold that unlocks [AF_XDP QUIC](/quest/m5/quic-af-xdp.md).

## Related

- [Perf questline](/quest/m4/perf/README.md) - incremental relay perf quests, some of which fold into or retire after this epic's spike
- [kio channel contention](/quest/m5/kio-channel-contention/README.md) - lock-wait baselines this epic builds on and supersedes `relay-per-thread` for
- [Opt-in Linux AF_XDP QUIC UMEM backend and multi-buffer VAES](/quest/m5/quic-af-xdp.md) - kernel-bypass follow-on once userspace drops below ~10k instr/frame
