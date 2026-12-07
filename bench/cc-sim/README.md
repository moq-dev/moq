# Congestion control under bufferbloat

A deterministic simulator comparing congestion control across QUIC stacks on the same virtual clock and the same drop-tail bottleneck, with no random loss: every drop is a full queue's.

```sh
just bench-cc
```

This runs `cargo run --release --locked --manifest-path bench/cc-sim/Cargo.toml -- --readme bench/cc-sim/README.md`, which rewrites the scorecard below. It runs in seconds. It is on demand only: no `just check`, `just ci`, merge queue, or Nightly job builds it.

## Stacks

| Stack | Version | Controllers |
|---|---|---|
| kuic | this checkout (`rs/kuic`, `rs/kongest`) | BBR3, BBR3 with native probing, BBR3 with the app-limited ProbeRTT skip off, BBR3 with the aged estimate off, CUBIC |
| moq-noq-proto | `=1.3.5`, what moq 0.21 shipped | BBR3, CUBIC |
| quinn-proto | `=0.11.19` | CUBIC, BBRv1 |
| Cloudflare quiche | deferred: [moq-dev/moq#10983](https://github.com/moq-dev/moq/issues/10983) | CUBIC, BBRv2 |

- The crate has its own `[workspace]` and `Cargo.lock` (seeded from the root lock, so shared dependencies match what kuic ships), so the external stacks never reach the root `Cargo.lock`, `nix/Cargo.nix`, `workspace-hack`, or `cargo-deny`.
- The kuic ablations are setters on `kongest::bbr3::Config` behind kongest's private `_ablation` feature, compiled out of every other build and outside `just api-diff`.
- moq-noq-proto's BBR3 and quinn-proto's BBRv1 draw their probe randomness from thread entropy, and neither crate lets a caller seed it. `src/vendor/` holds copies of just those two controller modules, changed only to take a seed and to report their bandwidth estimate and ProbeRTT entries (each file's header lists the changes). The rest of each stack is the published crate.
- quiche reads the host clock inside `recv`, `send`, and `on_timeout`, which would misreport RTT and timers on a fast-forwarded clock. Routing it to the virtual clock means vendoring and patching the whole crate, so its rows wait on the issue above rather than publish host-clock numbers.

## Simulation

- **Clock**: virtual. A run reads the host clock once as its epoch, and every stack sees that epoch plus virtual time (mapped onto `kio::clock::Instant` for kuic). Each connection asserts that its handshake over the idle path measured the configured round trip, to within 50 ms of ACK delay.
- **Path**: client-to-server datagrams of every flow share one `kuic::sim::Link` with a drop-tail `Bottleneck` FIFO, then the one-way latency. Server-to-client datagrams take only the latency. `loss` is 0 everywhere. In the ECN table the queue marks CE once half full, and the mark reaches each stack's receive-side ECN codepoint.
- **Common settings**: a 1200-byte path MTU with MTU discovery off, one datagram per transmit (no GSO batches), and 64 MiB stream and connection windows, so flow control never limits congestion control. Each flow finishes its handshake before its workload starts. The competing upload in coexistence rows is always kuic CUBIC.
- **Determinism**: every endpoint, connection, and controller draws from the run's seed. The certificate is Ed25519, whose signatures have a fixed size, so every handshake has the same datagram sizes. Before the scorecard, `cc-sim` runs each variant's simulcast scenario twice on one seed and fails unless both runs match exactly. Each table is the mean over seeds 1-3.
- **Lost connections**: a cell reading `lost k/3` names the stack that closed its connection, and why, in k of the three seeds. See [moq-dev/moq#10984](https://github.com/moq-dev/moq/issues/10984) for the `too many gaps` closes.

## Notes for release notes

Headline metrics as of the commit that last refreshed the scorecard:

- Bulk at every RTT and queue size from 4x BDP up: kuic BBR3's p95 queueing delay stays within one RTT of the path, where CUBIC (every stack) fills the queue, up to 12.8 s at 64x BDP and 200 ms.
- App-limited live media at 2.5 and 4 Mbit/s: kuic BBR3 enters no ProbeRTT and keeps p99 frame delay at the baseline; with the skip off it enters 5-6, and noq 1.3.5 BBR3 enters 9-11 with a higher p99 and max frame delay.
- The control beside a CUBIC upload: kuic BBR3 still enters ProbeRTT (4.3 entries over 60 s), so the skip holds only without a standing queue.
- Simulcast recovery: alone, kuic BBR3 with native probing climbs back to the top rung about 4 s after the path returns. kuic and noq BBR3 without probing stay on the low rung, and quinn BBRv1 is back on the top rung at the first pick after the path returns, but took 6 s to step down and missed the deadline on three quarters of its frames.
- Open gaps for the audit quest: every BBR (kuic included) takes 6-16 s to step down after the drop to 500 kbit/s, and kuic BBR3 keeps about a third of the link beside a CUBIC upload (noq BBR3 keeps 0.43).

## Scorecard

<!-- cc-sim results begin -->
Seeds [1, 2, 3], each table the mean over them. Times are virtual. Delays are the bottleneck's queueing delay unless a table says frame delay.

### Bulk bufferbloat matrix

A 30-second bulk upload over a 4 Mbit/s drop-tail bottleneck, measured after 5 s of warmup. Each cell: goodput utilization · queueing delay p50/p95/p99 · tail drops over the whole run.

#### 20 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic BBR3 | 96% · 7/18/18 ms · 209 | 96% · 6/20/23 ms · 0 | 96% · 6/20/23 ms · 0 | 96% · 6/20/23 ms · 0 |
| kuic BBR3, ProbeRTT skip off | 96% · 7/18/18 ms · 206 | 96% · 6/21/25 ms · 0 | 96% · 6/21/25 ms · 0 | 96% · 6/21/25 ms · 0 |
| kuic BBR3, aged estimate off | 96% · 7/18/18 ms · 209 | 96% · 6/20/23 ms · 0 | 96% · 6/20/23 ms · 0 | 96% · 6/20/23 ms · 0 |
| kuic CUBIC | 97% · 14/18/18 ms · 91 | 97% · 68/78/78 ms · 75 | 97% · 273/316/318 ms · 238 | 100% · 1185/1278/1279 ms · 956 |
| noq 1.3.5 BBR3 | 95% · 6/18/18 ms · 338 | 95% · 7/21/24 ms · 0 | 95% · 7/21/24 ms · 0 | 95% · 7/21/24 ms · 0 |
| noq 1.3.5 CUBIC | 97% · 14/18/18 ms · 88 | 97% · 70/78/78 ms · 80 | 97% · 273/316/318 ms · 241 | 100% · 1180/1278/1278 ms · 957 |
| quinn 0.11 CUBIC | 97% · 14/18/18 ms · 89 | 97% · 68/78/78 ms · 79 | 97% · 273/316/318 ms · 238 | 100% · 1182/1278/1278 ms · 954 |
| quinn 0.11 BBRv1 | 101% · 16/18/18 ms · 2210 | 97% · 23/26/26 ms · 159 | 97% · 23/26/26 ms · 59 | 97% · 23/26/26 ms · 0 |

#### 40 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic BBR3 | 96% · 3/39/39 ms · 105 | 96% · 1/36/39 ms · 0 | 96% · 1/36/39 ms · 0 | 96% · 1/36/39 ms · 0 |
| kuic BBR3, ProbeRTT skip off | 95% · 4/39/39 ms · 105 | 95% · 1/35/39 ms · 0 | 95% · 1/35/39 ms · 0 | 95% · 1/35/39 ms · 0 |
| kuic BBR3, aged estimate off | 96% · 3/39/39 ms · 105 | 96% · 1/36/39 ms · 0 | 96% · 1/36/39 ms · 0 | 96% · 1/36/39 ms · 0 |
| kuic CUBIC | 97% · 30/39/39 ms · 75 | 97% · 130/157/159 ms · 140 | 99% · 563/637/639 ms · 504 | 97% · 2343/2560/2560 ms · 2016 |
| noq 1.3.5 BBR3 | 94% · 2/35/39 ms · 9 | 94% · 2/35/39 ms · 0 | 94% · 2/35/39 ms · 0 | 94% · 2/35/39 ms · 0 |
| noq 1.3.5 CUBIC | 97% · 32/39/39 ms · 79 | 97% · 130/157/159 ms · 143 | 99% · 562/637/639 ms · 504 | 97% · 2341/2560/2560 ms · 2017 |
| quinn 0.11 CUBIC | 97% · 30/39/39 ms · 70 | 97% · 130/157/159 ms · 143 | 99% · 562/637/639 ms · 499 | 97% · 2387/2560/2560 ms · 1968 |
| quinn 0.11 BBRv1 | 97% · 37/39/39 ms · 966 | 97% · 44/46/46 ms · 120 | 97% · 44/46/46 ms · 0 | 97% · 44/46/46 ms · 0 |

#### 100 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic BBR3 | 95% · 0/81/92 ms · 26 | 95% · 0/81/92 ms · 0 | 95% · 0/81/92 ms · 0 | 95% · 0/81/92 ms · 0 |
| kuic BBR3, ProbeRTT skip off | 95% · 0/82/92 ms · 26 | 95% · 0/82/92 ms · 0 | 95% · 0/82/92 ms · 0 | 95% · 0/82/92 ms · 0 |
| kuic BBR3, aged estimate off | 95% · 0/81/92 ms · 26 | 95% · 0/81/92 ms · 0 | 95% · 0/81/92 ms · 0 | 95% · 0/81/92 ms · 0 |
| kuic CUBIC | 97% · 70/97/99 ms · 140 | 97% · 344/397/399 ms · 361 | 103% · 1376/1599/1599 ms · 1262 | lost 3/3: kuic CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| noq 1.3.5 BBR3 | 93% · 0/75/89 ms · 11 | 93% · 0/75/89 ms · 0 | 93% · 0/75/89 ms · 0 | 93% · 0/75/89 ms · 0 |
| noq 1.3.5 CUBIC | 97% · 70/97/99 ms · 143 | 97% · 344/397/399 ms · 364 | 103% · 1376/1599/1599 ms · 1263 | lost 3/3: noq 1.3.5 CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| quinn 0.11 CUBIC | 97% · 70/97/99 ms · 143 | 97% · 344/397/399 ms · 361 | 99% · 1549/1599/1599 ms · 1252 | lost 3/3: quinn 0.11 CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| quinn 0.11 BBRv1 | 97% · 98/99/99 ms · 7687 | 96% · 106/198/198 ms · 202 | 96% · 106/198/198 ms · 0 | 96% · 106/198/198 ms · 0 |

#### 200 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic BBR3 | 95% · 36/168/179 ms · 12 | 95% · 36/168/179 ms · 0 | 95% · 36/168/179 ms · 0 | 95% · 36/168/179 ms · 0 |
| kuic BBR3, ProbeRTT skip off | 95% · 17/165/179 ms · 12 | 95% · 17/165/179 ms · 0 | 95% · 17/165/179 ms · 0 | 95% · 17/165/179 ms · 0 |
| kuic BBR3, aged estimate off | 95% · 36/168/179 ms · 12 | 95% · 36/168/179 ms · 0 | 95% · 36/168/179 ms · 0 | 95% · 36/168/179 ms · 0 |
| kuic CUBIC | 97% · 148/196/198 ms · 283 | 101% · 694/798/798 ms · 728 | 97% · 3186/3200/3200 ms · 2684 | 84% · 11704/12799/12799 ms · 5421 |
| noq 1.3.5 BBR3 | 94% · 3/164/178 ms · 17 | 94% · 3/164/178 ms · 0 | 94% · 3/164/178 ms · 0 | 94% · 3/164/178 ms · 0 |
| noq 1.3.5 CUBIC | 97% · 148/196/198 ms · 287 | 101% · 693/798/798 ms · 728 | 97% · 3188/3200/3200 ms · 2685 | 84% · 11690/12798/12798 ms · 5420 |
| quinn 0.11 CUBIC | 97% · 146/196/198 ms · 283 | 101% · 694/798/798 ms · 723 | 97% · 3146/3200/3200 ms · 2606 | 84% · 11711/12798/12798 ms · 5419 |
| quinn 0.11 BBRv1 | 98% · 196/198/198 ms · 1929 | 99% · 203/206/206 ms · 1255 | 96% · 204/266/266 ms · 0 | 96% · 204/266/266 ms · 0 |

### Capacity step

A bulk upload at 40 ms RTT over a 4x BDP (80 KB) queue stepping 4 -> 1 -> 4 Mbit/s every 10 s. Down: from the drop until the queueing delay, averaged over 500 ms, is back within one RTT. Up: from the rise until 500 ms of goodput reaches 85% of 4 Mbit/s.

| Stack | Down | Up | Delay p95 (ms) |
|---|---|---|---|
| kuic BBR3 | 6.34 s | 0.39 s | 296 |
| kuic BBR3, ProbeRTT skip off | 7.55 s | 0.51 s | 306 |
| kuic BBR3, aged estimate off | 6.34 s | 0.39 s | 296 |
| kuic CUBIC | stuck | 0.22 s | 622 |
| noq 1.3.5 BBR3 | 3.53 s | 1.10 s | 306 |
| noq 1.3.5 CUBIC | stuck | 0.27 s | 622 |
| quinn 0.11 CUBIC | stuck | 0.24 s | 613 |
| quinn 0.11 BBRv1 | stuck | 0.44 s | 306 |

### Coexistence with a CUBIC upload

Each stack's bulk upload beside a kuic CUBIC upload at 40 ms RTT over a 4 Mbit/s 4x BDP queue for 30 s. Share: the stack's part of what both delivered after warmup (0.5 is fair).

| Stack | Share | Utilization · delay p50/p95/p99 · drops |
|---|---|---|
| kuic BBR3 | 0.34 | 33% · 134/157/159 ms · 134 |
| kuic BBR3, ProbeRTT skip off | 0.34 | 33% · 134/157/159 ms · 134 |
| kuic BBR3, aged estimate off | 0.34 | 33% · 134/157/159 ms · 134 |
| kuic CUBIC | 0.54 | 52% · 140/157/159 ms · 159 |
| noq 1.3.5 BBR3 | 0.43 | 42% · 142/157/159 ms · 144 |
| noq 1.3.5 CUBIC | 0.53 | 51% · 143/157/159 ms · 162 |
| quinn 0.11 CUBIC | 0.48 | 46% · 146/157/159 ms · 166 |
| quinn 0.11 BBRv1 | 0.46 | 45% · 144/157/159 ms · 159 |

### ECN

A bulk upload at 40 ms RTT over a 4 Mbit/s 16x BDP queue that marks CE once half full, forwarded into each stack's receive-side ECN codepoint. Every stack here reads it.

| Stack | Utilization · delay p50/p95/p99 · drops | CE marks |
|---|---|---|
| kuic BBR3 | 96% · 1/36/39 ms · 0 | 0 |
| kuic BBR3, ProbeRTT skip off | 95% · 1/35/39 ms · 0 | 0 |
| kuic BBR3, aged estimate off | 96% · 1/36/39 ms · 0 | 0 |
| kuic CUBIC | 97% · 270/320/327 ms · 17 | 1156 |
| noq 1.3.5 BBR3 | 94% · 2/35/39 ms · 0 | 0 |
| noq 1.3.5 CUBIC | 97% · 270/320/327 ms · 17 | 1155 |
| quinn 0.11 CUBIC | 97% · 270/320/327 ms · 17 | 1162 |
| quinn 0.11 BBRv1 | 97% · 44/46/46 ms · 0 | 58 |

### App-limited live media (ProbeRTT skip)

A 2 Mbit/s 30 fps stream with a 50 KB keyframe every 2 s, one stream per group, for 60 s at 40 ms RTT over a 16x BDP queue. Frame delay runs from the write until the server read the frame's last byte, over the frames that arrived; late frames missed the 400 ms deadline or never arrived, dropped when their group was reset 1 s after its last frame. Standing queue: the median over each second after warmup of the least queueing delay any packet met. The control shares the queue with a CUBIC upload, so kuic BBR3 must still enter ProbeRTT.

#### 2.5 Mbit/s

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic BBR3 | 45 | 185 | 187 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic BBR3, ProbeRTT skip off | 45 | 185 | 267 | 0.0 (0.0 dropped) / 1801 | 5.0 | 0 |
| kuic BBR3, aged estimate off | 45 | 185 | 187 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic CUBIC | 45 | 184 | 194 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| noq 1.3.5 BBR3 | 45 | 258 | 324 | 0.0 (0.0 dropped) / 1801 | 9.3 | 0 |
| noq 1.3.5 CUBIC | 45 | 184 | 198 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 CUBIC | 45 | 184 | 198 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 BBRv1 | 45 | 184 | 184 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |

#### 4 Mbit/s

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic BBR3 | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic BBR3, ProbeRTT skip off | 36 | 123 | 168 | 0.0 (0.0 dropped) / 1801 | 6.0 | 0 |
| kuic BBR3, aged estimate off | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic CUBIC | 36 | 123 | 148 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| noq 1.3.5 BBR3 | 36 | 123 | 249 | 0.0 (0.0 dropped) / 1801 | 11.0 | 0 |
| noq 1.3.5 CUBIC | 36 | 123 | 152 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 CUBIC | 36 | 123 | 149 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 BBRv1 | 36 | 123 | 123 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |

#### 4 Mbit/s beside a CUBIC upload (control)

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic BBR3 | 1569 | 2766 | 3363 | 1788.7 (752.0 dropped) / 1801 | 4.3 | 514 |
| kuic BBR3, ProbeRTT skip off | 1569 | 2766 | 3363 | 1788.7 (752.0 dropped) / 1801 | 4.3 | 514 |
| kuic BBR3, aged estimate off | 1569 | 2766 | 3363 | 1788.7 (752.0 dropped) / 1801 | 4.3 | 514 |
| kuic CUBIC | 1086 | 2451 | 2701 | 1785.0 (305.3 dropped) / 1801 | N/A | 542 |
| noq 1.3.5 BBR3 | 1681 | 2710 | 3212 | 1789.3 (915.3 dropped) / 1801 | 9.0 | 503 |
| noq 1.3.5 CUBIC | 1342 | 2427 | 2692 | 1785.0 (377.7 dropped) / 1801 | N/A | 549 |
| quinn 0.11 CUBIC | 1487 | 2577 | 2729 | 1783.0 (571.0 dropped) / 1801 | N/A | 547 |
| quinn 0.11 BBRv1 | 2222 | 3216 | 3350 | 1782.0 (1442.3 dropped) / 1801 | 6.0 | 540 |

### Simulcast rendition recovery (probing)

A 30 fps sender holds the top rung through the first 5 s, then picks a rung of 250 kbit/s, 1, 2.5, or 4 Mbit/s every 500 ms: the highest the stack's bandwidth estimate covers, stepping down only below 85% of the current rung. Stacks without an estimate follow the congestion window over the RTT, marked `cwnd/RTT`. The 4 Mbit/s path at 40 ms RTT, over a 4x BDP (80 KB) queue, drops to 500 kbit/s after 10 s and returns after 30 s; the run ends at 50 s. Down: until the sender picks a rung the path carries. Up: until it picks the top rung again. Overhead: native probe bytes per media byte.

#### Alone

| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |
|---|---|---|---|---|---|---|---|
| kuic BBR3 | estimate | 12.33 s | stuck | 0.0% | 2540 | 436.0 (368.0 dropped) / 1501 | N/A |
| kuic BBR3 + probe | estimate | 12.33 s | 3.87 s | 0.8% | 2540 | 598.0 (368.3 dropped) / 1501 | N/A |
| kuic BBR3, ProbeRTT skip off | estimate | 8.50 s | stuck | 0.0% | 2291 | 364.0 (278.3 dropped) / 1501 | N/A |
| kuic BBR3, aged estimate off | estimate | 12.33 s | stuck | 0.0% | 2540 | 436.0 (368.0 dropped) / 1501 | N/A |
| kuic CUBIC | cwnd/RTT | 1.50 s | 1.87 s | 0.0% | 2552 | 610.7 (168.3 dropped) / 1501 | N/A |
| noq 1.3.5 BBR3 | estimate | 16.17 s | stuck | N/A | 2700 | 653.3 (465.0 dropped) / 1501 | N/A |
| noq 1.3.5 CUBIC | cwnd/RTT | 1.50 s | 1.70 s | N/A | 3139 | 613.3 (175.7 dropped) / 1501 | N/A |
| quinn 0.11 CUBIC | cwnd/RTT | 1.50 s | 1.87 s | N/A | 3050 | 617.7 (160.0 dropped) / 1501 | N/A |
| quinn 0.11 BBRv1 | estimate | 6.17 s | 0.00 s | N/A | 2773 | 1131.3 (558.0 dropped) / 1501 | N/A |

#### Beside a CUBIC upload

| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |
|---|---|---|---|---|---|---|---|
| kuic BBR3 | estimate | 9.33 s | stuck | 0.0% | 3437 | 915.3 (607.0 dropped) / 1501 | 0.86 |
| kuic BBR3 + probe | estimate | 9.50 s | stuck | 0.6% | 3401 | 888.7 (573.7 dropped) / 1501 | 0.86 |
| kuic BBR3, ProbeRTT skip off | estimate | 9.33 s | stuck | 0.0% | 3437 | 915.3 (607.0 dropped) / 1501 | 0.86 |
| kuic BBR3, aged estimate off | estimate | 9.33 s | stuck | 0.0% | 3437 | 915.3 (607.0 dropped) / 1501 | 0.86 |
| kuic CUBIC | cwnd/RTT | 1.00 s | stuck | 0.0% | 2980 | 1068.7 (281.7 dropped) / 1501 | 0.50 |
| noq 1.3.5 BBR3 | estimate | 16.00 s (2/3 stuck) | stuck | N/A | 3552 | 1014.0 (690.7 dropped) / 1501 | 0.78 |
| noq 1.3.5 CUBIC | cwnd/RTT | 1.17 s | stuck | N/A | 2923 | 954.3 (293.0 dropped) / 1501 | 0.49 |
| quinn 0.11 CUBIC | cwnd/RTT | 1.00 s | stuck | N/A | 3407 | 877.0 (503.0 dropped) / 1501 | 0.73 |
| quinn 0.11 BBRv1 | estimate | 12.50 s | 0.00 s | N/A | 3290 | 1465.0 (979.3 dropped) / 1501 | 0.41 |

<!-- cc-sim results end -->
