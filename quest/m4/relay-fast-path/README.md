# Relay data-plane 10x to 100x fast path

## Goal

Cut `moq-relay`'s CPU instructions per delivered frame and byte by 10x to 100x toward the transport/crypto hardware floor (~1.5k to 3k instructions/frame for 300 B AEAD + QUIC + UDP, from today's ~164k to 219k at 8 workers and 427k+ kernel instructions alone at 16 workers), so a single relay core serves orders of magnitude more viewers and Gbps while preserving full wire compatibility with published MoQ drafts.

Non-goals: wire changes to `moq-lite-07-wip` (frozen for `0.22.0`); rotating track streams (dropped due to loss-case head-of-line blocking unless post-stack profiles prove per-group streams dominate); client/browser media latency; merge-queue policy changes.

## Plan

Baseline (2026-11-28, from [release-perf.md](/.github/release-perf.md), [relay-cpu-bisect.md](/.github/relay-cpu-bisect.md), and the former `kio-channel-contention` and `relay-allocs` baselines, deleted 2026-12-07 as superseded here):

| Layer | Current (`chat` / `fanout`, 8 tokio workers) | Target after this epic | Target after [AF_XDP QUIC](/quest/parked/quic-af-xdp.md) |
| --- | ---: | ---: | ---: |
| Origin (`moq_net::model`, locks, probes, `resume`) | 88.5k to 102.4k (47%) | ~0.5k to 1.5k (the spike reached 25k to 32k) | ~0.5k to 1.5k |
| Session (`lite`, `kio`, `boxed.rs`, `GroupServe`, allocs) | 49.5k to 66.1k (26 to 30%) | ~1.5k to 3k | ~1.5k to 3k |
| Transport (`kuic`, crypto, driver, UDP) | 49.8k to 51.0k (23 to 27%) | ~3k to 6k | ~1.0k to 2.0k |
| Total per delivered frame | 164k to 219k (427k+ kernel at 16w) | ~5k to 10k (~25x to 50x) | ~2k to 3.5k (~55x to 100x) |

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- Scope: ✅ target both `moq-relay`'s media data plane and developer feedback loops (rejected: relay only, dev loops only, client/browser latency, `quest` CLI, drop).
- Wire amortization: ✅ drop persistent rotating track streams for now; revisit `lite-08` wire amortization only if post-stack relay or browser `WebTransport` profiles prove per-group stream creation or `MAX_STREAMS` still dominates (rejected: keeping a measurement-only spike; designing rotating track streams in `lite-08`; adding wire amortization to `lite-07-wip`). Rotating streams introduce ~1 RTT of head-of-line blocking on packet loss, slab-pooled `kuic` makes 1-packet uni streams cheap (~200 to 500 instructions), and `moq-lite-07` already ships unreliable `DATAGRAMS` (`0x9`) with zero stream state and zero HoL blocking.
- Existing `relay-per-thread` conflict: ✅ supersede `quest/m5/kio-channel-contention/relay-per-thread.md` (deleted in this planning PR) behind the [SPMC fast-path spike](https://github.com/moq-dev/moq/pull/13172) (rejected: keeping `relay-per-thread` as a competing spike; leaving existing perf quests untouched). Inter-worker `moq-lite` memory hops paid ~140k instructions/hop and `O(W^2)` announce memory.
- Unboxed concrete egress scope: ✅ cover `UringQuic`, `TokioQuic`, and `qmux` (WebSocket/TCP) in the concrete egress enum, keeping `Boxable` fallback for custom and IETF transports and per-viewer deopt to `resume::Subscriber` (rejected: QUIC only without `qmux`; `moq-uring` only).

### Spike verdict

Decided 2026-12-22 (spike [moq-dev/moq#13172](https://github.com/moq-dev/moq/pull/13172), `quest advise` while the maintainer was away): ✅ build the ring, on the track a plain cursor reads (rejected: waiting for [one logical track per front](https://github.com/moq-dev/moq/pull/13065), which may change or stall; tuning the pull path instead).

`main` at `111a95edc1` against the prototype at `8796a78f1a`, on `azure-arm` (64 Neoverse-V3 cores, relay pinned to 16 and generator to 16 others). Thousands of instructions per delivered frame, user and kernel, `just bench-profile instructions`, median of three interleaved rounds:

| | 1 worker | 4 workers | 16 workers |
| --- | ---: | ---: | ---: |
| `chat`, tokio | 148 to 110 (-26%) | 159 to 110 (-31%) | 232 to 125 (-46%) |
| `chat`, io_uring | 148 to 108 (-27%) | 177 to 126 (-29%) | 233 to 129 (-45%) |
| `fanout`, tokio | 148 to 113 (-24%) | 167 to 116 (-30%) | 254 to 151 (-41%) |
| `fanout`, io_uring | 178 to 117 (-34%) | 175 to 109 (-38%) | 247 to 140 (-43%) |
| `video-heavy`, tokio | 65 to 66 | 70 to 70 | 78 to 78 |
| `video-heavy`, io_uring | 65 to 64 | 67 to 68 | 74 to 75 |

`chat` on tokio by layer:

| | 4 workers | 16 workers |
| --- | ---: | ---: |
| Model | 58 to 25 | 85 to 28 |
| Futex | 5.1 to 0.6 | 24 to 3.6 |
| Session | 38 to 33 | 44 to 34 |
| Relay cores | 1.12 to 0.76 | 2.77 to 1.22 |
| Voluntary context switches per second | 21k to 2k | 149k to 16k |
| p50 latency | 20 to 13 ms | 18 to 11 ms |
| Relay RSS | 365 to 364 MB | 390 to 396 MB |

- The gain is real but far short of the 1k to 5k origin target. Of the 25k model instructions left at 4 workers, about 13.5k folds the reader's old records in batches of 64, 6k reads each group's own stream, and 3k is the ring.
- Waking less often is not where the gain comes from. Holding a session poll's wakes on `main`, with no ring, left `chat` at 159k at 4 workers. Its two 16-worker rounds read 166k and 231k, so that one is inconclusive.
- `just bench-fanout`, `session` on `moq-lite-07`, 1 / 64 / 512 viewers: 256k / 128k / 154k to 216k / 104k / 105k. The prototype joins only on lite-07, so lite-06 is unchanged.
- [moq-dev/moq#13049](https://github.com/moq-dev/moq/pull/13049), [#13068](https://github.com/moq-dev/moq/pull/13068), [#13051](https://github.com/moq-dev/moq/pull/13051) and [#13043](https://github.com/moq-dev/moq/pull/13043) did not close the gap: from `e1ce0fc6b3` to `111a95edc1`, `chat` fell from 179k to 159k at 4 workers and 250k to 231k at 16.
- Host load ran from 8 to 83, highest on `video-heavy`, from other work and the bench itself. Most cells' three rounds sat within 5% of each other; `fanout` at 16 workers and `video-heavy` on io_uring ranged up to 12%. Cores and latency were read under the profiler, so take them as direction, not size.
- The prototype handles only new groups and skips on one lite-07 live range. A route switch, subscription update, drop, late or replaced group, track end, or a group waiting for stream credit sends its reader to the general path, and it rejoins later. It checks max-age only by the group's own expiry, still counts stats per group, and never evicts from its log. Handling these should not eat the gain: with every reader leaving on every group, `chat` still cost no more than `main` (154k against 160k at 4 workers, 193k against 230k at 16, one round). Eviction and max-age add work per group that nothing here measured.
- All 5,425 `moq-net` tests pass on the prototype. `loom` runs its log over every interleaving within a preemption bound, and six seeded broken variants each fail.
- Not measured: futex wait time, since `just bench-profile lock` needs a `perf_event_paranoid` this host does not allow. p99 latency says nothing, since it covers the ramp: about 1.2 s on both sides.

Against the [replica spike](https://github.com/moq-dev/moq/pull/7533), each beside its own `main` on its own host, so compare the changes and not the values:

| | Replica per worker | Ring |
| --- | ---: | ---: |
| `chat`, 16 workers, relay cores | 9.5 to 2.2 | 2.77 to 1.22 |
| `chat`, 16 workers, p50 | 34 to 18 ms | 18 to 11 ms |
| `fanout`, 16 workers, relay cores | 0.45 to 0.16 | 0.08 to 0.05 |
| `video-heavy`, 4 and 16 workers, user instructions | +73 to +78% | user and kernel within about 1% |
| `video-heavy`, 4 and 16 workers, memory | +18 to +28% | within 2% |

The ring gets most of the high fan-out gain and none of the low fan-out loss, so replicas stay dropped.

No quest in [m4/perf](/quest/m4/perf/README.md) retires in full. The ring covers only the per-reader cost of a delivered group, which left [Mesh session cost](/quest/m4/perf/mesh-session-cost.md).

### Execution order


1. ✅ [Spike](https://github.com/moq-dev/moq/pull/13172): yes for tracks with many live readers, neutral for few. See [Spike verdict](#spike-verdict).
2. [SPMC fanout](/quest/m4/relay-fast-path/spmc-fanout.md) lands the lock-free fanout ring and live-edge fast path with `klaw` verification of deopt/promotion invariants.
3. [Unboxed egress](/quest/m4/relay-fast-path/unboxed-egress.md) lands pre-encoded wire group buffers, concrete `UringQuic`/`TokioQuic`/`qmux` egress, and one-shot complete-group push.
4. [Slab-pooled zero-copy kuic](/quest/m4/relay-fast-path/quic-engine.md) collapses the QUIC, crypto, and `io_uring` driver layer (independent of steps 2 and 3).
5. Once all children merge, this epic's closing PR runs the full end-to-end paired comparison (`just bench-profile instructions` + `just bench-runtime` + `just bench-relay` across `chat`, `fanout`, `video`, and `video-heavy` at 1, 4, and 16 workers), retires any remaining superseded quests in [m4/perf](/quest/m4/perf/README.md), and records whether userspace crossed the <10k instr/frame threshold that unlocks [AF_XDP QUIC](/quest/parked/quic-af-xdp.md).

## Related

- [Perf questline](/quest/m4/perf/README.md) - incremental relay perf quests, which this epic's spike left standing
- [Opt-in Linux AF_XDP QUIC UMEM backend and multi-buffer VAES](/quest/parked/quic-af-xdp.md) - kernel-bypass follow-on once userspace drops below ~10k instr/frame
