# 0.23: breaking changes (API and wire)

## Goal

A lean, coherent `0.23.0` breaking cut covering semver-breaking public API,
CLI/config/env, Cargo feature/crate-graph, binding, and wire/catalog changes:

- **Wave 0 (Foundations & Crate Graph)**: `drop-unsafe-feature`,
  `delete-kio-log`, `qmux-decouple-from-moq-net`,
  [QUIC path API](https://github.com/moq-dev/moq/pull/14764) (including
  `kuic_sock::udp::Transmit`), `kuic-gro-arrival`,
  [stateless reset ownership](https://github.com/moq-dev/moq/pull/14807),
  `remove-deprecated-apis`.
- **Wave 1 (Core Model, Wire, & Relay/Auth/Tokio)**: `moq-net-redesign/*` (clean-slate
  native-Rattle `moq-net` + `moq-wire*` + `moq-lite-08` unified streaming
  `SUBSCRIBE` redesign across Rust and JS, including `moq-host-protocols`,
  `cutover-rs`, `bump-snek-v0-3-0`, and `cutover-js`;
  `moq-auth-rattle` cutovers live in [0.24](/quest/0.24/moq-auth-rattle/README.md)), `origin-scope/*` (with settled `origin::View`,
  listing options, `RouteMeta`, and route-drop closes broadcast),
  `path-rtt/*` (non-ranking `min_rtt` + `hops` across `ROUTE`/`CLAIM`/`ANNOUNCE`,
  transport/`PROBE` `min_rtt`, `RouteMeta`/`PlayerQuality` bloat attribution, and
  `<moq-watch-ui>`/`<moq-publish-ui>` Stats tabs for `#15136`),
  `routes-start-hidden` (compile-time visible), `group-finish-end`,
  `track-finish-unification`, `timestamp-explicit-epochs`, `kixel-net/*`
  (`js-moq-over-kixel`, `js-kixel-push`,
  `timing-only-metadata`, `lite-08-and-defaults`,
  `drop-moq-cluster`), `moq-publish`, `moq-publish-ietf`, `feedback-publish`,
  `remove-wire-min-age`, `auth-signing-verifying-keys`,
  `tokio-connection-monitor-live`, `moq-tokio-log-init-handle`,
  `cli-relay-flag-cleanup`,
  `cli-unified-metrics-schema`, `relay-session-failure-and-drain-metrics`,
  [relay stats publishing](https://github.com/moq-dev/moq/pull/15045), [stats single-node simplification](https://github.com/moq-dev/moq/pull/15047),
  `rattle-drop-exclude-nested`,
  `retire-private-cross-crate-features`, `narrow-rust-crate-roots`,
  `narrow-moq-net-crate-root`.
- **Wave 2 (JS Ecosystem, Media, Gateways, & FFI)**: [playback state](https://github.com/moq-dev/moq/pull/14798), [playback quality](https://github.com/moq-dev/moq/pull/14814), [playback speed](https://github.com/moq-dev/moq/pull/14842), `watch-sync-broadcasts`,
  `js-watch-bounded-auto-delay`, `publish-microphone-source`,
  `json-window-rejoin` (all three JSON consumers +
  `Delay`/schema/`Timed`), `json-window-checkpoint-event`,
  [finished tracks in the catalog](https://github.com/moq-dev/moq/pull/15011) + `audio-config-selection`,
  [HLS parts as fixed time windows](https://github.com/moq-dev/moq/pull/14725),
  `hls-server-no-tokio-spawn`, [mux container features](https://github.com/moq-dev/moq/pull/15012),
  `mux-consumer-subscribe`,
  `webrtc-client-and-demux-feature`, `rtsp-drop-moq-tokio-and-unify-pull`,
  `media-capture-symmetry`, `empty-media-default-features`,
  `wgpu-31`, `mediacodec-kodecs` (`#15088`, Android `minSdk` 26 → 28),
  `capture-list`,
  `ffi-catalog-standard-sections`,
  `ffi-refused-error`,
  [finished media retention in the bindings](https://github.com/moq-dev/moq/pull/15044),
  [video encoder settings in the bindings](https://github.com/moq-dev/moq/pull/14813),
  `ffi-video-estimate-and-c-implementation-tokens`, `route-health-standby-bindings`.

Strictly additive work sits in [0.23.x](/quest/0.23.x/README.md) (held until
`0.23.0` publishes and resets `phase = "additive"`), while `0.22.0` active bug
fixes remain ahead in `comparePaths`.

## Plan

Opened 2026-12-28 (maintainer, `0.23` audit & roadmap plan):

- ✅ Flipped `version.json` to `"phase": "breaking"` and unparked `quest/0.23/`
  (dropping draft `#14335` patch cut, keeping `0/`, active `0.22.0` bugs + open
  PR quests, and `0.22.x/v4l2-jetson-libnvv4l2.md` ahead in
  `comparePaths`, and moving non-critical `0.22.*` and strictly additive `0.23`
  quests into [0.23.x](/quest/0.23.x/README.md)).
- ✅ Promoted `moq-auth-rattle` back into
  `0.23` (now that `snek-v0.2.0` published) and replaced the earlier
  `moq-net-bounded-groups-spike`, `moq-wire-crate`, and `0.24`
  `rattle-sansio-sessions` / SPMC / route / cache-sharding quests with
  [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md) (clean-slate native
  Rattle `moq-net` + `moq-lite-08` unified streaming `SUBSCRIBE` redesign for
  `0.23`, keeping `moq-auth-rattle/{rs,js}-cutover.md` in
  [0.24](/quest/0.24/moq-auth-rattle/README.md)).
- ✅ Promoted (2026-12-31, maintainer)
  relay-peer-fingerprint-pinning
  from `0.23.x` ahead of `0.23.0`, as an exception to the move above: it is
  additive, unblocks `kixel`, and ships with the next cut from `main`, with no
  `0.22.x` backport required.
- ✅ Completed the `0.22.x` -> `0.23.0` API audit at `origin/main`
  `8a3c47bd19` and recreated [quest/0.24/audit-api.md](/quest/0.24/audit-api.md).
- ✅ Audited `0.23` readiness (2026-12-31, maintainer, `/quest-plan`):
  - Keep all four N:1 push and feedback quests (`js-kixel-push`, `moq-publish`,
    `moq-publish-ietf`, and `feedback-publish`) in `0.23.0` so `moq-lite-08` and
    `kixel-00` freeze with `LISTEN`/`PUBLISH` and barely-used `.echo` is
    replaced cleanly.
  - Honor [c-retire.md](/quest/parked/c-retire.md) keeping `rs/libmoq` frozen on
    `0.22` (no new `libmoq` C functions in
    [ffi-finished-track-catalog-end.md](/quest/0.23.x/ffi-finished-track-catalog-end.md)).
  - Plan `#15088` as [mediacodec-kodecs.md](/quest/0.23/mediacodec-kodecs.md) in
    `0.23`, promote the completed watch unattended recovery quest
    (`#15021`) into `0.22.0`, authorize landing open draft PR
    [#15052](https://github.com/moq-dev/moq/pull/15052)
    ([kuic-separate-local-max-streams.md](/quest/0.23.x/kuic-separate-local-max-streams.md),
    kept at its claimed path while `#15052` is open) ahead of `0.23.0` while
    `kuic` bumps to `0.2.0`, and plan `#15082`, `#15085`, `moq-hls`
    presentation-window filtering, and cross-language JSON/MSF/stats/FFI parity
    fixes in `0.22.0`.
  - Split `@moq/libav` replacement: swap the internal WebCodecs audio fallback
    to pure-Rust `kodecs-opus` + `kodecs-aac` WASM additively in `0.23.x`
    ([kodecs-wasm-audio-fallback.md](/quest/0.23.x/kodecs-wasm-audio-fallback.md),
    closing `#13582` and dropping `quest/0.22.0/opus-polyfill-application.md`),
    keeping breaking deletion of published `@moq/libav` in `0.24`.

Retire this milestone with `quest rm` once empty after `0.23.0` publishes.
