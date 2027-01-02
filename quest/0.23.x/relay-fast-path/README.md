# [M] Relay data-plane 10x to 100x fast path

## Goal

Cut `moq-relay`'s CPU instructions per delivered frame and byte by 10x to 100x toward the transport/crypto hardware floor (~1.5k to 3k instructions/frame for 300 B AEAD + QUIC + UDP, from today's ~164k to 219k at 8 workers and 427k+ kernel instructions alone at 16 workers), so a single relay core serves orders of magnitude more viewers and Gbps while preserving full wire compatibility with published MoQ drafts.

Non-goals: wire changes to `moq-lite-07-wip` (frozen for `0.22.0`); rotating track streams (dropped due to loss-case head-of-line blocking unless post-stack profiles prove per-group streams dominate); client/browser media latency; merge-queue policy changes.

## Plan

Baseline (2026-11-28, from [release-perf.md](/.github/release-perf.md), [relay-cpu-bisect.md](/.github/relay-cpu-bisect.md), and the former `kio-channel-contention` and `relay-allocs` baselines, deleted 2026-12-07 as superseded here):

| Layer | Current (`chat` / `fanout`, 8 tokio workers) | Target after this epic | Target after AF_XDP QUIC |
| --- | ---: | ---: | ---: |
| Origin (`moq_net::model`, locks, probes, `resume`) | 88.5k to 102.4k (47%) | ~0.5k to 1.5k | ~0.5k to 1.5k |
| Session (`lite`, `kio`, `boxed.rs`, `GroupServe`, allocs) | 49.5k to 66.1k (26 to 30%) | ~1.5k to 3k | ~1.5k to 3k |
| Transport (`kuic`, crypto, driver, UDP) | 49.8k to 51.0k (23 to 27%) | ~3k to 6k | ~1.0k to 2.0k |
| Total per delivered frame | 164k to 219k (427k+ kernel at 16w) | ~5k to 10k (~25x to 50x) | ~2k to 3.5k (~55x to 100x) |

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- Scope: ✅ target both `moq-relay`'s media data plane and developer feedback loops (rejected: relay only, dev loops only, client/browser latency, `quest` CLI, drop).
- Wire amortization: ✅ drop persistent rotating track streams for now; revisit `lite-08` wire amortization only if post-stack relay or browser `WebTransport` profiles prove per-group stream creation or `MAX_STREAMS` still dominates (rejected: keeping a measurement-only spike; designing rotating track streams in `lite-08`; adding wire amortization to `lite-07-wip`). Rotating streams introduce ~1 RTT of head-of-line blocking on packet loss, slab-pooled `kuic` makes 1-packet uni streams cheap (~200 to 500 instructions), and `moq-lite-07` already ships unreliable `DATAGRAMS` (`0x9`) with zero stream state and zero HoL blocking.
- Existing `relay-per-thread` conflict: ✅ supersede `quest/m5/kio-channel-contention/relay-per-thread.md` (deleted in this planning PR) behind the SPMC fast-path spike (rejected: keeping `relay-per-thread` as a competing spike; leaving existing perf quests untouched). Inter-worker `moq-lite` memory hops paid ~140k instructions/hop and `O(W^2)` announce memory.
- Unboxed concrete egress scope: ✅ cover `UringQuic`, `TokioQuic`, and `qmux` (WebSocket/TCP) in the concrete egress enum, keeping `Boxable` fallback for custom and IETF transports and per-viewer deopt to `resume::Subscriber` (rejected: QUIC only without `qmux`; `moq-uring` only).

Execution order:

1. Lock-free SPMC fanout and single-writer failover moved into `0.23` in [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md) ([`live_track` and `track_bridge`](/rattle/README.md)), deleting `resume::Reader` and replacing the former `spmc-fanout.md` spike.
2. [Unboxed egress](/quest/0.23.x/relay-fast-path/unboxed-egress.md) lands pre-encoded wire group buffers, concrete `UringQuic`/`TokioQuic`/`qmux` egress (building on [the unified sans-IO transport core in `kuic`](/quest/0.23.x/quic-sansio-driver.md)), and one-shot complete-group push.
3. Four parallel transport/crypto/driver quests (independent of steps 1 and 2, split from the former `[XL]` `quic-engine.md`) collapse the QUIC, crypto, and socket layer:
   - [Concrete 1-RTT AEAD cipher enum in kuic](/quest/0.23.x/relay-fast-path/kuic-concrete-cipher.md) (`[M]`)
   - [Slab-pooled QUIC streams and O(1) scheduler in kuic](/quest/0.23.x/relay-fast-path/kuic-slab-streams.md) (`[M]`)
   - [Zero-copy RX, cached send headers, and caller-owned TX buffers in moq-uring](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md) (`[M]`)
   - [Evaluate moq-tokio ingress contention and batched read_datagrams](/quest/0.23.x/relay-fast-path/tokio-ingress-contention.md) (`[S]`)
4. Once all children merge, run the paired end-to-end comparison (`just bench-profile instructions`, `just bench-runtime` and `just bench-relay` across `chat`, `fanout`, `video` and `video-heavy` at 1, 4 and 16 workers). Record whether userspace crossed the `<10k instr/frame` threshold gating [relay-af-xdp-spike.md](/quest/parked/rattle-native-exit/relay-af-xdp-spike.md). Separately rerun the uncapped bulk GSO video workload from step 3 on a single relay core. Verify transport saturation and report delivered throughput against the 15 to 40+ Gbps per core target.

## Related

- [Measure and cut relay per-connection idle RAM](/quest/0.23.x/relay-idle-connection-ram.md) - complementary relay memory reduction alongside this fast-path epic
- [Spike: AF_XDP kernel-bypass QUIC socket backend for moq-relay](/quest/parked/rattle-native-exit/relay-af-xdp-spike.md) - next step toward ~2k-3.5k instr/frame once userspace crosses <10k instr/frame and native Rattle `moq-relay` lands
