# Congestion control under bufferbloat

A deterministic simulator comparing congestion control across QUIC stacks on the same virtual clock and the same drop-tail bottleneck, with no random loss: every drop is a full queue's.

```sh
just bench-cc
```

This runs `cargo run --release --locked --manifest-path bench/cc-sim/Cargo.toml -- --readme bench/cc-sim/README.md`, which rewrites the scorecard below. It runs in seconds. It is on demand only: no `just check`, `just ci`, merge queue, or Nightly job builds it.

## Stacks

| Stack | Version | Controllers |
|---|---|---|
| kuic | this checkout (`rs/kuic`, `rs/kongest`) | KBR (MoQ's default), KBR with native probing, KBR with the app-limited ProbeRTT skip off, KBR with the aged estimate off, BBR3 (`bbr`, without KBR’s forward-delay or RTT step-down), CUBIC |
| moq-noq-proto | `=1.3.5`, what moq 0.21 shipped | BBR3, CUBIC |
| quinn-proto | `=0.11.19` | CUBIC, BBRv1 |

- The crate has its own `[workspace]` and `Cargo.lock` (seeded from the root lock, so shared dependencies match what kuic ships), so the external stacks never reach the root `Cargo.lock`, `rs/Cargo.nix`, `workspace-hack`, or `cargo-deny`.
- The kuic ablations are setters on `kongest::bbr3::Config::kbr()` behind kongest's private `_ablation` feature, compiled out of every other build and outside `just api-diff`. BBR3 is `kongest::bbr3::Config::default()`.
- moq-noq-proto's BBR3 and quinn-proto's BBRv1 draw their probe randomness from thread entropy, and neither crate lets a caller seed it. `src/vendor/` holds copies of just those two controller modules, changed only to take a seed and to report their bandwidth estimate and ProbeRTT entries (each file's header lists the changes). The rest of each stack is the published crate.
- Cloudflare quiche is left out ([moq-dev/moq#10983](https://github.com/moq-dev/moq/issues/10983)): it reads the host clock inside `recv`, `send`, and `on_timeout`, so running it on the virtual clock means vendoring and patching the whole crate plus BoringSSL for a local benchmark.

## Simulation

- **Clock**: virtual. A run reads the host clock once as its epoch, and every stack sees that epoch plus virtual time (mapped onto `kio::clock::Instant` for kuic). Each connection asserts that its handshake over the idle path measured the configured round trip, to within 50 ms of ACK delay.
- **Path**: client-to-server datagrams of every flow share one `kuic::sim::Link` with a drop-tail `Bottleneck` FIFO, then the one-way latency. Server-to-client datagrams take only the latency. `loss` is 0 everywhere. In the ECN table the queue marks CE once half full, and the mark reaches each stack's receive-side ECN codepoint.
- **Common settings**: a 1200-byte path MTU with MTU discovery off, one datagram per transmit (no GSO batches), and 64 MiB stream and connection windows, so flow control never limits congestion control. Each flow finishes its handshake before its workload starts. The competing upload in coexistence rows is always kuic CUBIC.
- **Determinism**: every endpoint, connection, and controller draws from the run's seed. The certificate is Ed25519, whose signatures have a fixed size, so every handshake has the same datagram sizes. Before the scorecard, `cc-sim` runs each variant's simulcast scenario twice on one seed and fails unless both runs match exactly. Each table is the mean over seeds 1-3.
- **Lost connections**: a cell reading `lost k/3` names the stack that closed its connection, and why, in k of the three seeds. See [moq-dev/moq#10984](https://github.com/moq-dev/moq/issues/10984) for the `too many gaps` closes.

## Notes for release notes

KBR requests receive timestamps on both kuic endpoints. The following numbers are means over the three seeds below.

- Bulk uploads at 4× BDP and deeper use 96–98% of the link. KBR keeps p95 queueing within one RTT at every tested RTT.
- When capacity drops from 4 to 1 Mbit/s, KBR drains the queue in 0.81 s (p95 29 ms). BBR3 takes 7.14 s (p95 357 ms).
- App-limited KBR enters no ProbeRTT on either uncongested link. Alongside CUBIC it enters ProbeRTT four times on average and misses most frame deadlines.
- With native probes, the simulcast sender steps down in 1.20 s. It fails to return to 4 Mbit/s in the 20 s after capacity returns. The same run with `config.delay_bound(false)` on both KBR endpoints steps down in 2.37 s and recovers in 2.20 s.
- Beside a bulk CUBIC upload, KBR takes 16% of the link and BBR3 takes 30%.

## Scorecard

<!-- cc-sim results begin -->

Seeds 1, 2, 3, each table the mean over them. Times are virtual. Delays are the bottleneck's queueing delay unless a table says frame delay.

### Bulk bufferbloat matrix

A 30-second bulk upload over a 4 Mbit/s drop-tail bottleneck, measured after 5 s of warmup. Each cell: utilization (the bytes the flow carried through the bottleneck after warmup, over its capacity) · queueing delay p50/p95/p99 · tail drops over the whole run.

#### 20 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 94% · 0/15/18 ms · 141 | 96% · 1/15/18 ms · 0 | 96% · 1/15/18 ms · 0 | 96% · 1/15/18 ms · 0 |
| kuic KBR, ProbeRTT skip off | 94% · 0/16/18 ms · 141 | 96% · 1/15/18 ms · 0 | 96% · 1/15/18 ms · 0 | 96% · 1/15/18 ms · 0 |
| kuic KBR, aged estimate off | 94% · 0/15/18 ms · 141 | 96% · 1/15/18 ms · 0 | 96% · 1/15/18 ms · 0 | 96% · 1/15/18 ms · 0 |
| kuic BBR3 | 98% · 2/16/19 ms · 257 | 99% · 9/28/31 ms · 0 | 99% · 9/28/31 ms · 0 | 99% · 9/28/31 ms · 0 |
| kuic CUBIC | 98% · 9/18/18 ms · 95 | 100% · 62/75/77 ms · 72 | 100% · 268/314/319 ms · 231 | 100% · 1183/1277/1279 ms · 954 |
| noq 1.3.5 BBR3 | 97% · 6/18/18 ms · 338 | 98% · 7/21/24 ms · 0 | 98% · 7/21/24 ms · 0 | 98% · 7/21/24 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 14/18/18 ms · 88 | 100% · 70/78/78 ms · 80 | 100% · 273/316/318 ms · 241 | 100% · 1180/1278/1278 ms · 957 |
| quinn 0.11 CUBIC | 100% · 14/18/18 ms · 89 | 100% · 68/78/78 ms · 79 | 100% · 273/316/318 ms · 238 | 100% · 1182/1278/1278 ms · 954 |
| quinn 0.11 BBRv1 | 99% · 16/18/18 ms · 2210 | 99% · 23/26/26 ms · 159 | 99% · 23/26/26 ms · 59 | 99% · 23/26/26 ms · 0 |

#### 40 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 98% · 0/24/28 ms · 13 | 98% · 0/25/29 ms · 0 | 98% · 0/25/29 ms · 0 | 98% · 0/25/29 ms · 0 |
| kuic KBR, ProbeRTT skip off | 97% · 0/23/28 ms · 13 | 97% · 0/26/30 ms · 0 | 97% · 0/26/30 ms · 0 | 97% · 0/26/30 ms · 0 |
| kuic KBR, aged estimate off | 98% · 0/24/28 ms · 13 | 98% · 0/25/29 ms · 0 | 98% · 0/25/29 ms · 0 | 98% · 0/25/29 ms · 0 |
| kuic BBR3 | 98% · 0/37/39 ms · 55 | 98% · 2/43/48 ms · 0 | 98% · 2/43/48 ms · 0 | 98% · 2/43/48 ms · 0 |
| kuic CUBIC | 100% · 25/38/40 ms · 71 | 100% · 128/154/158 ms · 137 | 100% · 558/635/640 ms · 493 | 100% · 2356/2560/2560 ms · 1999 |
| noq 1.3.5 BBR3 | 97% · 2/35/39 ms · 9 | 97% · 2/35/39 ms · 0 | 97% · 2/35/39 ms · 0 | 97% · 2/35/39 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 32/39/39 ms · 79 | 100% · 130/157/159 ms · 143 | 100% · 562/637/639 ms · 504 | 100% · 2341/2560/2560 ms · 2017 |
| quinn 0.11 CUBIC | 100% · 30/39/39 ms · 70 | 100% · 130/157/159 ms · 143 | 100% · 562/637/639 ms · 499 | 100% · 2387/2560/2560 ms · 1968 |
| quinn 0.11 BBRv1 | 99% · 37/39/39 ms · 966 | 99% · 44/46/46 ms · 120 | 99% · 44/46/46 ms · 0 | 99% · 44/46/46 ms · 0 |

#### 100 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 97% · 0/33/43 ms · 20 | 97% · 0/35/46 ms · 0 | 97% · 0/35/46 ms · 0 | 97% · 0/35/46 ms · 0 |
| kuic KBR, ProbeRTT skip off | 96% · 0/33/44 ms · 20 | 96% · 0/33/44 ms · 0 | 96% · 0/33/44 ms · 0 | 96% · 0/33/44 ms · 0 |
| kuic KBR, aged estimate off | 97% · 0/33/43 ms · 20 | 97% · 0/35/46 ms · 0 | 97% · 0/35/46 ms · 0 | 97% · 0/35/46 ms · 0 |
| kuic BBR3 | 98% · 0/97/99 ms · 68 | 98% · 0/87/97 ms · 0 | 98% · 0/87/97 ms · 0 | 98% · 0/87/97 ms · 0 |
| kuic CUBIC | 100% · 68/94/98 ms · 137 | 100% · 333/396/399 ms · 357 | 100% · 1545/1599/1599 ms · 1260 | lost 3/3: kuic CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| noq 1.3.5 BBR3 | 96% · 0/75/89 ms · 11 | 96% · 0/75/89 ms · 0 | 96% · 0/75/89 ms · 0 | 96% · 0/75/89 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 70/97/99 ms · 143 | 100% · 344/397/399 ms · 364 | 100% · 1376/1599/1599 ms · 1263 | lost 3/3: noq 1.3.5 CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| quinn 0.11 CUBIC | 100% · 70/97/99 ms · 143 | 100% · 344/397/399 ms · 361 | 100% · 1549/1599/1599 ms · 1252 | lost 3/3: quinn 0.11 CUBIC: Server: the endpoint encountered an internal error and cannot continue with the connection: too many gaps in stream buffer |
| quinn 0.11 BBRv1 | 100% · 98/99/99 ms · 7687 | 99% · 106/198/198 ms · 202 | 99% · 106/198/198 ms · 0 | 99% · 106/198/198 ms · 0 |

#### 200 ms RTT

| Stack | 1x BDP | 4x BDP | 16x BDP | 64x BDP |
|---|---|---|---|---|
| kuic KBR | 96% · 0/54/64 ms · 12 | 96% · 0/53/63 ms · 0 | 96% · 0/53/63 ms · 0 | 96% · 0/53/63 ms · 0 |
| kuic KBR, ProbeRTT skip off | 96% · 0/53/64 ms · 12 | 96% · 0/52/63 ms · 0 | 96% · 0/52/63 ms · 0 | 96% · 0/52/63 ms · 0 |
| kuic KBR, aged estimate off | 96% · 0/54/64 ms · 12 | 96% · 0/53/63 ms · 0 | 96% · 0/53/63 ms · 0 | 96% · 0/53/63 ms · 0 |
| kuic BBR3 | 98% · 40/194/199 ms · 43 | 98% · 44/174/185 ms · 0 | 98% · 44/174/185 ms · 0 | 98% · 44/174/185 ms · 0 |
| kuic CUBIC | 100% · 140/195/199 ms · 278 | 100% · 692/798/800 ms · 724 | 100% · 3175/3200/3200 ms · 2664 | 100% · 11704/12799/12799 ms · 5421 |
| noq 1.3.5 BBR3 | 96% · 3/164/178 ms · 17 | 96% · 3/164/178 ms · 0 | 96% · 3/164/178 ms · 0 | 96% · 3/164/178 ms · 0 |
| noq 1.3.5 CUBIC | 100% · 148/196/198 ms · 287 | 100% · 693/798/798 ms · 728 | 100% · 3188/3200/3200 ms · 2685 | 100% · 11690/12798/12798 ms · 5420 |
| quinn 0.11 CUBIC | 100% · 146/196/198 ms · 283 | 100% · 694/798/798 ms · 723 | 100% · 3146/3200/3200 ms · 2606 | 100% · 11711/12798/12798 ms · 5419 |
| quinn 0.11 BBRv1 | 99% · 196/198/198 ms · 1929 | 99% · 203/206/206 ms · 1255 | 99% · 204/266/266 ms · 0 | 99% · 204/266/266 ms · 0 |

### Capacity step

A bulk upload at 40 ms RTT over a 4x BDP (80 KB) queue stepping 4 -> 1 -> 4 Mbit/s every 10 s. Down: from the drop until the queueing delay, averaged over 500 ms, is back within one RTT. Up: from the rise until the flow carries 85% of 4 Mbit/s through the bottleneck over 500 ms.

| Stack | Down | Up | Delay p95 (ms) |
|---|---|---|---|
| kuic KBR | 0.81 s | 1.26 s | 29 |
| kuic KBR, ProbeRTT skip off | 0.86 s | 1.43 s | 29 |
| kuic KBR, aged estimate off | 0.81 s | 1.26 s | 29 |
| kuic BBR3 | 7.14 s | 0.62 s | 357 |
| kuic CUBIC | stuck | 0.86 s | 606 |
| noq 1.3.5 BBR3 | 3.53 s | 1.07 s | 306 |
| noq 1.3.5 CUBIC | stuck | 0.45 s | 622 |
| quinn 0.11 CUBIC | stuck | 0.41 s | 613 |
| quinn 0.11 BBRv1 | stuck | 0.43 s | 306 |

### Coexistence with a CUBIC upload

Each stack's bulk upload beside a kuic CUBIC upload at 40 ms RTT over a 4 Mbit/s 4x BDP queue for 30 s. Share: the stack's part of the bytes both carried through the bottleneck after warmup (0.5 is fair).

| Stack | Share | Utilization · delay p50/p95/p99 · drops |
|---|---|---|
| kuic KBR | 0.16 | 16% · 130/155/158 ms · 101 |
| kuic KBR, ProbeRTT skip off | 0.16 | 16% · 130/155/158 ms · 101 |
| kuic KBR, aged estimate off | 0.16 | 16% · 130/155/158 ms · 101 |
| kuic BBR3 | 0.30 | 30% · 127/155/158 ms · 122 |
| kuic CUBIC | 0.57 | 57% · 139/156/159 ms · 156 |
| noq 1.3.5 BBR3 | 0.40 | 40% · 136/154/158 ms · 115 |
| noq 1.3.5 CUBIC | 0.55 | 55% · 134/156/159 ms · 157 |
| quinn 0.11 CUBIC | 0.49 | 49% · 136/155/158 ms · 164 |
| quinn 0.11 BBRv1 | 0.48 | 48% · 140/155/158 ms · 157 |

### ECN

A bulk upload at 40 ms RTT over a 4 Mbit/s 16x BDP queue that marks CE once half full, forwarded into each stack's receive-side ECN codepoint. Every stack here reads it.

| Stack | Utilization · delay p50/p95/p99 · drops | CE marks |
|---|---|---|
| kuic KBR | 98% · 0/25/29 ms · 0 | 0 |
| kuic KBR, ProbeRTT skip off | 97% · 0/26/30 ms · 0 | 0 |
| kuic KBR, aged estimate off | 98% · 0/25/29 ms · 0 | 0 |
| kuic BBR3 | 98% · 2/43/48 ms · 0 | 0 |
| kuic CUBIC | 100% · 264/314/323 ms · 17 | 892 |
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
| kuic KBR, ProbeRTT skip off | 45 | 185 | 204 | 0.0 (0.0 dropped) / 1801 | 4.7 | 0 |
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
| kuic KBR | 36 | 123 | 168 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic KBR, ProbeRTT skip off | 36 | 123 | 185 | 0.0 (0.0 dropped) / 1801 | 6.0 | 0 |
| kuic KBR, aged estimate off | 36 | 123 | 168 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic BBR3 | 36 | 123 | 139 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |
| kuic CUBIC | 36 | 123 | 148 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| noq 1.3.5 BBR3 | 36 | 123 | 249 | 0.0 (0.0 dropped) / 1801 | 11.0 | 0 |
| noq 1.3.5 CUBIC | 36 | 123 | 152 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 CUBIC | 36 | 123 | 149 | 0.0 (0.0 dropped) / 1801 | N/A | 0 |
| quinn 0.11 BBRv1 | 36 | 123 | 123 | 0.0 (0.0 dropped) / 1801 | 0.0 | 0 |

#### 4 Mbit/s beside a CUBIC upload (control)

| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |
|---|---|---|---|---|---|---|
| kuic KBR | 1105 | 3542 | 3560 | 1788.7 (1766.7 dropped) / 1801 | 4.0 | 532 |
| kuic KBR, ProbeRTT skip off | 1105 | 3542 | 3560 | 1788.7 (1766.7 dropped) / 1801 | 4.0 | 532 |
| kuic KBR, aged estimate off | 1105 | 3542 | 3560 | 1788.7 (1766.7 dropped) / 1801 | 4.0 | 532 |
| kuic BBR3 | 1334 | 2686 | 3321 | 1788.7 (626.7 dropped) / 1801 | 4.3 | 509 |
| kuic CUBIC | 1457 | 2443 | 2690 | 1785.0 (516.7 dropped) / 1801 | N/A | 541 |
| noq 1.3.5 BBR3 | 1807 | 2814 | 3255 | 1789.3 (1012.7 dropped) / 1801 | 8.3 | 501 |
| noq 1.3.5 CUBIC | 1416 | 2414 | 2660 | 1785.0 (471.0 dropped) / 1801 | N/A | 542 |
| quinn 0.11 CUBIC | 1521 | 2603 | 2792 | 1783.0 (625.3 dropped) / 1801 | N/A | 541 |
| quinn 0.11 BBRv1 | 2205 | 3168 | 3274 | 1782.0 (1433.3 dropped) / 1801 | 6.0 | 534 |

### Simulcast rendition recovery (probing)

A 30 fps sender holds the top rung through the first 5 s, then picks a rung of 250 kbit/s, 1, 2.5, or 4 Mbit/s every 500 ms: the highest the stack's bandwidth estimate covers, stepping down only below 85% of the current rung. Stacks without an estimate follow the congestion window over the RTT, marked `cwnd/RTT`. The 4 Mbit/s path at 40 ms RTT, over a 4x BDP (80 KB) queue, drops to 500 kbit/s after 10 s and returns after 30 s; the run ends at 50 s. Down: until the sender picks a rung the path carries. Up: until it picks the top rung again, or `early` when it was already back on the top rung at the last pick before the path returned. Overhead: native probe bytes per media byte.

#### Alone

| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |
|---|---|---|---|---|---|---|---|
| kuic KBR | estimate | 1.20 s | stuck | 0.0% | 510 | 105.0 (62.7 dropped) / 1501 | N/A |
| kuic KBR + probe | estimate | 1.20 s | stuck | 1.5% | 510 | 105.0 (62.7 dropped) / 1501 | N/A |
| kuic KBR, ProbeRTT skip off | estimate | 1.20 s | stuck | 0.0% | 610 | 127.3 (67.3 dropped) / 1501 | N/A |
| kuic KBR, aged estimate off | estimate | 1.20 s | stuck | 0.0% | 510 | 105.0 (62.7 dropped) / 1501 | N/A |
| kuic BBR3 | estimate | 14.20 s | stuck | 0.0% | 2446 | 498.0 (411.7 dropped) / 1501 | N/A |
| kuic CUBIC | cwnd/RTT | 1.53 s | 2.37 s | 0.0% | 3131 | 567.0 (183.3 dropped) / 1501 | N/A |
| noq 1.3.5 BBR3 | estimate | 16.03 s | stuck | N/A | 2708 | 665.0 (447.3 dropped) / 1501 | N/A |
| noq 1.3.5 CUBIC | cwnd/RTT | 1.53 s | 2.03 s | N/A | 2519 | 567.0 (179.7 dropped) / 1501 | N/A |
| quinn 0.11 CUBIC | cwnd/RTT | 1.37 s | 1.70 s | N/A | 2626 | 616.7 (134.0 dropped) / 1501 | N/A |
| quinn 0.11 BBRv1 | estimate | 0.03 s (2/3 stuck) | 2/3 early, 1/3 stuck | N/A | 2037 | 784.3 (379.0 dropped) / 1501 | N/A |

#### Beside a CUBIC upload

| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |
|---|---|---|---|---|---|---|---|
| kuic KBR | estimate | 0.03 s | stuck | 0.0% | 3187 | 1157.0 (848.0 dropped) / 1501 | 0.92 |
| kuic KBR + probe | estimate | 0.03 s | stuck | 0.8% | 3474 | 1208.7 (819.3 dropped) / 1501 | 0.91 |
| kuic KBR, ProbeRTT skip off | estimate | 0.03 s | stuck | 0.0% | 3187 | 1157.0 (848.0 dropped) / 1501 | 0.92 |
| kuic KBR, aged estimate off | estimate | 0.03 s | stuck | 0.0% | 3187 | 1157.0 (848.0 dropped) / 1501 | 0.92 |
| kuic BBR3 | estimate | 4.53 s | stuck | 0.0% | 3305 | 951.3 (580.0 dropped) / 1501 | 0.86 |
| kuic CUBIC | cwnd/RTT | 1.37 s | 16.03 s (2/3 stuck) | 0.0% | 2984 | 1120.7 (270.3 dropped) / 1501 | 0.48 |
| noq 1.3.5 BBR3 | estimate | 17.28 s (1/3 stuck) | stuck | N/A | 3618 | 933.7 (659.3 dropped) / 1501 | 0.76 |
| noq 1.3.5 CUBIC | cwnd/RTT | 1.03 s | stuck | N/A | 3153 | 1083.3 (316.3 dropped) / 1501 | 0.52 |
| quinn 0.11 CUBIC | cwnd/RTT | 1.20 s | 2.03 s (2/3 stuck) | N/A | 3302 | 916.7 (468.7 dropped) / 1501 | 0.63 |
| quinn 0.11 BBRv1 | estimate | stuck | early | N/A | 3071 | 1479.0 (1125.7 dropped) / 1501 | 0.37 |

<!-- cc-sim results end -->
