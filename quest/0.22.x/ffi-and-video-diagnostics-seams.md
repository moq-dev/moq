# [S] Expose credit-stall/eviction/CC stats in moq-ffi and structured codec capability probe in moq-video

## Goal

Provide the two upstream `moq-dev/moq` diagnostics seams needed by `moq-dev/obs` and `moq-dev/studio` "Export Debug Bundle" workflows: expose `streams_evicted`, `credit_stalls`, `credit_stalled`, `congestion_control`, and `quic_cid` on `moq-ffi`'s `MoqConnectionStats` across every retained binding, and expose a read-only hardware/software encoder and decoder capability probe API in `moq-video`.

Non-goals: changing `MoqSession::transport()` (owned by [ffi-session-transport](/quest/0.22.x/ffi-session-transport.md)), streaming Rust `tracing` logs over FFI (owned by [ffi-host-log-stream](/quest/0.22.x/ffi-host-log-stream.md)), or implementing the downstream UI/CLI bundle exporters in `moq-dev/studio` or `moq-dev/obs`.

## Plan

Verified state on `main`:
- `rs/moq-net/src/session.rs:174-184` already populates `streams_evicted: Option<u64>`, `credit_stalls: Option<u64>`, and `credit_stalled: Option<Duration>` on `moq_net::session::Stats`, yet `rs/moq-ffi/src/session.rs:794-836` (`MoqConnectionStats`) drops all three fields. As a result, `obs-moq` (and Python/Go/Swift/Kotlin/C++/C SDK users) cannot distinguish connection `MAX_DATA` credit stalls or receive-window evictions from packet loss or encoder backpressure.
- [report-congestion-controller](/quest/0.22.x/report-congestion-controller.md) and [relay-quic-and-trace-correlation](/quest/0.22.x/relay-quic-and-trace-correlation.md) add `congestion_control` and `quic_cid` (client Original Destination Connection ID, matching both client and relay `qlog` `group_id`) to `moq_net::session::Stats`; mirroring them onto `MoqConnectionStats` lets `obs-moq` debug bundles correlate client captures directly with relay `/sessions` and `qlog` traces.
- `rs/moq-video/src/decode/decoder.rs:197` exposes only `Decoder::candidates(catalog) -> Vec<&'static str>` (compiled names before probing hardware), and `rs/moq-video/src/encode/encoder.rs` has no public probe/capability query at all. Real hardware availability depends on the caller's size, codec, and `Config::device`, and is only determined by opening and dropping each `Candidate` (`rs/moq-video/src/encode/backend/mod.rs:309`). When hardware encode/decode fails or falls back to software in `moq-studio` (or `obs-moq` under `obs-moq-video`), neither app can report which backends were compiled, available for the configured device/size, or rejected and why.

Implementation:
1. **Extend `MoqConnectionStats` in `moq-ffi` and all retained bindings (`rs/moq-ffi/src/session.rs`, `py/`, `go/`, `swift/`, `kt/`, `cpp/moq/`, `c/moq/`)**:
   - Add additive `#[uniffi(default = None)]` fields to `MoqConnectionStats`:
     - `pub streams_evicted: Option<u64>`
     - `pub credit_stalls: Option<u64>`
     - `pub credit_stalled: Option<Duration>`
     - `pub congestion_control: Option<String>` (from `moq_net::session::Stats::congestion_control`)
     - `pub quic_cid: Option<String>` (lowercase hex formatted from `moq_net::session::Stats::quic_cid`)
   - Populate them in `MoqConnectionStats::new` (`rs/moq-ffi/src/session.rs:824`) and update every retained binding wrapper (`py/moq-rs/`, `py/moq-ffi/`, `go/wrapper/`, `swift/`, `kt/`, `cpp/moq/`, `c/moq/`) together per `AGENTS.md` Cross-Package Sync.
2. **Expose open-then-drop codec/backend capability probe in `moq-video` (`rs/moq-video/src/encode/`, `rs/moq-video/src/decode/`)**:
   - Add an additive, plain-data `#[non_exhaustive]` `BackendProbe` struct carrying `name: &'static str`, `hardware: bool`, `available: bool`, and `reason: Option<String>` (short sanitized reason when unavailable/rejected, never leaking host paths, device credentials, or secrets).
   - Expose `Encoder::probe(config: &encode::Config) -> Vec<BackendProbe>` and `Decoder::probe(catalog: &VideoConfig, config: &decode::Config) -> Vec<BackendProbe>` as strictly opt-in, on-demand diagnostic APIs (never invoked automatically during startup, connection setup, or media loops) that iterate compiled candidates matching the codec/backend policy, attempt `Candidate::open` against the caller's full config (respecting `config.device`, resolution, and codec parameters), immediately drop any opened backend session, and record availability or the sanitized failure reason. Document that `probe` transiently opens and drops candidate sessions and is meant only for explicit on-demand diagnostics (e.g. Debug Bundle export).

Verification:
- Rust unit/integration tests in `rs/moq-ffi/src/test.rs` verifying all five new `MoqConnectionStats` fields round-trip on live QUIC and WebSocket sessions (omitted/`None` when unsupported by transport) plus binding wrapper tests across Python, Go, Swift, Kotlin, C++, and C.
- Unit tests in `rs/moq-video` verifying `Encoder::probe(&config)` and `Decoder::probe(&catalog, &config)` list compiled backends in selection priority order, respect `config.device` and resolution constraints, report non-empty reasons for unavailable backends, and release every opened backend before returning.
- Run `quest gate just api-diff --deny`, `quest gate just test interop --all`, and binding checks (`just py check`, `just go check`, `just kt check`, `just cpp check`, `just c check`).

Public API: additive (optional `#[uniffi(default = None)]` fields on `MoqConnectionStats` mirrored across Python, Go, Swift, Kotlin, C++, and C bindings; additive `BackendProbe` + `Encoder::probe` / `Decoder::probe` in `moq-video`). Wire: none.

## Required

- [Report active QUIC congestion controller in session stats and CLI metrics](/quest/0.22.x/report-congestion-controller.md) - adds `congestion_control` to `moq_net::session::Stats`
- [Correlate QUIC connection IDs, io_uring drivers, W3C traceparent, and gateway spans end-to-end](/quest/0.22.x/relay-quic-and-trace-correlation.md) - adds `Copy` `quic_cid` (ODCID) to `moq_net::session::Stats`

## Related

- [Expose MoqSession::transport() across moq-ffi and all retained bindings](/quest/0.22.x/ffi-session-transport.md) - sibling `moq-ffi` session diagnostic accessor for `obs-moq`
- [Expose a bounded host log stream in moq-ffi and all retained bindings](/quest/0.22.x/ffi-host-log-stream.md) - forwards Rust `tracing` logs into `obs-moq` `blog()` and SDK host loggers
- [moq-dev/studio#463](https://github.com/moq-dev/studio/issues/463) - downstream `moq-studio` Debug Bundle consuming `moq-video` capability probing
- [moq-dev/obs#136](https://github.com/moq-dev/obs/issues/136) - downstream `obs-moq` / `@moq/obs` Debug Bundle consuming extended `MoqConnectionStats`
- [moq-dev/obs#137](https://github.com/moq-dev/obs/issues/137) - downstream `moq-ingest` diagnostics consuming `quic_cid` and transport stats
