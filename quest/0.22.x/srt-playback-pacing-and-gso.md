# [M] Coarsen moq-srt playback pacing and send with GSO

## Goal

Profile steady-state `moq-srt` playback CPU on current `kodecs-srt`, coarsen `moq-srt` send pacing to hand over each 25 ms MPEG-TS slot together (capping bursts at high bitrates), and drain all ready SRT packets into GSO sends (`UDP_SEGMENT`), cutting wakeups and `sendto` syscalls per player several-fold with unchanged receiver PCR output spacing and no added loss through a shallow bufferbloat bottleneck. Leaves cross-player `sendmmsg` batching to [moq-dev/moq#9705](https://github.com/moq-dev/moq/issues/9705) and excludes `moq-webrtc`.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ Combine [moq-dev/moq#13014](https://github.com/moq-dev/moq/issues/13014) (steady-state SRT playback CPU profile and fix) and [moq-dev/moq#13033](https://github.com/moq-dev/moq/issues/13033) (coarsened send pacing and GSO) into one quest accepting up to 25 ms send-slot coarsening plus GSO, leaving cross-player `sendmmsg` to [moq-dev/moq#9705](https://github.com/moq-dev/moq/issues/9705) and excluding `moq-webrtc` (rejected: coarsening pacing first and measuring before GSO; keeping `#13014` separate).

Background: Swapping `srt-tokio` 0.4.4 for `kodecs-srt` ([moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185)) regressed steady-state 720p30 SRT playback CPU (~2.5x on `kodecs-srt` 0.4.1). On `75379890ca` with `kodecs-srt` 0.6.1 (aarch64 Linux, 8-32 FFmpeg/libsrt players at 2.6 Mbps), `moq_srt::Server` still runs ~268 media `sendto`, 75 ACK2 `sendto`, 133 `epoll_pwait`, and 126 tokio wakes per player per second (~2.8 ms CPU/player/s, ~41% kernel, `clock_gettime` 4.8% as the largest user symbol) with a mean of 1.3 packets per <1 ms cluster. Three layers currently prevent batching:
- `ts::Export::poll_output` (`rs/moq-mux/src/container/ts/export.rs:80,2378-2430`) spreads each fixed 25 ms `PCR_INTERVAL` slot into 7-TS-packet (1,316 B) runs across the interval via `Spread::poll_take(..., false)`. `ts::Release` (`rs/moq-mux/src/container/ts/release.rs:184-275,503`) spreads passthrough objects over intervals up to 100 ms (`SPREAD`) with `Spread::poll_take(..., true)`, which coalesces overdue runs but still emits on-time 7-TS-packet runs individually across the object's span.
- `Task::run` (`rs/moq-srt/src/srt.rs:189,235-295`) reads one `(Instant, Bytes)` payload per `select!` turn, pops one packet via `connection.next_packet(now)`, and awaits one `send_to` syscall per datagram (`rs/moq-srt/src/srt/udp.rs:64-73`).
- In `kodecs-srt` 0.6.1, `Sender::handle_data` (`src/protocol/sender/mod.rs:141-146,220`) sets `snd_period` from `LiveBandwidthMode::Unlimited` (~10 µs/packet after the initial 1 ms period), and `Timers::check_snd` (`src/protocol/time/mod.rs:85-95`, called from `DuplexConnection::check_timers` at `src/connection/mod.rs:478`) resets the timer on idle-to-busy and returns `Some(1)` (one packet per `snd_period` wake, apart from the 16th-packet probe), which drips a burst back out one packet at a time.

Guidance:

1. **Profile current `kodecs-srt` and check upstream sender pacing first**:
   - Reproduce the steady-state playback CPU profile on current `kodecs-srt` using both `rs/moq-srt/benches/srt_gateway.rs` and the real-UDP multi-player probe from [moq-dev/moq#13033](https://github.com/moq-dev/moq/issues/13033#issuecomment-7941317287) to confirm no other avoidable user-space wakeups, copies, or timer churn dominate alongside the per-packet send path.
   - Inspect `kodecs-srt` 0.6.1's `Timers::check_snd` (`src/protocol/time/mod.rs:85-95`) and `DuplexConnection::pace` (`src/connection/mod.rs:477-483`): verify that pushing a multi-packet 25 ms slot via `handle_data_input` still releases only 1 packet per `snd_period` timer wake. If `kodecs-srt` blocks draining a slot burst in one turn, file a `moq-dev/kodecs` issue (checking [moq-dev/kodecs#439](https://github.com/moq-dev/kodecs/issues/439) and keeping [moq-dev/kodecs#435](https://github.com/moq-dev/kodecs/issues/435)'s vanished-peer behavior intact) for a bounded burst-release allowance or pacing-window hook, and add a `Waiting` entry if `moq-srt` must wait for that `kodecs-srt` release bump before GSO can batch media packets.
2. **Coarsen send pacing without altering timestamps**:
   - `Egress::push` (`rs/moq-srt/src/server.rs:173-204`) already stamps each semantic payload with its `moq_mux::Pacer` origin time, and SRT's receiver TSBPD releases on `timestamp + latency`. Hand each 25 ms TS slot over together to `moq-srt` (for example via an additive slot-batching mode on `ts::Export`/`ts::Release` or coalescing in `moq-srt`'s TS subscriber so non-SRT callers keeping smooth byte pacing remain unchanged).
   - Cap the burst size per send batch so high-bitrate streams split large 25 ms slots into bounded chunks rather than overflowing shallow queues (at 2.6 Mbps a slot is ~6 packets; holding at most one 25 ms slot adds <=25 ms latency).
   - For passthrough (`Egress::Passthrough` in `rs/moq-srt/src/server.rs:174`, `ts::Release`), preserve each run's original PCR-derived release time as the SRT origin timestamp instead of stamping `now`, so batching the send keeps receiver PCR spacing intact.
3. **Drain ready packets and send via GSO (`UDP_SEGMENT`)**:
   - In `Task::run` (`rs/moq-srt/src/srt.rs:235-295`), drain every ready outgoing payload from `outgoing` (`try_recv`) into `handle_data_input` before sending, then drain all packets `connection.next_packet(now)` yields in one turn rather than awaiting `send_to` per packet.
   - Coalesce consecutive same-size media datagrams (plus a shorter trailing datagram, matching `UDP_SEGMENT` rules) to the same `(destination, src_ip)` into one `kuic_sock::udp::Transmit` with `segment_size` (`rs/kuic-sock/src/udp/mod.rs:140`), capped to the socket's current `max_gso_segments()`. On platforms where `kuic-sock` reports `max_gso_segments() == 1` (such as macOS, where `rs/kuic-sock/src/udp/unix.rs:745-749` ignores `segment_size`, or after `UdpSocketState` disables GSO on Linux/Android `EIO`/`EINVAL`), send individual datagrams with `segment_size: None` rather than concatenating them. Send ACK2s and other odd-sized control packets in their own transmit.
   - Wire `Socket::Host` in `rs/moq-srt/src/srt/udp.rs` through `kuic_sock::udp::UdpSocketState` and pass `segment_size` through `Socket::Fed` (added by [moq-dev/moq#13042](https://github.com/moq-dev/moq/pull/13042), which already wraps `kuic_sock::udp::Transmit`). Because `UdpSocketState::new` (`rs/kuic-sock/src/udp/unix.rs:84-120`) currently turns on `UDP_GRO` and forbids IP fragmentation (`IP_PMTUDISC_PROBE` / `IPV6_MTU_DISCOVER` / `IP_DONTFRAG`), add a constructor/option in `kuic-sock` for SRT's standalone sockets so that:
     - **Fragmentation remains allowed** (SRT uses fixed 1,316-byte payloads and does no PMTUD, so forbidding fragmentation causes `EMSGSIZE` blackholes on 1,280-byte MTU tunnels).
     - **GRO cannot corrupt SRT receives**: either leave `UDP_GRO` disabled on standalone SRT sockets via that option, or move `Socket::Host` receives to `UdpSocketState::recv` and split each buffer by `meta.stride` before `Packet::parse`.
   - Split GSO transmits by `segment_size` in `Socket::Sim` so `srt_gateway` exercises the batching path.
   - Coordinate with `/quest/0.22.x/srt-rate-handle.md`, which hooks `next_packet_with` on the same drain loop.
4. **Verification**:
   - Measure before and after on the same multi-player real-UDP setup (8 and 32 FFmpeg/libsrt players, loopback plus a real NIC where available): report media/control `sendto`, `epoll_pwait`, wakeups per player per second, and CPU ms/player/s; confirm wakeups and media `sendto` syscalls drop several-fold.
   - Verify SRT receiver output PCR spacing is unchanged for both remux and passthrough modes.
   - Run `cargo bench -p moq-srt --bench srt_gateway` (`clean` and `bloated`, 1/8/32 streams, `plain` and `aes`) and verify loss and retransmissions do not rise through the shallow 50 ms `bloated` bottleneck.
   - Add socket tests covering (a) `max_gso_segments() == 1` sending unconcatenated datagrams, (b) Linux loopback multi-packet SRT ingest verifying `Packet::parse` never sees coalesced GRO datagrams as one packet, and (c) standalone SRT sockets preserving IP fragmentation (verifying `may_fragment` / a 1,280-byte MTU path does not fail with `EMSGSIZE`).

Public API: additive `kuic_sock::udp::UdpSocketState` option/constructor for SRT sockets keeping IP fragmentation allowed (and optional GRO opt-out), plus an optional additive slot-batching mode on `ts::Export`/`ts::Release` if exposed publicly. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13042](https://github.com/moq-dev/moq/pull/13042) merges to `main` (edits `rs/moq-srt/src/srt.rs` and `rs/moq-srt/src/srt/udp.rs` on the same send path and adds `Socket::Fed` backed by `kuic_sock::udp::Transmit`); check `gh pr view 13042 -R moq-dev/moq --json state`.

## Closes

- [#13033](https://github.com/moq-dev/moq/issues/13033)
- [#13014](https://github.com/moq-dev/moq/issues/13014)

## Related

- [moq-sock: send many transmits in one sendmmsg](https://github.com/moq-dev/moq/issues/9705) - follow-on cross-player batching across a shared listener socket
