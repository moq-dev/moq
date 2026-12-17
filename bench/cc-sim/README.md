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
- The kuic ablations are setters on `kongest::bbr3::Config::kbr()` behind kongest's private `_ablation` feature, compiled out of every other build and outside `just api-diff`. BBR3 is `kongest::bbr3::Config::default()`.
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

- Bulk at every RTT and queue size from 4x BDP up: kuic KBR's p95 queueing delay stays within one RTT of the path, where CUBIC (every stack) fills the queue, up to 12.8 s at 64x BDP and 200 ms.
- Capacity step from 4 to 1 Mbit/s: kuic KBR drains the queue in 1.7 s (p95 44 ms), where kuic BBR3, KBR without its RTT step-down, takes 6.3 s (p95 296 ms).
- App-limited live media at 2.5 and 4 Mbit/s: kuic KBR enters no ProbeRTT and keeps p99 frame delay at the baseline; with the skip off it enters 5-6, and noq 1.3.5 BBR3 enters 9-11 with a higher p99 and max frame delay.
- The control beside a CUBIC upload: kuic KBR still enters ProbeRTT (4.3 entries over 60 s), so the skip holds only without a standing queue.
- Simulcast step-down, alone: kuic KBR picks a rung the path carries 2.0 s after the drop to 500 kbit/s, where kuic BBR3 takes 12.4 s and noq 1.3.5 BBR3 16 s (quinn BBRv1 mostly never does). With native probing, KBR climbs back to the top rung about 5 s after the path returns; kuic and noq BBR3 without probing stay on the low rung. quinn BBRv1 never recovers in the usual sense: in two of three seeds its estimate climbs back to the top rung while the path still carries only 500 kbit/s, and it misses the deadline on half its frames.
- Open gaps for the audit quest:
  - Beside a CUBIC upload, kuic KBR takes 8.4 s to step down where kuic BBR3 takes 2.4 s. Both sit on the bottom rung or one above it before the drop, their estimates within a few percent of the 1 Mbit/s rung's hysteresis line (106 KB/s): per seed, KBR took 0.03 / 18.5 / 6.5 s and BBR3 0.03 / 7.0 / 0.03 s, with KBR's estimate settling about 5% higher. Frame p99, late frames, and the competitor's share stay within a few percent.
  - kuic KBR and BBR3 keep about a third of the link beside a CUBIC upload (noq BBR3 keeps 0.43).

## Scorecard

<!-- cc-sim results begin -->

Seeds 1, 2, 3, each table the mean over them. Times are virtual. Delays are the bottleneck's queueing delay unless a table says frame delay.

### Bulk bufferbloat matrix

A 30-second bulk upload over a 4 Mbit/s drop-tail bottleneck, measured after 5 s of warmup. Each cell: utilization (the bytes the flow carried through the bottleneck after warmup, over its capacity) · queueing delay p50/p95/p99 · tail drops over the whole run.

#### 20 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 99% · 7/18/18 ms · 209 | 99% · 6/20/23 ms · 0 | 99% · 6/20/23 ms · 0 | 99% · 6/20/23 ms · 0 |
| kuic KBR, ProbeRTT skip off | 98% · 7/18/18 ms · 206 | 99% · 6/21/25 ms · 0 | 99% · 6/21/25 ms · 0 | 99% · 6/21/25 ms · 0 |
| kuic KBR, aged estimate off | 99% · 7/18/18 ms · 209 | 99% · 6/20/23 ms · 0 | 99% · 6/20/23 ms · 0 | 99% · 6/20/23 ms · 0 |
| kuic BBR3 | 99% · 7/18/18 ms · 209 | 99% · 6/20/23 ms · 0 | 99% · 6/20/23 ms · 0 | 99% · 6/20/23 ms · 0 |
| kuic CUBIC | 100% · 14/18/18 ms · 91 | 100% · 68/78/78 ms · 75 | 100% · 273/316/318 ms · 238 | 100% · 1185/1278/1279 ms · 956 |
| noq 1.3.5 BBR3 | 97% · 6/18/18 ms · 338 | 98% · 7/21/24 ms · 0 | 98% · 7/21/24 ms · 0 | 98% · 7/21/24 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 14/18/18 ms · 88 | 100% · 70/78/78 ms · 80 | 100% · 273/316/318 ms · 241 | 100% · 1180/1278/1278 ms · 957 |
| quinn 0.11 CUBIC | 100% · 14/18/18 ms · 89 | 100% · 68/78/78 ms · 79 | 100% · 273/316/318 ms · 238 | 100% · 1182/1278/1278 ms · 954 |
| quinn 0.11 BBRv1 | 99% · 16/18/18 ms · 2210 | 99% · 23/26/26 ms · 159 | 99% · 23/26/26 ms · 59 | 99% · 23/26/26 ms · 0 |

#### 40 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 98% · 3/39/39 ms · 105 | 98% · 1/36/39 ms · 0 | 98% · 1/36/39 ms · 0 | 98% · 1/36/39 ms · 0 |
| kuic KBR, ProbeRTT skip off | 98% · 4/39/39 ms · 105 | 98% · 1/35/39 ms · 0 | 98% · 1/35/39 ms · 0 | 98% · 1/35/39 ms · 0 |
| kuic KBR, aged estimate off | 98% · 3/39/39 ms · 105 | 98% · 1/36/39 ms · 0 | 98% · 1/36/39 ms · 0 | 98% · 1/36/39 ms · 0 |
| kuic BBR3 | 98% · 3/39/39 ms · 105 | 98% · 1/36/39 ms · 0 | 98% · 1/36/39 ms · 0 | 98% · 1/36/39 ms · 0 |
| kuic CUBIC | 100% · 30/39/39 ms · 75 | 100% · 130/157/159 ms · 140 | 100% · 563/637/639 ms · 504 | 100% · 2343/2560/2560 ms · 2016 |
| noq 1.3.5 BBR3 | 97% · 2/35/39 ms · 9 | 97% · 2/35/39 ms · 0 | 97% · 2/35/39 ms · 0 | 97% · 2/35/39 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 32/39/39 ms · 79 | 100% · 130/157/159 ms · 143 | 100% · 562/637/639 ms · 504 | 100% · 2341/2560/2560 ms · 2017 |
| quinn 0.11 CUBIC | 100% · 30/39/39 ms · 70 | 100% · 130/157/159 ms · 143 | 100% · 562/637/639 ms · 499 | 100% · 2387/2560/2560 ms · 1968 |
| quinn 0.11 BBRv1 | 99% · 37/39/39 ms · 966 | 99% · 44/46/46 ms · 120 | 99% · 44/46/46 ms · 0 | 99% · 44/46/46 ms · 0 |

#### 100 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 98% · 0/81/92 ms · 26 | 98% · 0/81/92 ms · 0 | 98% · 0/81/92 ms · 0 | 98% · 0/81/92 ms · 0 |
| kuic KBR, ProbeRTT skip off | 98% · 0/82/92 ms · 26 | 98% · 0/82/92 ms · 0 | 98% · 0/82/92 ms · 0 | 98% · 0/82/92 ms · 0 |
| kuic KBR, aged estimate off | 98% · 0/81/92 ms · 26 | 98% · 0/81/92 ms · 0 | 98% · 0/81/92 ms · 0 | 98% · 0/81/92 ms · 0 |
| kuic BBR3 | 98% · 0/81/92 ms · 26 | 98% · 0/81/92 ms · 0 | 98% · 0/81/92 ms · 0 | 98% · 0/81/92 ms · 0 |
| kuic CUBIC (before the [gap fix](https://github.com/moq-dev/moq/issues/10984)) | 100% · 70/97/99 ms · 140 | 100% · 344/397/399 ms · 361 | 100% · 1376/1599/1599 ms · 1262 | lost 3/3: kuic CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| noq 1.3.5 BBR3 | 96% · 0/75/89 ms · 11 | 96% · 0/75/89 ms · 0 | 96% · 0/75/89 ms · 0 | 96% · 0/75/89 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 70/97/99 ms · 143 | 100% · 344/397/399 ms · 364 | 100% · 1376/1599/1599 ms · 1263 | lost 3/3: noq 1.3.5 CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| quinn 0.11 CUBIC | 100% · 70/97/99 ms · 143 | 100% · 344/397/399 ms · 361 | 100% · 1549/1599/1599 ms · 1252 | lost 3/3: quinn 0.11 CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| quinn 0.11 BBRv1 | 100% · 98/99/99 ms · 7687 | 99% · 106/198/198 ms · 202 | 99% · 106/198/198 ms · 0 | 99% · 106/198/198 ms · 0 |

#### 200 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 98% · 36/168/179 ms · 12 | 98% · 36/168/179 ms · 0 | 98% · 36/168/179 ms · 0 | 98% · 36/168/179 ms · 0 |
| kuic KBR, ProbeRTT skip off | 97% · 17/165/179 ms · 12 | 97% · 17/165/179 ms · 0 | 97% · 17/165/179 ms · 0 | 97% · 17/165/179 ms · 0 |
| kuic KBR, aged estimate off | 98% · 36/168/179 ms · 12 | 98% · 36/168/179 ms · 0 | 98% · 36/168/179 ms · 0 | 98% · 36/168/179 ms · 0 |
| kuic BBR3 | 98% · 36/168/179 ms · 12 | 98% · 36/168/179 ms · 0 | 98% · 36/168/179 ms · 0 | 98% · 36/168/179 ms · 0 |
| kuic CUBIC | 100% · 148/196/198 ms · 283 | 100% · 694/798/798 ms · 728 | 100% · 3186/3200/3200 ms · 2684 | 100% · 11704/12799/12799 ms · 5421 |
| noq 1.3.5 BBR3 | 96% · 3/164/178 ms · 17 | 96% · 3/164/178 ms · 0 | 96% · 3/164/178 ms · 0 | 96% · 3/164/178 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 148/196/198 ms · 287 | 100% · 693/798/798 ms · 728 | 100% · 3188/3200/3200 ms · 2685 | 100% · 11690/12798/12798 ms · 5420 |
| quinn 0.11 CUBIC | 100% · 146/196/198 ms · 283 | 100% · 694/798/798 ms · 723 | 100% · 3146/3200/3200 ms · 2606 | 100% · 11711/12798/12798 ms · 5419 |
| quinn 0.11 BBRv1 | 99% · 196/198/198 ms · 1929 | 99% · 203/206/206 ms · 1255 | 99% · 204/266/266 ms · 0 | 99% · 204/266/266 ms · 0 |

### Capacity step

A bulk upload at 40 ms RTT over a 4x BDP (80 KB) queue stepping 4 -> 1 -> 4 Mbit/s every 10 s. Down: from the drop until the queueing delay, averaged over 500 ms, is back within one RTT. Up: from the rise until the flow carries 85% of 4 Mbit/s through the bottleneck over 500 ms.

| Stack | Down | Up | Delay p95 (ms) |
|---|---|---|---|
| kuic KBR | 1.74 s | 0.35 s | 44 |
| kuic KBR, ProbeRTT skip off | 0.90 s | 0.54 s | 41 |
| kuic KBR, aged estimate off | 1.74 s | 0.35 s | 44 |
| kuic BBR3 | 6.34 s | 0.37 s | 296 |
| kuic CUBIC | stuck | 0.42 s | 622 |
| noq 1.3.5 BBR3 | 3.53 s | 1.07 s | 306 |
| noq 1.3.5 CUBIC | stuck | 0.45 s | 622 |
| quinn 0.11 CUBIC | stuck | 0.41 s | 613 |
| quinn 0.11 BBRv1 | stuck | 0.43 s | 306 |

### Coexistence with a CUBIC upload

Each stack's bulk upload beside a kuic CUBIC upload at 40 ms RTT over a 4 Mbit/s 4x BDP queue for 30 s. Share: the stack's part of the bytes both carried through the bottleneck after warmup (0.5 is fair).

| Stack | Share | Utilization · delay p50/p95/p99 · drops |
|---|---|---|
| kuic KBR | 0.34 | 34% · 136/157/159 ms · 141 |
| kuic KBR, ProbeRTT skip off | 0.34 | 34% · 136/157/159 ms · 141 |
| kuic KBR, aged estimate off | 0.34 | 34% · 136/157/159 ms · 141 |
| kuic BBR3 | 0.34 | 34% · 134/157/159 ms · 134 |
| kuic CUBIC | 0.54 | 54% · 140/157/159 ms · 159 |
| noq 1.3.5 BBR3 | 0.43 | 43% · 142/157/159 ms · 144 |
| noq 1.3.5 CUBIC | 0.53 | 53% · 143/157/159 ms · 162 |
| quinn 0.11 CUBIC | 0.48 | 48% · 146/157/159 ms · 166 |
| quinn 0.11 BBRv1 | 0.46 | 46% · 144/157/159 ms · 159 |

### ECN

A bulk upload at 40 ms RTT over a 4 Mbit/s 16x BDP queue that marks CE once half full, forwarded into each stack's receive-side ECN codepoint. Every stack here reads it.

| Stack | Utilization · delay p50/p95/p99 · drops | CE marks |
|---|---|---|
| kuic KBR | 98% · 1/36/39 ms · 0 | 0 |
| kuic KBR, ProbeRTT skip off | 98% · 1/35/39 ms · 0 | 0 |
| kuic KBR, aged estimate off | 98% · 1/36/39 ms · 0 | 0 |
| kuic BBR3 | 98% · 1/36/39 ms · 0 | 0 |
| kuic CUBIC | 100% · 270/320/327 ms · 17 | 1156 |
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
| kuic KBR, ProbeRTT skip off | 45 | 185 | 267 | 0.0 (0.0 dropped) / 1801 | 5.0 | 0 |
| kuic KBR, aged estimate off | 45 | 185 | 187 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic BBR3 | 45 | 185 | 187 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic CUBIC | 45 | 184 | 194 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| noq 1.3.5 BBR3 | 45 | 258 | 324 | 0.0 (0.0 dropped) / 1801 | 9.3 | 0 |
| noq 1.3.5 CUBIC | 45 | 184 | 198 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 CUBIC | 45 | 184 | 198 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 BBRv1 | 45 | 184 | 184 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |

#### 4 Mbit/s

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic KBR | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic KBR, ProbeRTT skip off | 36 | 123 | 168 | 0.0 (0.0 dropped) / 1801 | 6.0 | 0 |
| kuic KBR, aged estimate off | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic BBR3 | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic CUBIC | 36 | 123 | 148 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| noq 1.3.5 BBR3 | 36 | 123 | 249 | 0.0 (0.0 dropped) / 1801 | 11.0 | 0 |
| noq 1.3.5 CUBIC | 36 | 123 | 152 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 CUBIC | 36 | 123 | 149 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 BBRv1 | 36 | 123 | 123 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |

#### 4 Mbit/s beside a CUBIC upload (control)

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic KBR | 1569 | 2766 | 3363 | 1788.7 (752.0 dropped) / 1801 | 4.3 | 514 |
| kuic KBR, ProbeRTT skip off | 1569 | 2766 | 3363 | 1788.7 (752.0 dropped) / 1801 | 4.3 | 514 |
| kuic KBR, aged estimate off | 1569 | 2766 | 3363 | 1788.7 (752.0 dropped) / 1801 | 4.3 | 514 |
| kuic BBR3 | 1569 | 2766 | 3363 | 1788.7 (752.0 dropped) / 1801 | 4.3 | 514 |
| kuic CUBIC | 1086 | 2451 | 2701 | 1785.0 (305.3 dropped) / 1801 | N/A | 542 |
| noq 1.3.5 BBR3 | 1681 | 2710 | 3212 | 1789.3 (915.3 dropped) / 1801 | 9.0 | 503 |
| noq 1.3.5 CUBIC | 1342 | 2427 | 2692 | 1785.0 (377.7 dropped) / 1801 | N/A | 549 |
| quinn 0.11 CUBIC | 1487 | 2577 | 2729 | 1783.0 (571.0 dropped) / 1801 | N/A | 547 |
| quinn 0.11 BBRv1 | 2222 | 3216 | 3350 | 1782.0 (1442.3 dropped) / 1801 | 6.0 | 540 |

### Simulcast rendition recovery (probing)

A 30 fps sender holds the top rung through the first 5 s, then picks a rung of 250 kbit/s, 1, 2.5, or 4 Mbit/s every 500 ms: the highest the stack's bandwidth estimate covers, stepping down only below 85% of the current rung. Stacks without an estimate follow the congestion window over the RTT, marked `cwnd/RTT`. The 4 Mbit/s path at 40 ms RTT, over a 4x BDP (80 KB) queue, drops to 500 kbit/s after 10 s and returns after 30 s; the run ends at 50 s. Down: until the sender picks a rung the path carries. Up: until it picks the top rung again, or `early` when it was already back on the top rung at the last pick before the path returned. Overhead: native probe bytes per media byte.

#### Alone

| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |
|---|---|---|---|---|---|---|---|
| kuic KBR | estimate | 2.03 s | stuck | 0.0% | 879 | 115.3 (61.0 dropped) / 1501 | N/A |
| kuic KBR + probe | estimate | 2.03 s | 4.87 s | 1.2% | 898 | 253.0 (61.3 dropped) / 1501 | N/A |
| kuic KBR, ProbeRTT skip off | estimate | 1.70 s | stuck | 0.0% | 683 | 138.0 (66.0 dropped) / 1501 | N/A |
| kuic KBR, aged estimate off | estimate | 2.03 s | stuck | 0.0% | 879 | 115.3 (61.0 dropped) / 1501 | N/A |
| kuic BBR3 | estimate | 12.37 s | stuck | 0.0% | 2573 | 441.3 (367.7 dropped) / 1501 | N/A |
| kuic CUBIC | cwnd/RTT | 1.53 s | 1.70 s | 0.0% | 3049 | 557.0 (126.0 dropped) / 1501 | N/A |
| noq 1.3.5 BBR3 | estimate | 16.03 s | stuck | N/A | 2708 | 665.0 (447.3 dropped) / 1501 | N/A |
| noq 1.3.5 CUBIC | cwnd/RTT | 1.53 s | 2.03 s | N/A | 2519 | 567.0 (179.7 dropped) / 1501 | N/A |
| quinn 0.11 CUBIC | cwnd/RTT | 1.37 s | 1.70 s | N/A | 2626 | 616.7 (134.0 dropped) / 1501 | N/A |
| quinn 0.11 BBRv1 | estimate | 0.03 s (2/3 stuck) | 2/3 early, 1/3 stuck | N/A | 2037 | 784.3 (379.0 dropped) / 1501 | N/A |

#### Beside a CUBIC upload

| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |
|---|---|---|---|---|---|---|---|
| kuic KBR | estimate | 8.37 s | stuck | 0.0% | 3284 | 968.3 (660.7 dropped) / 1501 | 0.88 |
| kuic KBR + probe | estimate | 8.37 s | stuck | 0.7% | 3364 | 973.3 (644.3 dropped) / 1501 | 0.87 |
| kuic KBR, ProbeRTT skip off | estimate | 8.37 s | stuck | 0.0% | 3284 | 968.3 (660.7 dropped) / 1501 | 0.88 |
| kuic KBR, aged estimate off | estimate | 8.37 s | stuck | 0.0% | 3284 | 968.3 (660.7 dropped) / 1501 | 0.88 |
| kuic BBR3 | estimate | 2.37 s | stuck | 0.0% | 3261 | 937.3 (600.7 dropped) / 1501 | 0.88 |
| kuic CUBIC | cwnd/RTT | 1.03 s | stuck | 0.0% | 2859 | 951.3 (229.7 dropped) / 1501 | 0.56 |
| noq 1.3.5 BBR3 | estimate | stuck | stuck | N/A | 3589 | 980.3 (739.0 dropped) / 1501 | 0.73 |
| noq 1.3.5 CUBIC | cwnd/RTT | 1.20 s | 2.53 s (2/3 stuck) | N/A | 2683 | 869.3 (209.7 dropped) / 1501 | 0.54 |
| quinn 0.11 CUBIC | cwnd/RTT | 1.20 s | stuck | N/A | 3223 | 846.0 (361.0 dropped) / 1501 | 0.66 |
| quinn 0.11 BBRv1 | estimate | stuck | early | N/A | 3135 | 1482.3 (1130.7 dropped) / 1501 | 0.38 |

<!-- cc-sim results end -->
