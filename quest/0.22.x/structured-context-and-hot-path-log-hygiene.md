# [S] Rate-limit packet-rate hot-path WARN floods in kuic, moq-uring, and gateways

## Goal

Stop packet-rate and peer-driven `WARN` log floods from saturating disk or journald during incidents across five verified unthrottled sites (`kuic` qlog write failures, `moq-uring` malformed/truncated UDP receives, `moq-webrtc` datagram send failures, `moq-rtsp` RTP loss, and `moq-mux` MPEG-TS bad-CRC PSI sections), without adding per-frame allocations.

Non-goals: sweeping unrelated `debug!`/`warn!` call sites across `moq-net/src/ietf/*` or `lite/*` for extra context fields (low-value churn; Lite control-plane spans stay owned by [relay-stall-failover-and-nodes-observability](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md)), or modifying HLS rendition warnings (owned by [hls-log-once](/quest/0.24/hls-log-once.md)).

## Plan

Verified unthrottled hot-path `WARN` spam on `main`:
- `rs/kuic/src/connection/qlog.rs:37`: `warn!("could not emit qlog event: {e}");` fires on every packet (`PacketSent`, `PacketReceived`, `PacketLost`, `RecoveryMetrics`) whenever the qlog writer returns an error (such as `ENOSPC`), flooding logs at packet rate.
- `rs/moq-uring/src/udp.rs:1681,1685,1689,1721,1730`: `tracing::warn!` fires on every malformed or truncated `recvmsg` completion without throttling (whereas `SockShared::lost` at `:665` already rate-limits via `LOST_LOG_INTERVAL`).
- `rs/moq-webrtc/src/ice/agent.rs:219,226` and `rs/moq-webrtc/src/rate/egress.rs:344`: `tracing::warn!(%err, %dst, "send failed")` fires per datagram on a failing peer route with no rate limit.
- `rs/moq-rtsp/src/client.rs:1297`: `tracing::warn!(stream_id, loss, "RTP packets lost, waiting for the next keyframe")` fires unthrottled on every RTP sequence gap.
- `rs/moq-mux/src/container/ts/import.rs:900,3192` and `rs/moq-mux/src/container/ts/programs.rs:811`: `tracing::warn!(pid = ..., "dropped a PSI section with a bad CRC")` fires unthrottled per corrupted TS packet.

Implementation:
- In `rs/kuic/src/connection/qlog.rs:37`, warn once per stream (or on powers of two / fixed interval) and count suppressed errors so disk-full failures cannot flood logs at packet rate.
- In `rs/moq-uring/src/udp.rs:1681-1730`, rate-limit malformed/truncated receive warnings on `SockShared` using `LOST_LOG_INTERVAL` (matching `lost()` at `:665`) and report the suppressed count on the next emitted warning.
- In `rs/moq-webrtc/src/{ice/agent.rs:219,226,rate/egress.rs:344}`, `rs/moq-rtsp/src/client.rs:1297`, and `rs/moq-mux/src/container/ts/{import.rs:900,3192,programs.rs:811}`, throttle repeated warnings by power-of-two counts or fixed interval, reporting cumulative counts so loss spikes remain visible without flooding stderr.

Verification:
- Unit tests confirming:
  - A failing `io::Write` in `kuic::connection::qlog` emits one warning (or throttled count) across 1,000 events rather than 1,000 log lines.
  - Repeated bad-CRC TS PSI packets, WebRTC send errors, and `io_uring` truncated receives emit throttled warnings with cumulative counts rather than one line per packet.
- Run `quest gate cargo test -p kuic -p moq-uring -p moq-webrtc -p moq-rtsp -p moq-mux`.

Public API: none. Wire: none.

## Related

- [Expose cache-eviction, route-failover, preemption, and /nodes error telemetry](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md) - owns `moq-net` Lite control-plane spans and Prometheus preemption/failover counters
- [Log an HLS export failure once, where it is recorded](/quest/0.24/hls-log-once.md) - owns HLS export warning deduplication
- [Correlate QUIC ODCIDs on qlog and driver spans and honor explicit RUST_LOG target overrides](/quest/0.22.x/relay-quic-and-trace-correlation.md) - pairs inner driver correlation with explicit `RUST_LOG` overrides
