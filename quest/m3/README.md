# m3: later work, higher priority

## Goal

Work that follows the next breaking release and has someone waiting on it:
release execution after the cut, quests a named consumer needs, including
downstream deployments, bug fixes in shipped code, and active correctness,
formal verification, fuzzing, simulation, agent-guardrail, and UX quality work,
plus every m0 to m2 quest that need not block the `0.22.0` cut, which ships
later in a patch version. Internal, additive, and breaking work mix here; the
`0.22.0` cut sorts them by kind (clamped so no quest lands earlier than its
latest `Required` prerequisite) into m1 (internal / no public API or wire
impact), m2 (additive public API), and m3 (breaking API and wire changes).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the final pre-`0.22.0` API audit): ✅ deferred gateway `Import`/`Export` unification across `moq-srt`/`moq-rtmp`/`moq-rtsp`/`moq-webrtc` to [gateway-import-export-align](/quest/m3/gateway-import-export-align.md) (avoiding collision with [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185)) and folded 4 newly found non-breaking bugs (`moq_video::decode::Consumer::set_priority`, `moq_audio::bus::Strip::set_pan` `assert!`, Dart `Server.close()` native leak, `moq-gst` shared Tokio `RUNTIME`) into [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md), while putting the pre-`0.22.0` breaking cuts, consolidations, and fences in `m2/api-cut` (rejected: pulling gateway unification into `m2`; filing a separate `m3` bug quest; skipping non-breaking bugfixes).

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works and milestone consistency): ✅ move active correctness, formal verification, fuzzing, simulation, and UX quality quests from `m4` into `m3` (so the `0.22.0` cut sorts them straight into `m1` internal ahead of `m2` additive and `m3` breaking), gate `moq-net-subscribe-machine` and `moq-net-resume-failover` on `simplify-net-model` and `resume-track-consolidation` (the latter deleted 2026-12-06 as unimplementable as planned, so that gate is removed; the idea lives on in [moq-dev/moq#10821](https://github.com/moq-dev/moq/issues/10821)), and add new `m3` quests for the remaining high-ROI verification, guardrail, and UX gaps ([sim-metamorphic-cache](/quest/m3/sim-metamorphic-cache.md), [agent-guardrails](/quest/m3/agent-guardrails.md), [fuzz-e2ee-rtmp-js](/quest/m3/fuzz-e2ee-rtmp-js.md), [tsan-ffi-media-relay](/quest/m3/tsan-ffi-media-relay.md), [watch-av-replay-gate](/quest/m3/watch-av-replay-gate.md), [js-verify-bfs](/quest/m3/js-verify-bfs.md)). See [quest/README.md](/quest/README.md) for the updated 3-tier post-cut milestone model.

Decided 2026-12-04 (maintainer, `/quest-plan` for IETF `FETCH` parity, amended during review of [moq-dev/moq#10630](https://github.com/moq-dev/moq/pull/10630)): ✅ placed [ietf-live-fetch-cap](https://github.com/moq-dev/moq/pull/10816) and [ietf-js-fetch](/quest/m3/ietf-js-fetch.md) in `m3` and [ietf-timestamp-ids-all-drafts](https://github.com/moq-dev/moq/pull/10632) in `m2` (gating `0.22.0`, dropping `0.3.24` legacy-`0x08` rolling-upgrade interop so `0.22.0` ships uniform `moq-timestamp-03` Object IDs across drafts 18/20/22/23 and `0.22.0 -> 0.22.1` stays wire-compatible), restoring single-group `moq-transport` `FETCH` serving (draft-18 joining and standalone, draft-20/22/23 filtered) in `js/net` (reversing [moq-dev/moq#8445](https://github.com/moq-dev/moq/pull/8445)'s deletion after a pass-through IETF relay user report), retaining cleanly finished draft-18 joins past `PUBLISH_DONE` with a head pin released once answered or closed, capping open live-group `FETCH`es at `Largest Object` only for implicit-`Largest` filters (`Relative(1)`, `Absolute { end: None }`, `Unfiltered` on drafts 20/22/23) on origin and `moq-lite`-relayed tracks (never below `live_edge`, keeping `moq-transport`-relayed open live `largest_filter` `FETCH`es refused from cache until [ietf-range-fetch](/quest/m3/ietf-range-fetch.md) proxies upstream), keeping explicit whole-group and past-edge live `FETCH`es refused (`NOT_SUPPORTED`) on all drafts (18/20/22/23) so rolling upgrades and finished latest groups stay safe, landing the draft-23 `EndOfGroup` whole-group `RangeFetch` guard in both Rust and JS in `ietf-live-fetch-cap` (partially superseding the 2026-11-05 refusal in [unbounded-groups](/quest/m3/unbounded-groups/README.md) for implicit-`Largest` filters), and making `ietf-range-fetch` require both `ietf-timestamp-ids-all-drafts` and `ietf-live-fetch-cap` (rejected: keeping JS `FETCH` refused; capping explicit whole-group or past-edge live `FETCH`es on draft 18, drafts 20/22, or opt-in draft 23; capping `moq-transport`-relayed tracks from local cache; leaving `moq-lite`-relayed tracks refused until `ietf-range-fetch`; shipping a wire break for `ietf-timestamp-ids-all-drafts` in `0.22.1` or translating mixed-draft Object IDs; skipping post-`PUBLISH_DONE` join retention in JS; putting `ietf-live-fetch-cap`/`ietf-js-fetch` in `m0` or `m2`; backporting to `release`).

Decided 2026-12-04 (maintainer, `/quest-plan` on track abort semantics and track reuse): ✅ placed [non-live-track-retention](/quest/m3/non-live-track-retention.md) (closing [#10609](https://github.com/moq-dev/moq/issues/10609)) and the debug-only [debug-track-reuse-asserts](/quest/m3/debug-track-reuse-asserts.md) spike in `m3`, keeping both dropped/aborted tracks and dropped `Finished` tracks lookup-able in `broadcast.tracks` while cached or while a live `track::Requests` fill handler exists (including relay received copies while preserving route-loss failover), serving `Requests` fills and clean `Ok(None)` / `FIN` bounded `FETCH`es below the drop/abort edge, keeping `TRACKS_FINISH` on `Finished` drop, and switching `moq-archive` replay of unfinished (no-`.end`) tracks to the real drop state across Rust and JS `@moq/net`, while putting the breaking pre-`0.22.0` removals in `m2` ([drop-track-abort](https://github.com/moq-dev/moq/pull/10616); the archive `.end` cleanup folded into [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)) (rejected: aborted tracks only; RAM-cache-only without `Requests` fills; erroring bounded `FETCH`es below the edge; local/origin-only relay retention; emitting `TRACKS_FINISH` immediately on `finish()`; Pole B terminal `abort(err)` + `abort_at`; permanent release-build closed-name tombstones).

Decided 2026-12-04 (maintainer, `/quest-run`): ✅ moved `rs2ts-model-subset` from `m5` to `m3` (superseded 2026-12-07: deleted both `rs2ts-model-subset` and `safe-path` rather than degrading Rust hot-path performance for `rust2`; `kixel-ai/rust2` will evaluate WASM-first or `#[cfg]`-split approaches instead).
Decided 2026-12-02 (maintainer, `/quest-plan` of batched QUIC I/O and the `kuic` 0.1 API audit): ✅ placed additive write-coalescing work ([quic-write-coalescing](/quest/m3/quic-write-coalescing.md): `kio::hold()` on `moq-tokio`'s connection `Mutex`, `Buf::chain` in `moq-net`'s `Writer::poll_write` and production frame senders, and single-stream `async fn finish_with` / `SendStream::poll_write_buf_fin` wired into WebTransport close paths and short MoQ streams) in `m3`, dropping multi-stream `conn.batch` (YANGI for MoQ) and stream corking in `kuic`, while keeping the breaking pre-0.1 `kuic` API cleanup in `m2` (`kuic-api`) (rejected: placing additive batching in `m2`; keeping `conn.batch`; dropping `finish_with`).

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ placed the MPEG-TS broadcast-readiness bug-fix epics ([ts-import-bugs](https://github.com/moq-dev/moq/blob/f2308468975ef9cd6cbfe293e4b6d0ecbd16fcf1/quest/m3/ts-import-bugs/README.md), [ts-export-bugs](https://github.com/moq-dev/moq/blob/96c89f95831d4b85b6ec8312158c6919729e389c/quest/m3/ts-export-bugs/README.md)), additive trunk and clock quests (ts-passthrough-hardening, [srt-passthrough](/quest/m3/srt-passthrough.md), [ts-passthrough-rtp](/quest/m3/ts-passthrough-rtp.md), [declared-clock-spacing](/quest/m3/declared-clock-spacing.md)), and post-cut wire relaxation ([ts-descriptor-in-place](/quest/m3/ts-descriptor-in-place.md)) in `m3`, keeping only the pre-`0.22.0` raw passthrough wire change in `m2` and placing the structural simplifications ([ts-simplify-import](/quest/m4/ts-simplify-import.md), [ts-simplify-export](/quest/m4/ts-simplify-export.md)) and software verification epic ([ts-verify](/quest/m3/ts-verify/README.md), moved to `m3` on 2026-12-04) in `m4` (rejected: hardware IRD/commercial analyzer purchases; PID-split passthrough; dropping audio PES `Pack`).

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` full-codebase API audit): ✅ placed the audit's non-breaking bug and validation fixes ([api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md), [api-audit-js-fixes](https://github.com/moq-dev/moq/pull/10425)) and deferred `moq-tokio` binary scaffolding split ([moq-tokio-bin-split](/quest/m3/moq-tokio-bin-split.md)) in `m3`, keeping only breaking `0.22.0` API changes in `m2/api-audit` (rejected: bundling non-breaking fixes into `m2`; splitting `moq-tokio` before `0.22.0`).

Decided 2026-11-28 (maintainer, /quest-run): ✅ until the `0.22.0` cut, m0
to m2 hold only what the cut or lite-07 finalization needs, plus
semver-breaking API or wire changes; every other quest moved to m3 and ships
later in a patch version (rejected: moving only m1; keeping all of m0 as an
ops bucket). The [questline](/quest/README.md) states the rule.

Moved here: audit-instructions, front-drop-with-next-group, go-module-proxy,
mediacodec-resume-after-flush, owed-group-pass-over,
quic-ack-packing-and-pto-duplication, quic-path-return, split-moq-net-tests
(deleted 2026-12-07, its remaining move did not pay), tracks-limit, ts-unpadded-audio-buffer, and vr-demo-try from m1;
js-listing-synced-order and release-attest-backport from m0; and
hls-group-end-timing from m2.

Amended 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit):
`owed-group-pass-over`,
[go-module-proxy](/quest/m3/go-module-proxy.md), and
`kt-ffi-maven-0428` moved back to `m0`;
`front-drop-with-next-group` and
`hls-group-end-timing` moved back to `m2`;
`js-listing-synced-order` was deleted (already fixed on `main`); and
[time-placement-predecessor](/quest/m3/time-placement-predecessor.md) moved up
from `m4` for `moq-transcode` rungs.

Amended 2026-12-04 (maintainer, on
[moq-dev/moq#10607](https://github.com/moq-dev/moq/pull/10607)):
[hls-group-end-timing](https://github.com/moq-dev/moq/pull/10690) moved here from `m2`,
no longer gating the 0.22 cut; it lands in `0.22.0` if in time, else `0.22.x`.
That PR finishes its exporter and `moq-net` parts, leaving the quest the fMP4
passthrough importer's GROUP_END.

Decided 2026-11-05 (maintainer, milestone re-cut): the old m2 ("later work")
split in half by priority into m3 and m4. A quest joined m3 when a named
consumer or user-facing need waits on it, when it is release execution or a
bug fix in shipped code, or when an m0 to m3 quest requires it. A downstream
deployment's plans count as a consumer: work its near-term plans need joins
m3, work only its urgent plans need joins m1 or m2 by kind, and work only its
later plans need joins m4. The recurring hygiene audits live here behind the
cut, so the shift after the cut brings each into m1, as before.

Decided 2026-10-13: a feature does not block the breaking release merely
because it was in the next-wave backlog. Keep existing behavior correct in
m2, and defer new capabilities without changing their intended outcome.
Dependencies on m1 and m2 remain explicit. An implementation that discovers
a new necessary API break brings that decision to the maintainer before
proceeding.

Decided 2026-11-03 (maintainer, Kixel's quest audit): byte streams
and the mesh libraries rank first here, ahead
of [release execution](/quest/m3/release/README.md). Kixel's daemon builds on
them from `main` through a git submodule, so it needs them merged, not
released. They stay out of m1 and m2 so the cut does not wait on them; each
starts as soon as its prerequisites (sockets, fastest-reader pacing, outbound
federation) land. Superseded 2026-11-12 (maintainer, /quest-audit): both moved
to [m1](/quest/m1/README.md), since the cut no longer waits on m1. The mesh
libraries came back 2026-11-13, below; byte streams moved to Kixel 2026-11-14.
The mesh libraries left moq for Kixel on 2026-11-14 (maintainer): moq keeps
what a large live-media platform would use. Socket endpoints, the first of
those prerequisites, [leave for Kixel too](https://github.com/moq-dev/moq/pull/9029)
(2026-11-16).

Decided 2026-11-12 (maintainer, /quest-audit before the cut), from a read of
every quest against the code and the downstream quest trees:

- ✅ Quests with no named consumer and no bug in shipped code moved to
  [m4](/quest/m4/README.md) (rejected: keeping them here with a reason
  each): the intra-refresh epic, the vendored WebRTC cleanups, JS byte
  streams, the watch worker, the moq-transport refactors, and smaller
  cleanups.
- ✅ Quests gated on an outside party or shelved moved to
  [m5](/quest/m5/README.md): the ALSA runtime-loading pair, the OBS upstream
  epic, padding and the JS rung disable, the two GPU vendor proofs, and
  others.
- ✅ Promoted here from m4, each with a downstream deployment or application
  now waiting: Windows capture verification, the stock HLS player test, the
  Kotlin, Swift, and Dart interop clients, VA-API render tests on real
  hardware, and the WHIP/WHEP browser test.

Decided 2026-11-13 (maintainer, /quest-plan): no quest requires one in a later
milestone, since a blocker ranks by its own milestone and the earlier quest
would stall behind it.

- ✅ The 14 m1 quests that waited on m2 work moved here, the cluster-routing
  and mesh epics whole (rejected: m2, where the cut would wait on them;
  pulling their 12 breaking m2 blockers into m1). The
  [m1 README](/quest/m1/README.md) lists them.
- ✅ [cli-packaging](/quest/m3/cli-packaging.md)'s blockers,
  [capture-alsa-link](/quest/m3/capture-alsa-link.md) and the
  [Linux audio off cpal](/quest/m3/cpal-alsa-runtime.md), moved here from m5 (rejected:
  moving cli-packaging and nixpkgs-cli to m5, which waits for the cut).
- m3 is not gated, unlike m4 and m5, because it holds the
  [release cut](/quest/m3/release/cut.md) and its migration audit.

Updated 2026-12-08 (post-`0.22.0` migration): `m3` is now parked and blocked on
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md) while legacy
quests are classified into the versioned milestones, so `quest-run` never starts
unclassified breaking quests or the completed `0.22.0`
[release cut](/quest/m3/release/cut.md).

## Parked

- until [resplit-milestones](/quest/0.22.0/resplit-milestones/README.md) drains and retires `m3` - holds unclassified legacy quests (including breaking API/wire work and the completed `0.22.0` cut) so `quest-run` never starts them before classification into the versioned milestones

## Required

- [Re-split legacy m1-m5 quests into version-named milestones](/quest/0.22.0/resplit-milestones/README.md) - classifies and moves every remaining `m3` quest before retiring `m3`
