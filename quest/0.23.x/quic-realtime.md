# [L] Realtime uplink congestion control

## Goal

A native publisher (`moq-cli`, OBS, GStreamer, `moq-ffi`) sending to a relay
over `kuic` can pick `CongestionControl::Gcc` or `CongestionControl::Scream`
(`gcc`, `scream` on the CLI and in TOML). When both ends negotiate
`draft-ietf-quic-receive-ts`, these delay-based controllers keep the uplink
bottleneck queue near empty, so glass-to-glass latency stays near propagation
delay where BBR3 builds a standing queue, accepting lower throughput against
competing loss-based flows. This serves teleoperation uplinks (drones, robots),
WebRTC-oriented users, and bonded uplinks via
[receive-ts](/quest/0.23.x/quic-multipath/receive-ts.md).

Browsers and every other egress keep their controller. Without the extension,
`Gcc` and `Scream` fall back to BBR3 (or their RTT-only delay signal where
supported).

BBR3's `delay_bound` mode is weighed in the same comparison as an opt-in
alternative, then either graduates out of `lab` as an opt-in selection or is
deleted; `CongestionControl::Kbr`'s default stays RTT-only either way.

## Plan

Restored into `0.23.x` on 2026-12-31 (maintainer, `/quest-plan`): ✅ graduate
`Gcc` and `Scream` out of `kongest`'s `lab` feature and add
`kongest::Factory::receive_timestamps` so
[receive-ts](/quest/0.23.x/quic-multipath/receive-ts.md) has a shipped
consumer in `moq-tokio`, `moq-uring`, and `moq-ffi` (rejected: dropping
`receive-ts.md`; keeping `receive-ts.md` for `kuic` crate callers alone).

Settled prior decisions (preserved from the original quest):

- Decided 2026-10-17 (maintainer): native publisher ingest for `Gcc` and
  `Scream`, winning on queuing delay rather than fairness against loss-based
  cross traffic; relays on default `Kbr` request no receive timestamps.
- Decided 2026-10-25 (maintainer): native probing is required. Every candidate
  implements `kongest::Controller::probes` and reports `probe_inflight` so
  simulcast rung disable/recovery keeps working.
- Decided 2026-11-01 & 2026-11-03 (maintainer): run every candidate under both
  a bulk upload model and an adaptive-encoder model (`bandwidth_estimate` ->
  `estimated_send_rate` -> `set_bitrate`), measure over real `moq-shaper`
  sockets (`cellular-step`, `cellular-bursty`, `cellular-deep`, plus
  `near-zero` noise floor), recover SCReAMv2's keyframe latency under the
  corrected pacer (`#7606`), and resolve BBR3 `delay_bound`'s transient queues
  and post-drop utilization.
- Decided 2026-12-08 (maintainer, `/quest-plan`): keep and ship both `Gcc` and
  `Scream` without pruning either, as named `CongestionControl` variants
  (`gcc`, `scream`, `#[non_exhaustive]` so additive), with factory-driven
  receive-timestamp demand via an additive, defaulted
  `kongest::Factory::receive_timestamps` method.
- Decided 2026-12-13 (maintainer, on
  [moq-dev/moq#11567](https://github.com/moq-dev/moq/pull/11567#issuecomment-7677138231)):
  ✅ keep RTT-only KBR as `CongestionControl::Kbr`'s default; `delay_bound`
  stays opt-in or deleted, never KBR's default.

Remaining work (the candidate implementations in `rs/kongest/src/{gcc,scream}`
and `bbr3::Config::delay_bound` already exist behind `lab`, along with the
corrected pacer from `#7606` and `tests::realtime` / `tests::scream` in
`rs/kuic`):

- Run the shared comparison for `Gcc`, `Scream`, and opt-in `bbr3::delay_bound`
  beside `Kbr`/BBR3 on the `moq-shaper` presets under both bulk and
  adaptive-encoder models (starting from `cb98f74a00`'s
  `tests/integration/{receive_ts,scream}.rs` and `#11567`'s `3768f98cc8`
  adaptive-encoder harness): report queuing delay p50/p95/p99, throughput,
  step-down reaction time, CUBIC share, `near-zero` noise floor, and
  keyframe-burst estimate overshoot.
- Recover SCReAMv2's frame latency under `#7606`'s corrected pacer (media-queue
  terms or keyframe pacing headroom) and either resolve `bbr3::delay_bound`'s
  transient queues / post-drop utilization and graduate it as opt-in or delete
  it, recording why.
- Add an additive, defaulted `kongest::Factory::receive_timestamps(&self)`
  method (reusing `#11567`'s `18609f638a` plumbing) and graduate `Gcc` and
  `Scream` out of `kongest`'s `lab` feature.
- Expose `CongestionControl::Gcc` and `CongestionControl::Scream` (`gcc`,
  `scream`) in `moq-tokio` (and `moq-relay`'s `io_uring` factory conversion in
  `rs/moq-relay/src/uring.rs`), auto-enabling `transport::Config::receive_timestamps`
  whenever `Factory::receive_timestamps()` returns `Some(_)`. If
  [client-linux](/quest/0.23.x/quic-multipath/client-linux.md) has landed while
  [receive-ts](/quest/0.23.x/quic-multipath/receive-ts.md) has not yet landed,
  skip auto-enabling `receive_timestamps` on a client with `max_paths > 0` so
  `Endpoint::connect` does not fail loud until `receive-ts.md` lifts the guard.
- Expose `MoqCongestionControl::gcc()` / `scream()` in `rs/moq-ffi` and active
  wrappers (`py/`, `cpp/`, generated `c/`, keeping frozen `go/`/`swift/`/`kt/`
  compiling per `rs/moq-ffi/AGENTS.md`), add a `congestion-control` property on
  `moqsink` forwarded to its QUIC config, and update the congestion-control
  lines in `doc/bin/cli.md` and `doc/lib/*`.
- Wire the `Gcc` and `Scream` `moq-shaper` queuing-delay checks into Nightly.

Public API: strictly semver-additive (defaulted trait method on
`kongest::Factory`, new variants on `#[non_exhaustive]` `CongestionControl`,
new `MoqCongestionControl` constructors in `moq-ffi` and active wrappers, and
`moqsink` property). Wire: enables existing single-path
`draft-ietf-quic-receive-ts-03` negotiation when `Gcc` or `Scream` is chosen.

## Related

- [Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)](/quest/0.23.x/quic-multipath/receive-ts.md) - extends `receive_timestamps` to multipath `Conn<Many>` connections
