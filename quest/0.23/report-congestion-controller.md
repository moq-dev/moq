# [M] Report active QUIC congestion controller in session stats and CLI metrics

## Goal

Operators and benchmark harnesses can observe which congestion control algorithm a QUIC session is actually running (including runtime overrides via `with_congestion`) on relay `/sessions`, in `moq play` metrics, and in `moq import raw --metrics`, without guessing from CLI flags or config files.

## Plan

Decided 2026-12-25 (maintainer): ✅ add a defaulted `Controller::name(&self) -> &'static str` (defaulting to `"custom"` for embedder controllers, overridden by built-in controllers to match `[quic]` config keys), carry it through `kuic` stats and `moq_net::session::Stats`, and expose optional `congestion_control` on relay `/sessions`, `moq play` `Manifest` and runtime metrics, and `moq import raw`'s `start` NDJSON record; omit the field on non-QUIC transports (WebSocket, TCP, TLS, Unix).

Amended 2026-12-27: [the gateway and CLI revert](/quest/0/revert-gateways-cli-and-relay-push.md) removes `moq import raw --metrics` (`#14382`), so skip every `moq import raw` item here unless [the unified `--metrics` schema](/quest/0.23/hls-history-ts-recording-and-cli-metrics.md) brings import metrics back. Put the `moq play` fields in that schema if it lands first.

1. **Name congestion controllers (`rs/kongest/`)**:
   - Add a defaulted method `fn name(&self) -> &'static str { "custom" }` to `kongest::Controller` (`rs/kongest/src/lib.rs:34`).
   - Override `name()` on built-in controllers to match `[quic] congestion_control` keys (`rs/moq-tokio/src/quic.rs:163-183`):
     - `Bbr3` (`rs/kongest/src/bbr3/mod.rs:2265`): `"kbr"` when KBR delay-based step-down is enabled, `"bbr"` for plain BBRv3.
     - `Cubic` (`rs/kongest/src/cubic.rs:239`): `"cubic"`.
     - `Unlimited` (`rs/kongest/src/unlimited.rs:12`): `"unlimited"`.
     - `#[cfg(feature = "lab")]` controllers `Gcc` (`rs/kongest/src/gcc/mod.rs:350`) and `Scream` (`rs/kongest/src/scream.rs:415`): `"gcc"` and `"scream"`.
2. **Thread through `kuic`, `kixel-net`, `moq-net`, `moq-tokio`, and `moq-uring`**:
   - Add `pub congestion_control: Option<&'static str>` to `kuic::connection::PathStats` (`rs/kuic/src/connection/stats.rs:151`, `#[non_exhaustive]`, `Copy`), populated in `PathStats::set_gauges` (`rs/kuic/src/connection/stats.rs:200`) from `data.congestion.name()` (so `Client::with_congestion` in `rs/moq-tokio/src/client.rs:454` and `Request::with_congestion` in `rs/moq-tokio/src/server.rs:1687` are reflected automatically).
   - Add a defaulted `fn congestion_control(&self) -> Option<&'static str> { None }` on `kixel_net::transport::Metrics` (`rs/kixel-net/src/transport.rs:285`, re-exported as `moq_net::transport::poll::Metrics`), forward it through `Measured<A, B>` (`rs/moq-tokio/src/link/session.rs:265-293`) and `rs/moq-net/src/transport/boxed.rs:872`, and add `pub congestion_control: Option<&'static str>` on `moq_net::session::Stats` (`rs/moq-net/src/session.rs:140`, `#[non_exhaustive]`, `Copy`), populated in `snapshot()` (`rs/moq-net/src/session.rs:1589`).
   - Implement `congestion_control()` on `moq-tokio` (`rs/moq-tokio/src/quic/web/session.rs:914`, backed by `kuic` stats) and `moq-uring` (`rs/moq-uring/src/quic/driver/connection.rs:766` / `rs/moq-uring/src/quic/web.rs:651`). Leave non-QUIC transports (qmux WebSocket, TCP, TLS, Unix) returning `None`.
3. **Expose on relay `/sessions` (`rs/moq-relay/src/session.rs`)**:
   - Add `pub congestion_control: Option<String>` to `moq_relay::session::Stats` (`rs/moq-relay/src/session.rs:621`, `#[non_exhaustive]`, `#[serde_with::skip_serializing_none]`), populated from `stats.congestion_control.map(str::to_string)` in `Stats::new`, so `View.stats` reports it for QUIC sessions and omits it for non-QUIC transports.
4. **Expose in `moq play` and `moq import raw` metrics (`rs/moq-cli/`)**:
   - `rs/moq-cli/src/play/file.rs:90-115,315-323`: add `#[serde(skip_serializing_if = "Option::is_none")] congestion_control: Option<&'static str>` to `Manifest`, populated from `monitor.stats().and_then(|s| s.congestion_control)`.
   - `rs/moq-cli/src/play/mod.rs:64-78`, `rs/moq-cli/src/play/headless.rs`, and `rs/moq-cli/src/play/metrics.rs:33-60`: pass `monitor` through `devices()` into `headless::run` and include optional `congestion_control` on `Sample` (omitted when `None`; serialized as `congestionControl` under `#[serde(rename_all = "camelCase")]`, keeping `test/audio-quality/clients/js/src/schema.ts` in sync).
   - `rs/moq-cli/src/publish/file.rs:96-99` + `rs/moq-cli/src/main.rs:1284`: wire the connection monitor into `moq import raw` and include optional `congestion_control` (omitted on non-QUIC transports) on the `start` NDJSON record added by cli-import-raw-metrics when the session is already connected (e.g. under `--demand`). Because playback without `--demand` starts before the dial finishes (so `Monitor::stats()` is still `None` at `start`), also emit a flushed `session` record once `Monitor` reports `Connected` with `congestion_control` if it was absent on `start`.
5. **Tests and checks**:
   - Unit and integration tests covering built-in controller names (`kbr`, `bbr`, `cubic`, `unlimited`), custom controllers (`"custom"`), runtime switches via `with_congestion`, omission on non-QUIC transports, relay `/sessions`, `moq play` `Manifest` and runtime metrics, and `moq import raw --metrics`.
   - Run `just api-diff --deny` and `just check`.

Public API: additive Rust API (`kongest::Controller::name`, `kuic::connection::PathStats::congestion_control`, `moq_net::session::Stats::congestion_control`, `moq_relay::session::Stats::congestion_control`) and additive optional JSON/metrics `congestion_control` field. Wire: none.

## Related

- [Redesign HLS catalog history, TS recording export, and unified CLI metrics in 0.23](/quest/0.23/hls-history-ts-recording-and-cli-metrics.md) - owns the CLI `--metrics` schema and whether `import` keeps one

## Closes

- [#14152](https://github.com/moq-dev/moq/issues/14152)
