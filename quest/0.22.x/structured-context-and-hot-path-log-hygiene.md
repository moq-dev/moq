# [M] Add missing broadcast/track/group context and rate-limit hot-path warnings in moq-net, kuic, and gateways

## Goal

Stop packet-rate and peer-driven `WARN` log floods from saturating disk or journald during incidents (`kuic` qlog write failures, `moq-uring` malformed/truncated UDP receives, `moq-webrtc` datagram send failures, `moq-rtsp` RTP loss, `moq-mux` MPEG-TS CRC errors), and attach missing `broadcast`/`track`/`group`/`subscribe` context to control-plane and error logs in `moq-net` (`model/*`, `ietf/*`, `transport/open.rs`, and remaining `lite/*` sites) and `moq-tokio` QUIC drivers without adding per-frame allocations.

Non-goals: duplicating `moq-net` Lite control-plane spans or `/metrics` counters owned by [relay-stall-failover-and-nodes-observability](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md), or modifying HLS rendition warnings owned by [hls-log-once](/quest/0.24/hls-log-once.md).

## Plan

Verified state on `main`:
- **Unthrottled hot-path `WARN` spam**:
  - `rs/kuic/src/connection/qlog.rs:37`: `warn!("could not emit qlog event: {e}");` fires on every packet (`PacketSent`, `PacketReceived`, `PacketLost`, `RecoveryMetrics`) whenever the qlog writer returns an error (such as `ENOSPC`), flooding logs at packet rate.
  - `rs/moq-uring/src/udp.rs:1681,1685,1689,1721,1730`: `tracing::warn!` fires on every malformed or truncated `recvmsg` completion without throttling (whereas `SockShared::lost` at `:665` already rate-limits via `LOST_LOG_INTERVAL`).
  - `rs/moq-webrtc/src/ice/agent.rs:219,226` and `rs/moq-webrtc/src/rate/egress.rs:344`: `tracing::warn!(%err, %dst, "send failed")` fires per datagram on a failing peer route with no rate limit.
  - `rs/moq-rtsp/src/client.rs:1297`: `tracing::warn!(stream_id, loss, "RTP packets lost, waiting for the next keyframe")` fires unthrottled on every RTP sequence gap.
  - `rs/moq-mux/src/container/ts/import.rs:900,3192` and `rs/moq-mux/src/container/ts/programs.rs:811`: `tracing::warn!(pid = ..., "dropped a PSI section with a bad CRC")` fires unthrottled per corrupted TS packet.
- **Context-free or under-attributed errors/warnings**:
  - `rs/moq-net/src/model/track/reuse.rs:73` (`track name reused inconsistently`), `rs/moq-net/src/model/track/producer.rs:141` (`GROUP passes over a group that arrived`), `rs/moq-net/src/model/track/producer.rs:2473` (`track::Producer dropped without finish()`), `rs/moq-net/src/model/track/state/readers.rs:236` (`new group requested`), and `rs/moq-net/src/model/origin/front.rs:1564` (`aborting track`) omit `broadcast` (and `:141` / `:236` omit `track` as well).
  - `rs/moq-net/src/transport/open.rs:351` (`reset a lower-ranked stream to make room`) logs only opaque `?lowest` and `waiting = ?rank`, with no `broadcast`/`track`/`group` or subscribe ID to tell which stream was preempted.
  - `rs/moq-net/src/ietf/subscriber/ingest.rs:13,20,132,153,206,211,286,293,300,390,426,495,553,1010,1079,1111,1129,1881,2173,2210,2244,2248,2509,2526` and `rs/moq-net/src/ietf/publisher/{subscribe.rs:2166-2678,payload.rs:883,advertise.rs:1421-1489}` emit ~30 warnings/debugs without `broadcast`, `track`, and/or `group`; `rs/moq-net/src/ietf/message.rs:170`, `rs/moq-net/src/lite/message.rs:79`, and `rs/moq-net/src/lite/error.rs:21` omit stream/request context.
  - `rs/moq-net/src/lite/subscriber/{ingest.rs:30,464,state.rs:611,848,fills.rs:1008-1266,sub_fill.rs:546,575}` and `rs/moq-net/src/lite/publisher/serve_group.rs:403,952,1007` omit `broadcast`, `track`, and/or `subscribe_id`.
  - `rs/moq-tokio/src/quic/driver/endpoint.rs:217` and `rs/moq-tokio/src/quic/driver/connection.rs:70` emit `tracing::error!("I/O error: {e}")` with no local/remote address or handle context.

Implementation:
1. **Rate-limit hot-path warnings (`rs/kuic`, `rs/moq-uring`, `rs/moq-webrtc`, `rs/moq-rtsp`, `rs/moq-mux`)**:
   - In `rs/kuic/src/connection/qlog.rs:37`, warn once per stream (or on powers of two / fixed interval) and track dropped-event count in an `AtomicU64` exposed on `QlogStream` so disk-full errors cannot flood logs.
   - In `rs/moq-uring/src/udp.rs:1681-1730`, rate-limit malformed/truncated receive warnings on `SockShared` using `LOST_LOG_INTERVAL` (matching `lost()` at `:665`) and log the suppressed count on the next emitted warning.
   - In `rs/moq-webrtc/src/{ice/agent.rs:219,226,rate/egress.rs:344}`, `rs/moq-rtsp/src/client.rs:1297`, and `rs/moq-mux/src/container/ts/{import.rs:900,3192,programs.rs:811}`, throttle repeated warnings by power-of-two counts or interval, reporting cumulative count so loss spikes remain visible without flooding stderr.
2. **Complete `broadcast`/`track`/`group`/`subscribe` attribution (`rs/moq-net`, `rs/moq-tokio`)**:
   - Attach `broadcast` (or `path = %self.path` in `front.rs:1564`) and `track` on `rs/moq-net/src/model/{track/reuse.rs:73,track/producer.rs:141,2473,track/state/readers.rs:236,origin/front.rs:1564}`.
   - Carry lightweight debug/context metadata (or log at the caller in `lite/publisher/run.rs` / `ietf/publisher`) so `rs/moq-net/src/transport/open.rs:351` stream preemptions identify the preempted and waiting `subscribe`/`track`/`group` without hot-path string formatting.
   - Add `broadcast`, `track`, `subscribe`/`fill`, and `group` fields across the listed `rs/moq-net/src/ietf/*` and remaining `rs/moq-net/src/lite/*` sites, and include `remote`/`local`/`handle` on `rs/moq-tokio/src/quic/driver/{endpoint.rs:217,connection.rs:70}`.
   - Keep existing log levels intact (never promote high-frequency `debug!`/`trace!` sites to `info!`/`warn!`), ensure zero new string allocations or span enters occur on per-frame payload paths, and never log sensitive values (tokens, query strings, stream keys, auth headers, or raw peer payloads; escape peer-controlled identifiers with `tracing::field::debug`).

Verification:
- Unit tests confirming:
  - A failing `io::Write` in `kuic::connection::qlog` emits one warning (or throttled count) across 1,000 events and records exact dropped event count.
  - Repeated bad-CRC TS PSI packets, WebRTC send errors, and io_uring truncated receives emit throttled warnings with cumulative counts rather than one line per packet.
  - `moq-net` model/IETF/Lite error-path tests assert `broadcast`, `track`, and `group` appear in captured tracing output.
- Run `quest gate cargo test -p kuic -p moq-net -p moq-tokio -p moq-uring -p moq-webrtc -p moq-rtsp -p moq-mux`.

Public API: none (additive internal/optional `QlogStream::dropped()` accessor if needed). Wire: none.

## Related

- [Expose cache-eviction, route-failover, preemption, and /nodes error telemetry](/quest/0.22.x/relay-stall-failover-and-nodes-observability.md) - owns `moq-net` Lite control-plane spans and Prometheus preemption/failover counters
- [Log an HLS export failure once, where it is recorded](/quest/0.24/hls-log-once.md) - owns HLS export warning deduplication
- [Correlate QUIC connection IDs, io_uring drivers, W3C traceparent, and gateway spans end-to-end](/quest/0.22.x/relay-quic-and-trace-correlation.md) - pairs inner structured fields with outer session and gateway spans
