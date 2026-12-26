# [M] Enrich kuic qlog events and add bounded in-memory flight-recorder dump on moq-relay

## Goal

Make unexpected 3 AM live stalls reproducible on demand without flooding disk or taxing idle relays by enriching `kuic` qlog with flow-control, stream-reset, congestion-state, and connection-close events (strictly zero-cost when qlog is disabled), moving `moq-tokio`'s qlog off unbuffered global-mutex file writes onto a bounded non-blocking sink with optional disk caps, and adding an opt-in, disabled-by-default bounded in-memory flight-recorder ring buffer dumpable per session on `moq-relay`'s opt-in trusted internal listener.

Non-goals: enabling flight-recorder memory retention or disk packet captures by default, publishing flight-recorder or `qlog` diagnostics to MoQ tracks or the public customer listener (`web.rs`), adding mutating per-session live `qlog` capture toggles on `/sessions` (split into a separate quest if needed later), or recording/exporting credentials (`query`, `token`, `Authorization`, `Cookie`, RTMP stream keys, LAN credentials) or raw peer payloads.

## Plan

Verified state on `main`:
- **Sparse `kuic` qlog events (`rs/kuic/src/connection/qlog.rs:1-153`)**: `QlogSink` emits only 4 event types (`QuicMetricsUpdated`, `QuicPacketSent`, `QuicPacketReceived`, `QuicPacketLost`) and leaves `frames: None` on every packet event. Flow-control stalls (`DataBlocked`, `StreamDataBlocked`, `StreamsBlocked`), stream aborts (`ResetStream`, `StopSending`), negotiated transport parameters (`ParametersSet`), congestion-controller state transitions (`CongestionStateUpdated` for KBR/BBRv3), `DatagramDropped`, and `ConnectionStarted`/`ConnectionClosed` (close code & reason) are completely absent from qlog traces.
- **Unbounded `moq-tokio` qlog with crash-freshness tradeoff (`rs/moq-tokio/src/quic/backend.rs:77-101`, `rs/kuic/src/connection/qlog.rs:35`)**: every connection on a Tokio endpoint contends on one `Arc<Mutex<QlogStreamer>>` performing unbuffered `write(2)` syscalls directly on the QUIC I/O thread into one endlessly growing `.sqlog` file with no rotation or size limit. Those writes are deliberately unbuffered so killing a stuck process (`SIGKILL`) does not lose the tail of the trace (`backend.rs:92`). Meanwhile `rs/moq-uring/src/quic/qlog.rs:29-39,273` uses a dedicated background writer thread with a 64 MiB staging cap (`MEMORY_MAX`), but holds up to 8 KiB per trace until the chunk fills, flushes, or drops, and is also unbounded on disk.
- **No retroactive stall capture**: when a live viewer reports a stall at 3 AM, enabling `RUST_LOG=debug` or `--quic-qlog` only helps *after* a restart and risks overwhelming CPU/disk under load; neither `moq-net` nor `moq-relay` keeps a bounded per-session ring buffer of recent control-plane and transport transitions. Moreover, `Registration::drop` (`rs/moq-relay/src/session.rs:144`) removes a session immediately on close, so any post-mortem endpoint must retain a bounded cache of recently closed recorders.

Implementation:
1. **Enrich `kuic` qlog (`rs/kuic/src/connection/qlog.rs` and call sites in `rs/kuic/src/connection/`)**:
   - Emit low-frequency stall-critical qlog events when `QlogSink` is active (zero work when disabled):
     - `ConnectionStarted`, `ParametersSet` (local & remote `max_data`, `max_streams`, `max_idle_timeout`), and `ConnectionClosed` (error code, reason, trigger)
     - Flow-control & stream control events: `DataBlocked`, `StreamDataBlocked`, `StreamsBlocked`, `ResetStream`, `StopSending` (either as qlog `frames` on packets containing control/reset frames or dedicated qlog stream/control events)
     - `CongestionStateUpdated` when BBRv3/KBR changes phase (e.g. `Startup`, `Drain`, `ProbeBW`, `ProbeRTT`, delay step-down) and `DatagramDropped` / `PacketDropped`
2. **Bounded non-blocking qlog sink for `moq-tokio` with short-interval flush + disk cap (`rs/moq-tokio/src/quic/backend.rs`, shared or mirrored from `rs/moq-uring/src/quic/qlog.rs`)**:
   - Move `moq-tokio`'s `apply_qlog` off synchronous file writes on the QUIC I/O thread onto the background writer + bounded staging memory design from `rs/moq-uring/src/quic/qlog.rs`.
   - Preserve `backend.rs:92`'s `SIGKILL` freshness guarantee on both runtimes by flushing partially filled staged buffers to disk on a short interval (e.g. 100-250 ms) and on `ConnectionClosed`, so sparse tail events reach disk without waiting for an 8 KiB chunk to fill or a clean shutdown.
   - Support an optional per-file / total byte ceiling (rotating or bounding disk usage so `--quic-qlog` cannot fill a host filesystem).
3. **Opt-in bounded in-memory flight-recorder ring buffer & read-only dump endpoint (`rs/moq-net`, `rs/moq-relay/src/config.rs`, `rs/moq-relay/src/session.rs`, `rs/moq-relay/src/internal.rs`)**:
   - Gate the flight recorder behind an explicit opt-in relay config flag (disabled by default, paying zero per-connection idle RAM and zero event-recording work when disabled so relays prioritizing minimum idle footprint stay unaffected).
   - When enabled, maintain a fixed-capacity ring buffer of compact, plain-data events per session (strictly bounded per session and globally across the relay per `AGENTS.md`, e.g. 64 events/session with a global byte ceiling, evicting oldest entries with a `dropped` sequence counter):
     - Control-plane & lifecycle events: `negotiated` (version, transport, CC, `quic_cid`), `auth_revalidated` / `caps_changed`, `subscribe_open` / `subscribe_end` (`broadcast`, `track`, `subscribe_id`), `route_switch`, `group_skipped` / `group_evicted` / `stream_preempted`, `goaway`, `session_closed`.
     - Transport transition/periodic snapshots: `rtt`, `min_rtt`, `cwnd`, `estimated_send_rate`, `lost_bytes`, `credit_stalls`, `cwnd_blocked_us`, `pacing_blocked_us`, `streams_evicted`.
     - Never record or emit credentials (`query`, `token`, `Authorization`, `Cookie`, RTMP stream keys, LAN credentials), unredacted URLs, or raw peer payloads, and never publish flight-recorder data over MoQ tracks.
   - When enabled, retain a small bounded FIFO ring of recently closed sessions' flight recorders in `crate::session::Registry` (e.g. up to 256 closed sessions, bounded by the global flight-recorder byte cap, evicting oldest first) so post-mortem dumps survive viewer disconnects and page reloads after `Registration::drop` (`rs/moq-relay/src/session.rs:144`).
   - Expose read-only `GET /sessions/{id}/flight-recorder` strictly on `moq-relay`'s opt-in trusted `internal` listener (`rs/moq-relay/src/internal.rs`, inheriting its loopback/no-Origin/authority guard), returning `404` when disabled, unknown, or evicted, and returning the live or recently closed session's `View`, final/current stats, and ring-buffer events (with `dropped` count) as JSON when enabled.

Verification:
- Unit and integration tests in `rs/kuic`, `rs/moq-tokio`, and `rs/moq-relay`:
  - `kuic` qlog tests verifying `ParametersSet`, `ConnectionClosed`, `ResetStream`/`DataBlocked`, and `CongestionStateUpdated` parse as valid qlog JSON-SEQ records and do zero work when disabled.
  - `moq-tokio` and `moq-uring` qlog tests verifying non-blocking writes under a slow/failing sink, disk/memory caps enforced without panicking or stalling connections, and small/sparse events reaching disk promptly without closing the endpoint or dropping the trace.
  - `moq-relay` internal endpoint tests verifying flight-recorder recording is disabled by default (`GET /sessions/{id}/flight-recorder` returns `404` with zero ring allocation), and when opted in captures subscribe/evict/preempt/stall/close transitions, still returns the timeline *after* a session closes (evicting oldest closed recorders once the closed-session cap is reached), enforces its per-session ring bound (`dropped` count), strips credentials/tokens/query strings, and rejects cross-origin/wrong-authority requests.
- Run `quest gate cargo test -p kuic -p moq-net -p moq-tokio -p moq-uring -p moq-relay` and `quest gate just api-diff --deny`.

Public API: additive (opt-in flight-recorder config flag, disabled by default; new read-only `internal` listener route `GET /sessions/{id}/flight-recorder`). Wire: none.

## Related

- [Correlate QUIC connection IDs, io_uring drivers, W3C traceparent, and gateway spans end-to-end](/quest/0.22.x/relay-quic-and-trace-correlation.md) - correlates `quic_cid` with `qlog` `group_id` and `/sessions`
- [Export auth webhook latency, cache fill hit/miss, and QUIC handshake/RTT histograms on /metrics](/quest/0.22.x/relay-auth-cache-and-transport-histograms.md) - exposes `moq_relay_qlog_dropped_bytes_total`
- [Measure and cut relay per-connection idle RAM](/quest/0.24/perf/relay-idle-connection-ram.md) - tracks per-session memory footprint constraints
