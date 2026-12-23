# [L] Realtime uplink congestion control

## Goal

A native publisher (moq-cli, OBS, GStreamer, moq-ffi) sending to a relay over
`kuic` can pick `CongestionControl::Gcc` or `CongestionControl::Scream` (`gcc`,
`scream` on the CLI and in TOML). When both ends negotiate
draft-ietf-quic-receive-ts, these delay-based controllers keep the uplink
bottleneck queue near empty, so glass-to-glass latency stays near propagation
delay where BBR3 builds a standing queue, accepting lower throughput against
competing loss-based flows. This serves teleoperation uplinks (drones, robots)
and WebRTC-oriented users who want GCC or SCReAMv2 over MoQ.

Browsers and every other egress keep their controller.
Without the extension, `Gcc` and `Scream` fall back to BBR3 (or their RTT-only
delay signal where supported).

BBR3's `delay_bound` mode is weighed in the same comparison as an opt-in
alternative, then either graduates out of `lab` as an opt-in selection or is
deleted; `CongestionControl::Kbr`'s default stays RTT-only either way.

## Plan

Decided with the maintainer on 2026-10-17 (the 2026-10-08 shrink to a bare
spike assumed no consumer; teleoperation uplinks are one):

- Native publisher ingest for `Gcc` and `Scream`. Chrome's quiche can parse the
  frame but never negotiates it, so browser egress gains nothing, and browser
  publishers run Chrome's controller. Relays on the default `Kbr` request no
  receive timestamps, so their egress ACKs stay unchanged (a relay set to
  `gcc` or `scream` would request them). (Historical note: on
  2026-12-08 the maintainer superseded this for default
  `CongestionControl::Kbr`, auto-requesting timestamps on clients and relays,
  and reversed that on 2026-12-13, below.)
- Win on queuing delay, not fairness: a queue near empty at the bottleneck,
  accepting a smaller share against loss-based cross traffic.
- The receive-ts spike ([moq-dev/moq#7334](https://github.com/moq-dev/moq/pull/7334))
  landed draft-ietf-quic-receive-ts-03 in `kuic`: a session that sets
  `transport::Config::receive_timestamps` hands each controller the peer's
  receive time as `kongest::Acked::received`. Its verdict was positive.
  A trendline over forward delay caught a capacity drop sooner than one over
  RTT, with fewer false alarms, whenever the ACK path added variance. Over
  `cellular-bursty` it was noisier than RTT, because per-packet delay sees the
  scheduler's grants. So the candidates group arrivals into bursts before
  fitting a trend, as GoogCC does. `just rs quic-sim` reproduces the sim
  cases; the `cellular-bursty` result came from the spike's real-socket run.
- Evaluation harness (originally planned as a single-winner bake-off; amended
  2026-12-08 below to keep and ship both `Gcc` and `Scream` without pruning;
  `bbr3::delay_bound` split out on 2026-12-08 and returned on 2026-12-13, below):
  each controller lives in `kongest` compiled behind its `lab` test-support
  feature until graduated. The moq-shaper presets `cellular-step`,
  `cellular-bursty` and `cellular-deep` measure them. The report states the
  shaper's timing jitter, measured over `near-zero`, as the noise floor of the
  delay signal. The BBR3 delay bound (`bbr3::Config::delay_bound`) brought
  the harness: kuic's `tests::realtime` replays the three presets on the
  sim, and the shared comparison adds the other candidates to it as
  `Candidate`s (`just rs quic-sim` prints the table).
- BBR3 delay bound decisions, ✅ 2026-11-01 (maintainer, on
  [moq-dev/moq#7544](https://github.com/moq-dev/moq/pull/7544)): the brake
  is a separate `bw_delay` bound beside `max_bw` and `bw_shortterm`, which
  REFILL doesn't reset and which Startup and ProbeBW_UP raise. Its GoogCC-style
  trend detector stays inside `kongest`'s `bbr3/`, so dropping the
  candidate deletes it, rather than sharing the GCC candidate's trendline.
  The candidate reported on the sim replicas only; real sockets are the
  shared comparison's job.
- Native probing is required (decided 2026-10-25, maintainer). Every
  candidate implements `kongest::Controller::probes` and reports
  `probe_inflight`, so kuic's native probing
  ([moq-dev/moq#6635](https://github.com/moq-dev/moq/pull/6635)) still
  raises its estimate, and the bake-off measures probing alongside queuing
  delay. Reason: the native rung disable (`moq_mux::rate::Policy::lower`)
  only stops a rung on a session with a sender, so a `Realtime` that cannot
  probe would silently leave moq-cli, OBS, and FFI simulcast publishers with
  no rung disable or recovery. A candidate that cannot probe does not ship.
- Naming (revised 2026-11-14, below): each winner joins
  `moq_tokio::quic::CongestionControl` as a variant named after its algorithm
  (`gcc`, `scream` on the CLI and in TOML), which is `non_exhaustive`, so it is
  additive, as is a new moq-ffi `MoqCongestionControl` constructor. `Bbr`
  keeps meaning BBR v3. A new variant rather than upgrading `Bbr`, so current
  users see no behavior change.
- Docs: inline only. The congestion-control lines in `doc/bin/cli.md` and
  `doc/lib/*` gain the new variant; no new page.
- SCReAMv2 landed as `kongest::scream::Scream`
  ([moq-dev/moq#7547](https://github.com/moq-dev/moq/pull/7547)). kuic's
  `tests::scream` measures it on the sim beside BBR3. Its estimate is a window
  over the RTT rather than a delivery rate: under application-limited media,
  each keyframe's burst raises it past the path's capacity, which matters
  for re-enabling a rung. Its frame p95 on the sim rose under #7606's
  corrected pacer, from 853 to 1327 ms on `cellular-step` and from 300 to
  1361 ms on `cellular-deep`: its keyframes (5x a delta frame) no longer
  overshoot its pacing of 1.5x the target rate, and the draft's media-queue
  terms that would answer that sender backlog were left out.

The shared pacer's low-rate correction and BBR3's one-datagram minimum send
quantum are implemented together in [moq-dev/moq#7606](https://github.com/moq-dev/moq/pull/7606).
GCC ([moq-dev/moq#7546](https://github.com/moq-dev/moq/pull/7546)) landed first,
so #7606 reran its in-tree row, `rises_to_target_under_gcc` (1 Mbit/s start, a
3 Mbit/s path opening to 12 Mbit/s), on all 8 seeds. The correction left it
unchanged: 1 late frame probing and baseline, the same p99, and the target
reached 5 s (1x) and 9 s (2x) after the path opened on every seed. The bake-off
must use the corrected pacer: earlier candidate rows below 2 Mbit/s, including
GCC's out-of-tree `tests::realtime` rows in #7546, can include up to 2x pacing
overshoot.

Collapse evidence for the comparison (maintainer, ✅ 2026-11-05, on
[moq-dev/moq#7952](https://github.com/moq-dev/moq/pull/7952)): BBR3's own
response time bounds its reported estimate; the loss-bound estimate and
Startup/recovery ordering fixes complete that quest. The lossless bufferbloat
case belongs in this comparison rather than a new estimator or enabling the
delay bound on `CongestionControl::Bbr` before the bake-off:

- Real sockets, `just rs rung-disable`, FFI ladder over moq-shaper's
  `cellular-step` (2 → 0.5 → 0.1 → 2 Mbit/s at 8 / 20 / 32 s): the
  500 kbit/s step lost no packets because the shaper queued them. The top
  rung disabled after 5.6 / 5.8 / 5.6 s with the fixes, versus
  5.4 / 5.7 / 5.9 s before. Startup's full-bandwidth exit and two `max_bw`
  filter advances account for the hold; no loss bound participates.
- Sparse-sender sim, seeds 1–4, 250 kbit/s media probing for 1.25 Mbit/s,
  40 ms RTT and a 12.5 kB drop-tail queue: after a 2 → 0.1 Mbit/s step,
  plain BBR3's `max_bw` held the old rate for about 17 s. The fixes let
  Startup exit on high loss after 3.2 s and first cut the estimate after
  4.2 s (seed 1), but ProbeRTT exit lifted the short-term bound 1.6 s
  later. The estimate reached ≤ 200 kbit/s after 17.0–17.1 s on plain
  BBR3, versus 8.3 s with the delay bound. The sim step was lossy; it
  explains the remaining model hold, not the lossless socket result.

Remaining work once the candidates finish:

- Run the shared comparison for `Gcc` and `Scream` (beside `Kbr`/BBR3) on the
  uplink presets: queuing delay p50/p95/p99, throughput, reaction time to a
  capacity step down, and share against one competing CUBIC flow, verifying both
  controllers rather than pruning either.
  It runs every candidate once over real moq-shaper sockets, measuring the
  `near-zero` noise floor too, so a candidate's own report may stay on the
  sim replicas (✅ 2026-11-01, maintainer, on
  [moq-dev/moq#7544](https://github.com/moq-dev/moq/pull/7544)).
  Start from the real-socket spikes `main` dropped, moq-tokio's
  `tests/integration/{receive_ts,scream}.rs` at `cb98f74a00`.
- Run every candidate under both sender models in one harness: a bulk
  upload, and an encoder that follows `bandwidth_estimate` (the model moq-cli
  and moq-ffi use, and the one GoogCC is built for). Decided 2026-11-01
  (maintainer, follow-up planning after the 2026-11-01 /quest-afk run): the
  candidates' own runs each used one model, so their rows don't compare.
  [moq-dev/moq#7544](https://github.com/moq-dev/moq/pull/7544)'s
  `tests::realtime` uploaded in bulk, which
  [moq-dev/moq#7546](https://github.com/moq-dev/moq/pull/7546) found
  understates GoogCC (low utilization from its 350 ms window allowance and
  additive increase), while
  [moq-dev/moq#7547](https://github.com/moq-dev/moq/pull/7547)'s
  `tests::scream` drove an adaptive encoder (30 fps, 2 s GOP, 5x keyframes).
- Before trusting a candidate's estimate to re-enable a stopped rung, weigh
  how far it overshoots the path under app-limited bursty media. SCReAMv2's
  estimate is its reference window over the RTT, not a delivery rate, so each
  keyframe burst grew it past the path: 241 kB/s on a 125 kB/s path in #7547,
  which let a rung with keyframes recover without a probe. The
  native rung disable could re-enable
  a rung the path can't carry on such an estimate, so the comparison reports
  each candidate's estimate against the path's capacity under the encoder
  model.
- Ship `Gcc` and `Scream` as named `CongestionControl` variants (`gcc`, `scream`)
  in moq-tokio (and accepted via `moq-relay`'s io_uring factory conversion in
  `rs/moq-relay/src/uring.rs`), mapped through `MoqCongestionControl` in moq-ffi
  and every binding in the cross-package sync table, and a `congestion-control`
  property on `moqsink` forwarded into its QUIC config (moq-gst has no CLI or
  TOML loader). Do not prune either controller (decided 2026-12-08, below).
- Report timestamp demand from `Gcc` and `Scream`'s `kongest::Factory`
  implementations through an additive, defaulted
  `Factory::receive_timestamps` method (start from
  [moq-dev/moq#11567](https://github.com/moq-dev/moq/pull/11567)'s plumbing,
  below), so both `moq-tokio` and `moq-uring` automatically enable
  `transport::Config::receive_timestamps` for `Gcc` and `Scream` without
  duplicating enum checks. (Historical 2026-10-30 note:
  `transport::Config::receive_timestamps` stayed off by default while awaiting
  controller graduation; superseded on 2026-12-08 by factory-driven auto-enable
  for `Gcc` and `Scream`.)
- Evaluate `bbr3::delay_bound` as an opt-in mode in the same shared comparison
  and sender models, after resolving the two items still open from
  [moq-dev/moq#7544](https://github.com/moq-dev/moq/pull/7544): trim
  `ProbeBW_UP`'s short transient queues, and explain or fix why post-drop
  utilization fell to 80% on `cellular-step` and `cellular-deep` where BBR3
  gets 98%. Then graduate it out of `lab` as an opt-in selection (the selector's
  shape is an implementation choice) or delete it, recording which and why;
  it never becomes `Kbr`'s default (decided 2026-12-13, below).
- Wire the `Gcc` and `Scream` moq-shaper runs into the nightly so a regression in
  queuing delay shows up.
- SCReAMv2's frame latency under main's corrected pacer: recover it, through
  the draft's media-queue terms (section 4.4) or headroom for keyframe
  pacing ([moq-dev/moq#7547](https://github.com/moq-dev/moq/pull/7547)'s
  rerun on [moq-dev/moq#7606](https://github.com/moq-dev/moq/pull/7606)).

Decided 2026-11-03 (maintainer, follow-up planning after the 2026-11-03 /quest-afk and /quest-complete runs): recovering SCReAMv2's frame latency (above) and resolving BBR3 `delay_bound`'s transient queues / post-drop utilization (moved out on 2026-12-08 and back on 2026-12-13, below) joined this quest's remaining work.

Moved to m4 2026-11-12 (maintainer, /quest-audit): its consumer, teleoperation uplinks, is deferred work, so nobody waits on it yet.

The controllers' target rate already reaches moq-cli and moq-ffi encoders
through `bandwidth_estimate` → `estimated_send_rate` → `set_bitrate`.
`moqsink` only exposes a read-only `estimated-send-rate` and never retunes
the upstream encoder, so a GStreamer pipeline at a fixed bitrate still queues
when capacity drops; [its own quest](/quest/0.24/moqsink-feedback.md)
owns that feedback. The comparison and shipping `Gcc` and `Scream` do not wait
on it.

Found 2026-11-14 by the [feature review](https://github.com/moq-dev/moq/pull/8764):
the candidates would publish unselectable with kongest's first
release. Decided 2026-11-14 (maintainer, pick on
[moq-dev/moq#8764](https://github.com/moq-dev/moq/pull/8764)): ✅ the cut ships
BBR through the existing selector and keeps GCC, SCReAM, and the BBR3 delay
bound off the published API. Decided 2026-11-15 (maintainer, /quest-complete,
on [moq-dev/moq#8850](https://github.com/moq-dev/moq/pull/8850)), in the
maintainer's words: "wait why a new crate? put them behind a feature then
definitely not a new crate". ✅ GCC and SCReAMv2 stay modules of
kongest, compiled only behind its `lab` test-support feature, which
also gates the delay bound's setter (rejected: a separate workspace-only
crate). This supersedes the earlier record of the #8764 pick as rejecting "an
unstable feature", which paraphrased the pick rather than quoting it.

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ split `bbr3::delay_bound` +
auto `receive_timestamps` on `CongestionControl::Kbr` out into
a `0.22.x` quest (removed 2026-12-13, below), and keep both `Gcc` and `Scream` here
without pruning either controller (WebRTC users may want them), shipping both as
named `CongestionControl` variants (`gcc`, `scream`) once verified instead of
keeping only one winner (rejected: pruning GCC and SCReAMv2; bundling GCC and
SCReAMv2 into `0.22.x` now).

Decided 2026-12-13 (maintainer, /quest-run, on
[moq-dev/moq#11567](https://github.com/moq-dev/moq/pull/11567#issuecomment-7677138231)):
✅ keep RTT-only KBR as `CongestionControl::Kbr`'s default, reversing the
2026-12-08 decision to graduate `bbr3::delay_bound` and auto-request receive
timestamps on default `Kbr`. The delay bound returns here as an opt-in mode
evaluated beside `Gcc` and `Scream`, and relays again request no timestamps
(rejected: slimming #11567 to opt-in or lab-only plumbing; shipping it as the
default with follow-up quests). #11567's measurements, timestamped against
RTT-only KBR:

- Wins, alone on native kuic links: cellular bulk p95 queueing delay
  118 → 51 ms (step), 103 → 58 ms (bursty), 192 → 79 ms (deep); lower probe
  queues at 100–200 ms RTT; faster lossless step-down (cc-sim 4 → 1 Mbit/s
  drain 1.74 → 0.81 s).
- Losses as the default controller: bulk share beside a CUBIC upload
  0.34 → 0.16; 2 Mbit/s live media beside CUBIC dropped 752 → 1757 of 1801
  frames; cellular utilization 11–14 percentage points lower; bulk step-up
  0.35 → 1.26 s; simulcast estimate reaching 95% of the returned link
  2.48 → 4.03 s over ten seeds; and seven interacting probe heuristics across
  kuic and kongest ([51c210af2a](https://github.com/moq-dev/moq/commit/51c210af2add07fd6ecef5c9601b481ee887230f)).

Reusable pieces on #11567's branch:

- The temporary `DELAY_BETA` drain pacing in ProbeBW_DOWN, after two flat
  timestamped probe rounds ([18609f638a](https://github.com/moq-dev/moq/commit/18609f638a2d1b90a724605a9fef4af54c0783e0)).
- `kongest::Factory::receive_timestamps()` and
  `kuic::transport::Config::for_connection()`, which resolve a factory's
  timestamp request once per connection for the handshake and ACK decoder
  ([18609f638a](https://github.com/moq-dev/moq/commit/18609f638a2d1b90a724605a9fef4af54c0783e0)).
- The adaptive-encoder sender and native probing in
  `rs/kuic/src/tests/realtime.rs`, beside the bulk sender
  ([3768f98cc8](https://github.com/moq-dev/moq/commit/3768f98cc80e90b3c7ddb80b066aa390b2d6f762)).

If default `Kbr` ever uses receive timestamps, feed forward delay into a
step-down detector that keeps `RttStepDown`'s `StandingDown` competing-flow
guard, rather than a separate bound that cedes share to loss-based flows.

## Related

- [Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)](/quest/0.24/quic-multipath-receive-ts.md) - enables `receive_timestamps` over multipath connections
