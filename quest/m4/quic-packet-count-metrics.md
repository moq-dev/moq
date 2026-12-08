# [S] Track and guard UDP packet, ACK, PING, and syscall counts across kuic, moq-bench, and scale-sim

## Goal

UDP packets sent/received, ACK and PING counts, bytes-per-packet efficiency, and GSO/syscall batch ratios (`datagrams / ios`) are recorded in `moq-bench` and `scale-sim` output and asserted in `kuic` sim regression tests (including a zero-PING assertion for active sessions), so packet-count bloat shows up beside CPU and latency regressions.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the `kuic` audit + user packet-count tracking request):

- ✅ Goal confirmed across `kuic` sim tests/benches, `moq-bench`, and `scale-sim` (rejected: `kuic` tests/benches only; drop).
- ✅ No separate keep-alive quest: native `kuic` re-arms each path's `PathTimer::KeepAlive` on every packet it receives (including ACK-only), skips a probe when it sent something ack-eliciting within the interval, and resets `Timer::Idle` on every received packet, and [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) derives the probe and `Stale` from `idle_timeout` and `ping_interval`; add a zero-PING assertion for active one-way and bidirectional sessions here (rejected: also changing QMux's 1 s `QX_PING` probe now).
- Joins `m4` as test, benchmark, and `moq-bench` reporting infrastructure after the 0.22 cut.

Guidance:

- **`kuic` sim tests & benches**: Add deterministic sim tests on unidirectional media, bidirectional chat/conferencing, and idle-vs-active sessions that assert upper bounds on `stats.udp_tx.datagrams`, `stats.udp_tx.ios`, `stats.frame_tx.acks`, `stats.frame_tx.ping`, and bytes per datagram. The zero-PING assertion counts keep-alive probes only: MTU-discovery probes and other `PING`s bump the same `frame_tx.ping` counter on a healthy active session, so subtract `path.sent_plpmtud_probes` or take a post-handshake delta with MTU discovery off, and give `frame_tx.ping` only an upper bound. The probe timer is armed from the last packet heard from the peer ([moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130)), and a probe it fires is deferred to an interval after the latest ack-eliciting send; `Timer::Idle` also restarts on the first ack-eliciting send after a received packet (RFC 9000 section 10.1), so a test expecting the idle deadline must count that send (found re-reviewing [moq-dev/moq#9707](https://github.com/moq-dev/moq/pull/9707) and [#9708](https://github.com/moq-dev/moq/pull/9708)).
- **`udp_tx.ios` is a logical transmit count**: the core counts one `Transmit` before any socket call, so cross-connection `sendmmsg` batching cannot change `datagrams / ios`. Count physical `sendmsg`/`sendmmsg` calls and datagrams at the socket or driver boundary (`kuic-sock`, the `moq-tokio`/`moq-uring` send paths) for the batching ratio, and keep `ios` labeled as core transmits (found re-reviewing [moq-dev/moq#9707](https://github.com/moq-dev/moq/pull/9707) and [#9708](https://github.com/moq-dev/moq/pull/9708)).
- **`rs/moq-bench`**: Surface aggregated QUIC transport counters (`udp_tx_datagrams`, `udp_tx_ios`, `udp_rx_datagrams`, `ack_frames_tx`, `ping_frames_tx`, and the driver's syscall count) in `rs/moq-bench/src/stats.rs` JSONL output and interval logs. `moq-bench` sees only `moq_net::session::Stats` (through `moq_tokio::Connection`), which carries datagrams and bytes but no ACK, PING, or transmit counts, so add them there as `Option<u64>` fields (`None` on other transports), summed across reconnected sessions, with the JS and `moq-ffi` mirrors (found re-reviewing [moq-dev/moq#9707](https://github.com/moq-dev/moq/pull/9707) and [#9708](https://github.com/moq-dev/moq/pull/9708)).
- **`scale-sim`**: Include total packets, ACKs, and `datagrams / ios` per viewer in the audience-scale report alongside instructions, memory, and bytes.

Public API: additive `Option<u64>` fields on `moq_net::session::Stats`, mirrored in JS and `moq-ffi`; `moq-bench` JSONL adds new fields. Wire: none.

## Related

- [Fewer ACKs and tail-room piggybacking](/quest/m3/quic-ack-packing-and-pto-duplication.md) - directly lowers ACK and total packet counts
- [Audience-scale simulation](/quest/m4/scale-sim/README.md) - consumes per-viewer packet counts
- [Cross-connection `sendmmsg` batching in `moq-tokio`](/quest/m4/tokio-sendmmsg-batch.md) - directly raises `datagrams / ios`
