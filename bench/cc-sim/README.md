# Congestion control under bufferbloat

A deterministic simulator comparing congestion control across QUIC stacks on the same virtual clock and the same drop-tail bottleneck, with no random loss: every drop is a full queue's.

```sh
just bench-cc
```

This runs `cargo run --release --locked --manifest-path bench/cc-sim/Cargo.toml -- --readme bench/cc-sim/README.md`, which rewrites the scorecard below. It runs in seconds. It is on demand only: no `just check`, `just ci`, merge queue, or Nightly job builds it.

## Stacks

| Stack | Version | Controllers |
|---|---|---|
| kuic | this checkout (`rs/kuic`, `rs/kongest`) | KBR (MoQ's default), KBR with native probing, KBR with the app-limited ProbeRTT skip off, KBR with the aged estimate off, BBR3 (`bbr`, KBR without its RTT step-down), CUBIC |
| moq-noq-proto | `=1.3.5`, what moq 0.21 shipped | BBR3, CUBIC |
| quinn-proto | `=0.11.19` | CUBIC, BBRv1 |

- The crate has its own `[workspace]` and `Cargo.lock` (seeded from the root lock, so shared dependencies match what kuic ships), so the external stacks never reach the root `Cargo.lock`, `rs/Cargo.nix`, `workspace-hack`, or `cargo-deny`.
- The kuic ablations are setters on `kongest::bbr3::Config::kbr()` behind kongest's private `_ablation` feature, which only this crate and kuic's own tests and benches enable (for the Nightly guards in `rs/kuic/src/tests/probe.rs`). Production builds compile it out, and it stays outside `just api-diff`. BBR3 is `kongest::bbr3::Config::default()`.
- moq-noq-proto's BBR3 and quinn-proto's BBRv1 draw their probe randomness from thread entropy, and neither crate lets a caller seed it. `src/vendor/` holds copies of just those two controller modules, changed only to take a seed and to report their bandwidth estimate and ProbeRTT entries (each file's header lists the changes). The rest of each stack is the published crate. The copies stay frozen at those pinned versions, so the recurring vendor sync does not track their upstreams.
- Cloudflare quiche is left out ([moq-dev/moq#10983](https://github.com/moq-dev/moq/issues/10983)): it reads the host clock inside `recv`, `send`, and `on_timeout`, so running it on the virtual clock means vendoring and patching the whole crate plus BoringSSL for a local benchmark.

## Simulation

- **Clock**: virtual. A run reads the host clock once as its epoch, and every stack sees that epoch plus virtual time (mapped onto `kio::clock::Instant` for kuic). Each connection asserts that its handshake over the idle path measured the configured round trip, to within 50 ms of ACK delay.
- **Path**: client-to-server datagrams of every flow share one `kuic::sim::Link` with a drop-tail `Bottleneck` FIFO, then the one-way latency. Server-to-client datagrams take only the latency. `loss` is 0 everywhere. In the ECN table the queue marks CE once half full, and the mark reaches each stack's receive-side ECN codepoint.
- **Common settings**: a 1200-byte path MTU with MTU discovery off, one datagram per transmit (no GSO batches), and 64 MiB stream and connection windows, so flow control never limits congestion control. Each flow finishes its handshake before its workload starts. The competing upload in coexistence rows is always kuic CUBIC.
- **Determinism**: every endpoint, connection, and controller draws from the run's seed. The certificate is Ed25519, whose signatures have a fixed size, so every handshake has the same datagram sizes. Before the scorecard, `cc-sim` runs each variant's simulcast scenario twice on one seed and fails unless both runs match exactly. Each table is the mean over seeds 1-3.
- **Lost connections**: a cell reading `lost k/3` names the stack that closed its connection, and why, in k of the three seeds. See [moq-dev/moq#10984](https://github.com/moq-dev/moq/issues/10984) for the `too many gaps` closes.

## Notes for release notes

Headline metrics as of the commit that last refreshed the scorecard:

- Bulk from 4x BDP up: kuic KBR's p95 queueing delay stays near one RTT of the path (28, 43, 89, and 175 ms at 20, 40, 100, and 200 ms), where CUBIC (every stack) fills the queue, up to 12.8 s at 64x BDP and 200 ms. Since adaptive ACK frequency, it sits up to 8 ms past one RTT at 20 and 40 ms ([moq-dev/moq#12375](https://github.com/moq-dev/moq/issues/12375)).
- Capacity step from 4 to 1 Mbit/s: kuic KBR drains the queue in 1.81 s (p95 48 ms), where kuic BBR3, KBR without its RTT step-down, takes 7.09 s (p95 352 ms) and noq 1.3.5 BBR3 3.5 s (p95 306 ms). This is one drop size at one fixed instant: where a drop lands in the probe cycle matters, and in kongest's own simulator KBR's estimate took up to 6.5 s to follow a drop to a quarter and about 11 s to a tenth ([moq-dev/moq#13929](https://github.com/moq-dev/moq/issues/13929)).
- App-limited live media at 2.5 and 4 Mbit/s: kuic KBR enters no ProbeRTT and keeps p99 frame delay at the baseline. With the skip off it enters 5.7-6, with a max frame delay of 339 and 181 ms against KBR's 187 and 139. noq 1.3.5 BBR3 enters 9-11, with a higher p99 and max frame delay.
- The control beside a CUBIC upload: kuic KBR still enters ProbeRTT (4.3 entries over 60 s), so the skip holds only without a standing queue.
- Simulcast step-down, alone: kuic KBR picks a rung the path carries 1.37 s after the drop to 500 kbit/s, where kuic BBR3 takes 14.5 s and noq 1.3.5 BBR3 16 s (quinn BBRv1 mostly never does). With native probing, KBR climbs back to the top rung 1.37 s after the path returns. kuic and noq BBR3 without probing stay on the low rung. quinn BBRv1 never recovers in the usual sense: in two of three seeds its estimate climbs back to the top rung while the path still carries only 500 kbit/s, and it misses the deadline on half its frames.

## Audit

What the scorecard turned up in kuic and kongest, and what became of it. Before is the scorecard as KBR landed ([moq-dev/moq#11074](https://github.com/moq-dev/moq/pull/11074)), then `main` before the fix, then after it.

- **KBR's drain after a capacity drop regressed, now fixed in part**: 1.74 s (p95 44 ms), then 3.59 s (p95 54 ms), then 2.40 s (p95 49 ms). Bisected to adaptive ACK frequency ([moq-dev/moq#11325](https://github.com/moq-dev/moq/pull/11325)), whose delayed-ACK offload budget widens every inflight target. That exposed a KBR gap: after its cut bounds `BBR.bw`, ProbeBW_DOWN still ended at the BDP of the stale pre-drop `BBR.max_bw`, so Down stopped draining well above the new path's BDP. Down now ends at the BDP of the lower of `max_bw` and the cut, `bw_delay`. The rest of the gap is the wider offload budget itself ([moq-dev/moq#12375](https://github.com/moq-dev/moq/issues/12375)). The fix costs some share beside a CUBIC upload, since a tentative cut drains harder before its verification lifts it: 0.35 to 0.34.
- **Bulk queueing delay rose with adaptive ACK frequency**: at 4x BDP and deeper, p95 went from 20 to 28 ms at 20 ms RTT and from 36 to 43 ms at 40 ms. This is the same offload budget. It's a trade between ACK load and queueing delay, so it's left to [moq-dev/moq#12375](https://github.com/moq-dev/moq/issues/12375).
- **Lossless step-down lag ([moq-dev/moq#11016](https://github.com/moq-dev/moq/issues/11016))**: KBR now cuts after one steady standing-queue round, reducing the capacity-step row from 2.40 s to 1.81 s. The detector ignores the trailing feedback round of its own ProbeBW_UP queue. Letting outstanding feedback cancel premature probe backoff brought the Nightly `simulcast_reopens_top_rung` mean from 5.6 s to 4.875 s across eight seeds, within its 5.0 s budget. The prior browser A/V row (`just test audio-quality --av --profiles av-bloat --codecs opus`) remains 4.8 s to downgrade, so Chrome-only signals do not yet demonstrate the issue's one-round-trip goal. [Track simulcast recovery and browser playback separately](https://github.com/moq-dev/moq/issues/12797).
- **Simulcast step-down beside a CUBIC upload**: KBR went from 6.9 s to 9.20 s and BBR3 from 6.0 s to 6.87 s. Both settle with estimates near the 1 Mbit/s rung's hysteresis line, so per-seed times swing on a few percent of estimate. KBR's step-down stands down beside loss-based traffic by design. Kept.
- **Share beside a CUBIC upload**: kuic KBR and BBR3 keep 0.34-0.35, against noq 1.3.5 BBR3's 0.41. The ablations don't move it, so it's BBR3's own draft-07 behavior in a 4x BDP queue. Kept.
- **The five unmeasured BBR3 choices** in [`rs/kuic/README.md`](/rs/kuic/README.md) (when ProbeBW_UP and DOWN end, the minimum loss events per round, the initial window, clamping samples by receive timestamps, and a CE ratio): no row exposes a gap that points at one. KBR never fills the ECN table's queue to its marking threshold, and no row negotiates receive timestamps.
- **`just bench-cc` itself**: it failed on `--locked`, because its lockfile had drifted from the workspace's manifests. The lockfile is refreshed, and [moq-dev/moq#12376](https://github.com/moq-dev/moq/issues/12376) tracks a check that would catch the drift.

Nightly `just rs quic-sim` guards two of these wins without the external stacks: `tests::probe::borderline_skips_probe_rtt` (KBR against KBR entering every due ProbeRTT) and `tests::probe::simulcast_reopens_top_rung` (probing against no target, on this table's ladder and path).

## Scorecard

<!-- cc-sim results begin -->

Seeds 1, 2, 3, each table the mean over them. Times are virtual. Delays are the bottleneck's queueing delay unless a table says frame delay.

### Bulk bufferbloat matrix

A 30-second bulk upload over a 4 Mbit/s drop-tail bottleneck, measured after 5 s of warmup. Each cell: utilization (the bytes the flow carried through the bottleneck after warmup, over its capacity) · queueing delay p50/p95/p99 · tail drops over the whole run.

#### 20 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 98% · 2/16/19 ms · 262 | 99% · 9/28/31 ms · 0 | 99% · 9/28/31 ms · 0 | 99% · 9/28/31 ms · 0 |
| kuic KBR, ProbeRTT skip off | 98% · 2/16/19 ms · 266 | 98% · 9/28/31 ms · 0 | 98% · 9/28/31 ms · 0 | 98% · 9/28/31 ms · 0 |
| kuic KBR, aged estimate off | 98% · 2/16/19 ms · 262 | 99% · 9/28/31 ms · 0 | 99% · 9/28/31 ms · 0 | 99% · 9/28/31 ms · 0 |
| kuic BBR3 | 98% · 2/16/19 ms · 262 | 99% · 9/28/31 ms · 0 | 99% · 9/28/31 ms · 0 | 99% · 9/28/31 ms · 0 |
| kuic CUBIC | 98% · 9/18/18 ms · 102 | 100% · 62/76/78 ms · 71 | 100% · 269/315/319 ms · 233 | 100% · 1183/1278/1279 ms · 959 |
| noq 1.3.5 BBR3 | 97% · 6/18/18 ms · 338 | 98% · 7/21/24 ms · 0 | 98% · 7/21/24 ms · 0 | 98% · 7/21/24 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 14/18/18 ms · 88 | 100% · 70/78/78 ms · 80 | 100% · 273/316/318 ms · 241 | 100% · 1180/1278/1278 ms · 957 |
| quinn 0.11 CUBIC | 100% · 14/18/18 ms · 89 | 100% · 68/78/78 ms · 79 | 100% · 273/316/318 ms · 238 | 100% · 1182/1278/1278 ms · 954 |
| quinn 0.11 BBRv1 | 99% · 16/18/18 ms · 2210 | 99% · 23/26/26 ms · 159 | 99% · 23/26/26 ms · 59 | 99% · 23/26/26 ms · 0 |

#### 40 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 98% · 0/37/39 ms · 54 | 98% · 2/43/48 ms · 0 | 98% · 2/43/48 ms · 0 | 98% · 2/43/48 ms · 0 |
| kuic KBR, ProbeRTT skip off | 97% · 0/37/39 ms · 53 | 98% · 3/44/49 ms · 0 | 98% · 3/44/49 ms · 0 | 98% · 3/44/49 ms · 0 |
| kuic KBR, aged estimate off | 98% · 0/37/39 ms · 54 | 98% · 2/43/48 ms · 0 | 98% · 2/43/48 ms · 0 | 98% · 2/43/48 ms · 0 |
| kuic BBR3 | 98% · 0/37/39 ms · 54 | 98% · 2/43/48 ms · 0 | 98% · 2/43/48 ms · 0 | 98% · 2/43/48 ms · 0 |
| kuic CUBIC | 100% · 25/38/39 ms · 70 | 100% · 129/154/158 ms · 138 | 100% · 558/636/639 ms · 497 | 100% · 2353/2559/2560 ms · 2001 |
| noq 1.3.5 BBR3 | 97% · 2/35/39 ms · 9 | 97% · 2/35/39 ms · 0 | 97% · 2/35/39 ms · 0 | 97% · 2/35/39 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 32/39/39 ms · 79 | 100% · 130/157/159 ms · 143 | 100% · 562/637/639 ms · 504 | 100% · 2341/2560/2560 ms · 2017 |
| quinn 0.11 CUBIC | 100% · 30/39/39 ms · 70 | 100% · 130/157/159 ms · 143 | 100% · 562/637/639 ms · 499 | 100% · 2387/2560/2560 ms · 1968 |
| quinn 0.11 BBRv1 | 99% · 37/39/39 ms · 966 | 99% · 44/46/46 ms · 120 | 99% · 44/46/46 ms · 0 | 99% · 44/46/46 ms · 0 |

#### 100 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 98% · 2/97/99 ms · 65 | 98% · 2/89/102 ms · 0 | 98% · 2/89/102 ms · 0 | 98% · 2/89/102 ms · 0 |
| kuic KBR, ProbeRTT skip off | 98% · 2/97/99 ms · 65 | 97% · 0/88/99 ms · 0 | 97% · 0/88/99 ms · 0 | 97% · 0/88/99 ms · 0 |
| kuic KBR, aged estimate off | 98% · 2/97/99 ms · 65 | 98% · 2/89/102 ms · 0 | 98% · 2/89/102 ms · 0 | 98% · 2/89/102 ms · 0 |
| kuic BBR3 | 98% · 2/97/99 ms · 65 | 98% · 2/89/102 ms · 0 | 98% · 2/89/102 ms · 0 | 98% · 2/89/102 ms · 0 |
| kuic CUBIC | 100% · 68/94/98 ms · 140 | 100% · 333/396/399 ms · 357 | 100% · 1545/1599/1600 ms · 1261 | 100% · 6333/6400/6400 ms · 4389 |
| noq 1.3.5 BBR3 | 96% · 0/75/89 ms · 11 | 96% · 0/75/89 ms · 0 | 96% · 0/75/89 ms · 0 | 96% · 0/75/89 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 70/97/99 ms · 143 | 100% · 344/397/399 ms · 364 | 100% · 1376/1599/1599 ms · 1263 | lost 3/3: noq 1.3.5 CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| quinn 0.11 CUBIC | 100% · 70/97/99 ms · 143 | 100% · 344/397/399 ms · 361 | 100% · 1549/1599/1599 ms · 1252 | lost 3/3: quinn 0.11 CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| quinn 0.11 BBRv1 | 100% · 98/99/99 ms · 7687 | 99% · 106/198/198 ms · 202 | 99% · 106/198/198 ms · 0 | 99% · 106/198/198 ms · 0 |

#### 200 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 98% · 57/190/196 ms · 43 | 98% · 46/175/186 ms · 0 | 98% · 46/175/186 ms · 0 | 98% · 46/175/186 ms · 0 |
| kuic KBR, ProbeRTT skip off | 97% · 45/188/195 ms · 43 | 97% · 24/173/186 ms · 0 | 97% · 24/173/186 ms · 0 | 97% · 24/173/186 ms · 0 |
| kuic KBR, aged estimate off | 98% · 57/190/196 ms · 43 | 98% · 46/175/186 ms · 0 | 98% · 46/175/186 ms · 0 | 98% · 46/175/186 ms · 0 |
| kuic BBR3 | 98% · 57/190/196 ms · 43 | 98% · 46/175/186 ms · 0 | 98% · 46/175/186 ms · 0 | 98% · 46/175/186 ms · 0 |
| kuic CUBIC | 100% · 141/196/199 ms · 282 | 100% · 692/797/799 ms · 725 | 100% · 3174/3200/3200 ms · 2665 | 100% · 11706/12799/12799 ms · 5419 |
| noq 1.3.5 BBR3 | 96% · 3/164/178 ms · 17 | 96% · 3/164/178 ms · 0 | 96% · 3/164/178 ms · 0 | 96% · 3/164/178 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 148/196/198 ms · 287 | 100% · 693/798/798 ms · 728 | 100% · 3188/3200/3200 ms · 2685 | 100% · 11690/12798/12798 ms · 5420 |
| quinn 0.11 CUBIC | 100% · 146/196/198 ms · 283 | 100% · 694/798/798 ms · 723 | 100% · 3146/3200/3200 ms · 2606 | 100% · 11711/12798/12798 ms · 5419 |
| quinn 0.11 BBRv1 | 99% · 196/198/198 ms · 1929 | 99% · 203/206/206 ms · 1255 | 99% · 204/266/266 ms · 0 | 99% · 204/266/266 ms · 0 |

### Capacity step

A bulk upload at 40 ms RTT over a 4x BDP (80 KB) queue stepping 4 -> 1 -> 4 Mbit/s every 10 s. Down: from the drop until the queueing delay, averaged over 500 ms, is back within one RTT. Up: from the rise until the flow carries 85% of 4 Mbit/s through the bottleneck over 500 ms.

| Stack | Down | Up | Delay p95 (ms) |
|---|---|---|---|
| kuic KBR | 1.81 s | 0.65 s | 48 |
| kuic KBR, ProbeRTT skip off | 2.40 s | 0.36 s | 51 |
| kuic KBR, aged estimate off | 1.81 s | 0.65 s | 48 |
| kuic BBR3 | 7.09 s | 0.53 s | 352 |
| kuic CUBIC | stuck | 1.07 s | 592 |
| noq 1.3.5 BBR3 | 3.53 s | 1.07 s | 306 |
| noq 1.3.5 CUBIC | stuck | 0.45 s | 622 |
| quinn 0.11 CUBIC | stuck | 0.41 s | 613 |
| quinn 0.11 BBRv1 | stuck | 0.43 s | 306 |

### Coexistence with a CUBIC upload

Each stack's bulk upload beside a kuic CUBIC upload at 40 ms RTT over a 4 Mbit/s 4x BDP queue for 30 s. Share: the stack's part of the bytes both carried through the bottleneck after warmup (0.5 is fair).

| Stack | Share | Utilization · delay p50/p95/p99 · drops |
|---|---|---|
| kuic KBR | 0.35 | 35% · 125/153/158 ms · 125 |
| kuic KBR, ProbeRTT skip off | 0.35 | 35% · 125/153/158 ms · 125 |
| kuic KBR, aged estimate off | 0.35 | 35% · 125/153/158 ms · 125 |
| kuic BBR3 | 0.30 | 30% · 130/154/158 ms · 126 |
| kuic CUBIC | 0.51 | 51% · 135/154/158 ms · 150 |
| noq 1.3.5 BBR3 | 0.43 | 43% · 135/155/159 ms · 141 |
| noq 1.3.5 CUBIC | 0.59 | 59% · 141/155/158 ms · 160 |
| quinn 0.11 CUBIC | 0.51 | 51% · 133/153/157 ms · 162 |
| quinn 0.11 BBRv1 | 0.49 | 49% · 135/150/157 ms · 152 |

### ECN

A bulk upload at 40 ms RTT over a 4 Mbit/s 16x BDP queue that marks CE once half full, forwarded into each stack's receive-side ECN codepoint. Every stack here reads it.

| Stack | Utilization · delay p50/p95/p99 · drops | CE marks |
|---|---|---|
| kuic KBR | 98% · 2/43/48 ms · 0 | 0 |
| kuic KBR, ProbeRTT skip off | 98% · 3/44/49 ms · 0 | 0 |
| kuic KBR, aged estimate off | 98% · 2/43/48 ms · 0 | 0 |
| kuic BBR3 | 98% · 2/43/48 ms · 0 | 0 |
| kuic CUBIC | 100% · 265/315/324 ms · 17 | 909 |
| noq 1.3.5 BBR3 | 97% · 2/35/39 ms · 0 | 0 |
| noq 1.3.5 CUBIC | 100% · 270/320/327 ms · 17 | 1155 |
| quinn 0.11 CUBIC | 100% · 270/320/327 ms · 17 | 1162 |
| quinn 0.11 BBRv1 | 99% · 44/46/46 ms · 0 | 58 |

### App-limited live media (ProbeRTT skip)

A 2 Mbit/s 30 fps stream with a 50 KB keyframe every 2 s, one stream per group, for 60 s at 40 ms RTT over a 16x BDP queue. Frame delay runs from the write until the server read the frame's last byte, over the frames that arrived; late frames missed the 400 ms deadline or never arrived, dropped when their group was reset 1 s after its last frame. Standing queue: the median over each second after warmup of the least queueing delay any packet met. The control shares the queue with a CUBIC upload, so kuic KBR must still enter ProbeRTT.

#### 2.5 Mbit/s

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic KBR | 45 | 185 | 187 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic KBR, ProbeRTT skip off | 45 | 233 | 339 | 0.0 (0.0 dropped) / 1801 | 5.7 | 0 |
| kuic KBR, aged estimate off | 45 | 185 | 187 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic BBR3 | 45 | 185 | 187 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic CUBIC | 45 | 184 | 195 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| noq 1.3.5 BBR3 | 45 | 258 | 324 | 0.0 (0.0 dropped) / 1801 | 9.3 | 0 |
| noq 1.3.5 CUBIC | 45 | 184 | 198 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 CUBIC | 45 | 184 | 198 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 BBRv1 | 45 | 184 | 184 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |

#### 4 Mbit/s

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic KBR | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic KBR, ProbeRTT skip off | 36 | 123 | 181 | 0.0 (0.0 dropped) / 1801 | 6.0 | 0 |
| kuic KBR, aged estimate off | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic BBR3 | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic CUBIC | 36 | 123 | 145 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| noq 1.3.5 BBR3 | 36 | 123 | 249 | 0.0 (0.0 dropped) / 1801 | 11.0 | 0 |
| noq 1.3.5 CUBIC | 36 | 123 | 152 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 CUBIC | 36 | 123 | 149 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 BBRv1 | 36 | 123 | 123 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |

#### 4 Mbit/s beside a CUBIC upload (control)

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic KBR | 1490 | 2688 | 3309 | 1789.0 (691.7 dropped) / 1801 | 4.7 | 499 |
| kuic KBR, ProbeRTT skip off | 1490 | 2688 | 3309 | 1789.0 (691.7 dropped) / 1801 | 4.7 | 499 |
| kuic KBR, aged estimate off | 1490 | 2688 | 3309 | 1789.0 (691.7 dropped) / 1801 | 4.7 | 499 |
| kuic BBR3 | 1490 | 2688 | 3309 | 1789.0 (691.7 dropped) / 1801 | 4.7 | 499 |
| kuic CUBIC | 1466 | 2532 | 2694 | 1785.0 (524.7 dropped) / 1801 | N/A | 534 |
| noq 1.3.5 BBR3 | 1688 | 2650 | 3281 | 1790.0 (866.7 dropped) / 1801 | 9.3 | 504 |
| noq 1.3.5 CUBIC | 1164 | 2375 | 2635 | 1784.7 (256.7 dropped) / 1801 | N/A | 539 |
| quinn 0.11 CUBIC | 1437 | 2518 | 2682 | 1783.3 (506.0 dropped) / 1801 | N/A | 538 |
| quinn 0.11 BBRv1 | 1659 | 2942 | 3099 | 1766.3 (1012.7 dropped) / 1801 | 4.7 | 524 |

### Simulcast rendition recovery (probing)

A 30 fps sender holds the top rung through the first 5 s, then picks a rung of 250 kbit/s, 1, 2.5, or 4 Mbit/s every 500 ms: the highest the stack's bandwidth estimate covers, stepping down only below 85% of the current rung. Stacks without an estimate follow the congestion window over the RTT, marked `cwnd/RTT`. The 4 Mbit/s path at 40 ms RTT, over a 4x BDP (80 KB) queue, drops to 500 kbit/s after 10 s and returns after 30 s; the run ends at 50 s. Down: until the sender picks a rung the path carries. Up: until it picks the top rung again, or `early` when it was already back on the top rung at the last pick before the path returned. Overhead: native probe bytes per media byte.

#### Alone

| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |
|---|---|---|---|---|---|---|---|
| kuic KBR | estimate | 1.37 s | stuck | 0.0% | 474 | 79.7 (61.0 dropped) / 1501 | N/A |
| kuic KBR + probe | estimate | 1.37 s | 1.37 s | 1.0% | 966 | 317.7 (64.0 dropped) / 1501 | N/A |
| kuic KBR, ProbeRTT skip off | estimate | 1.53 s | stuck | 0.0% | 574 | 132.3 (66.0 dropped) / 1501 | N/A |
| kuic KBR, aged estimate off | estimate | 1.37 s | stuck | 0.0% | 474 | 79.7 (61.0 dropped) / 1501 | N/A |
| kuic BBR3 | estimate | 14.53 s | stuck | 0.0% | 2536 | 499.3 (409.3 dropped) / 1501 | N/A |
| kuic CUBIC | cwnd/RTT | 1.53 s | 2.53 s | 0.0% | 2952 | 567.7 (159.0 dropped) / 1501 | N/A |
| noq 1.3.5 BBR3 | estimate | 16.03 s | stuck | N/A | 2708 | 665.0 (447.3 dropped) / 1501 | N/A |
| noq 1.3.5 CUBIC | cwnd/RTT | 1.53 s | 2.03 s | N/A | 2519 | 567.0 (179.7 dropped) / 1501 | N/A |
| quinn 0.11 CUBIC | cwnd/RTT | 1.37 s | 1.70 s | N/A | 2626 | 616.7 (134.0 dropped) / 1501 | N/A |
| quinn 0.11 BBRv1 | estimate | 0.03 s (2/3 stuck) | 2/3 early, 1/3 stuck | N/A | 2037 | 784.3 (379.0 dropped) / 1501 | N/A |

#### Beside a CUBIC upload

| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |
|---|---|---|---|---|---|---|---|
| kuic KBR | estimate | 9.20 s | stuck | 0.0% | 3415 | 945.0 (599.0 dropped) / 1501 | 0.85 |
| kuic KBR + probe | estimate | 9.20 s | stuck | 0.6% | 3415 | 945.0 (599.0 dropped) / 1501 | 0.85 |
| kuic KBR, ProbeRTT skip off | estimate | 9.20 s | stuck | 0.0% | 3415 | 945.0 (599.0 dropped) / 1501 | 0.85 |
| kuic KBR, aged estimate off | estimate | 9.20 s | stuck | 0.0% | 3415 | 945.0 (599.0 dropped) / 1501 | 0.85 |
| kuic BBR3 | estimate | 6.87 s | stuck | 0.0% | 3295 | 967.7 (654.7 dropped) / 1501 | 0.86 |
| kuic CUBIC | cwnd/RTT | 1.37 s | stuck | 0.0% | 2993 | 1101.0 (301.3 dropped) / 1501 | 0.56 |
| noq 1.3.5 BBR3 | estimate | 15.53 s (2/3 stuck) | 2.53 s (2/3 stuck) | N/A | 3457 | 1186.3 (801.3 dropped) / 1501 | 0.62 |
| noq 1.3.5 CUBIC | cwnd/RTT | 1.03 s | 2.03 s (2/3 stuck) | N/A | 3071 | 1045.3 (248.3 dropped) / 1501 | 0.50 |
| quinn 0.11 CUBIC | cwnd/RTT | 1.20 s | stuck | N/A | 3174 | 887.0 (341.7 dropped) / 1501 | 0.65 |
| quinn 0.11 BBRv1 | estimate | stuck | early | N/A | 3116 | 1475.3 (1079.7 dropped) / 1501 | 0.39 |

<!-- cc-sim results end -->
