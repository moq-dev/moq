# 0.23: breaking changes (API and wire)

## Goal

A lean, coherent `0.23.0` breaking cut covering semver-breaking public API,
CLI/config/env, Cargo feature/crate-graph, binding, and wire/catalog changes:

- **Wave 0 (Foundations & Crate Graph)**: `drop-no-async-feature`,
  `drop-unsafe-feature`, `delete-kio-log`, `delete-post-022-rolling-shims`,
  `qmux-decouple-from-moq-net`, `rename-test-support-to-private-test`,
  `kongest-020-cleanup`, `quic-multipath/path-api` (including
  `kuic_sock::udp::Transmit`), `kuic-gro-arrival`, `reset-token-owner`,
  `grant-alias-delete`, `remove-deprecated-apis`.
- **Wave 1 (Core Model, Wire, & Relay/Auth/Tokio)**: `moq-auth-rattle/*`
  (standalone `snek-v0.2.0` + foundation crates), `moq-net-redesign/*` (clean-slate
  native-Rattle `moq-net` + `moq-wire*` + `moq-lite-08` split `SUBSCRIBE`/`FETCH`
  redesign across Rust and JS), `origin-scope/*` (with settled `origin::View`,
  listing options, `RouteMeta`, and route-drop closes broadcast),
  `routes-start-hidden` (compile-time visible), `group-finish-end`,
  `track-finish-unification`, `timestamp-explicit-epochs`, `kixel-net/*`
  (`js-kixel-net`, `js-kixel-push`, `lite-08-and-defaults` with `AUTH_GRANT`,
  `drop-moq-cluster`), `moq-publish`, `feedback-publish`,
  `remove-wire-min-age`, `relay-programmatic-builder` (with typed
  `tls::{Connect, Listen}`), `cid-generator`, `relay-kixel-embedder-api`
  (`Cluster::kixel()`), `auth-signing-verifying-keys`, `auth-limit-refusal-023`,
  `tokio-connection-monitor-live`, `moq-tokio-log-init-handle`,
  `tokio-mdns-and-http-cert-features`, `cli-relay-flag-cleanup`,
  `cli-unified-metrics-schema`, `relay-session-failure-and-drain-metrics`,
  `stats-grant-publisher-id`, `stats-scoped-per-level`,
  `retire-private-cross-crate-features`, `narrow-rust-crate-roots`.
- **Wave 2 (JS Ecosystem, Media, Gateways, & FFI)**: `js-app-api-redesign`
  (unified `@moq/{watch,publish,room}` `Connection`/source, writable `Signal`
  controls, symmetric `Local`/`Member`, unified `@moq/publish` `out.error`,
  required telemetry/DVR fields), `js-022-additive-shims`,
  `js-net-dom-free-dts-and-engines`, `js-opaque-zod-schemas`,
  `watch-playback-state/*`, `watch-playback-speed`, `watch-sync-broadcasts`,
  `js-watch-bounded-auto-delay`, `publish-microphone-source`,
  `delete-preview-transcode`, `json-window-rejoin` (all three JSON consumers +
  `Delay`/schema/`Timed`), `json-window-checkpoint-event`,
  `hang-rendition-window` + `catalog-finished-tracks` + `audio-config-selection`,
  `hls-master-and-kind-extensible`, `delete-hls-dash`, `hls-part-windows`,
  `hls-include-hash`, `hls-server-no-tokio-spawn`, `mux-container-features`,
  `mux-exporter-delay-and-ts-cleanup`, `mux-consumer-subscribe`,
  `webrtc-client-and-demux-feature`, `rtsp-drop-moq-tokio-and-unify-pull`,
  `srt-drop-deprecated-program`, `rtmp-export-source-delay`,
  `media-capture-symmetry`, `empty-media-default-features`,
  `video-remove-openh264-decode`, `vulkan-slot-unsafe`, `wgpu-31`,
  `capture-list`, `transcode-warm-pool`, `archive-producer-summary`,
  `archive-write-v3`, `ffi-client-config-enums`, `ffi-catalog-standard-sections`,
  `ffi-refused-error`, `ffi-route-ownership`, `ffi-video-encoder-preset-color`,
  `ffi-video-estimate-and-c-implementation-tokens`, `route-health-standby-bindings`,
  `reconnect-mode-enum`, `go-closed-ctx`.

Strictly additive work sits in [0.23.x](/quest/0.23.x/README.md) (held until
`0.23.0` publishes and resets `phase = "additive"`), while `0.22.0` active bug
fixes and `0.22.x/kodecs-mpegts.md` remain ahead in `comparePaths`.

## Plan

Opened 2026-12-28 (maintainer, `0.23` audit & roadmap plan):

- ✅ Flipped `version.json` to `"phase": "breaking"` and unparked `quest/0.23/`
  (dropping draft `#14335` patch cut, keeping `0/`, active `0.22.0` bugs + open
  PR quests, and `0.22.x/kodecs-mpegts.md` + `v4l2-jetson-libnvv4l2.md` ahead in
  `comparePaths`, and moving non-critical `0.22.*` and strictly additive `0.23`
  quests into [0.23.x](/quest/0.23.x/README.md)).
- ✅ Promoted [moq-auth-rattle](/quest/0.23/moq-auth-rattle/README.md) back into
  `0.23` (now that `snek-v0.2.0` published) and replaced the earlier
  `moq-net-bounded-groups-spike`, `moq-wire-crate`, and `0.24`
  `rattle-sansio-sessions` / SPMC / route / cache-sharding quests with
  [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md) (clean-slate native
  Rattle `moq-net` + `moq-lite-08` split `SUBSCRIBE`/`FETCH` redesign for
  `0.23`, keeping `moq-auth-rattle/{rs,js}-cutover.md` in
  [0.24](/quest/0.24/moq-auth-rattle/README.md)).
- ✅ Completed the `0.22.x` -> `0.23.0` API audit at `origin/main`
  `8a3c47bd19` and recreated [quest/0.24/audit-api.md](/quest/0.24/audit-api.md).

Retire this milestone with `quest rm` once empty after `0.23.0` publishes.
