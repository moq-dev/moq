# [L] Deterministic A/V, ABR, and failover UX replay gate in just ci

## Goal

Give every PR touching `js/{watch,hang,net,signals,clock}` a fast, deterministic end-to-end UX regression gate in `just ci` that proves what a real viewer experiences: bounded time-to-first-frame (TTFF) with a stage breakdown, bounded video freezes and A/V skew under bufferbloat, stable ABR downgrade and recovery on a bandwidth staircase without oscillation, bounded stall on publisher switch or relay `GOAWAY`/kill failover, and truthful player UI state (never showing playing while frames are frozen).

Non-goals: replacing real-browser / real-network Nightly measurements ([audio-bufferbloat-av](/quest/m3/audio-bufferbloat-av.md), [video-quality](/quest/m3/video-quality/README.md)), or inventing arbitrary pass/fail numbers not grounded in protocol/physical invariants or Nightly baselines.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works):

- ✅ Build a fast deterministic A/V + ABR + failover UX replay suite on `@moq/clock`'s `Manual` clock inside `just ci` (complementing the expanded live Nightly rows in [audio-bufferbloat-av](/quest/m3/audio-bufferbloat-av.md)) (rejected: relying only on Nightly browser runs where regressions land on `main` before detection; testing only audio replays while leaving video freeze, ABR oscillation, failover stall, and UI truthfulness ungated).

Implementation steps:

- Generalize the existing `test/audio-quality --replays --enforce` pattern into a deterministic replay suite running in `bun test` (wired into `sh/dispatch.sh` for PRs touching `js/{watch,hang,net,signals,clock}` and `test/audio-quality` / replay fixtures) on `@moq/clock`'s `Manual` clock so runs are bit-reproducible and finish in seconds without real-time sleeps.
- Drive the real `js/watch` pipeline (`Sync`, `AudioRing`, rendition/ABR selector, catalog handler, and UI status signals) against a deterministic mock `VideoDecoder` (modeling realistic per-frame decode latency and keyframe dependency) and mock/recorded transport traces:
  - **TTFF stage breakdown**: measure connect/catalog, first-group-arrival, decode-prime, and first-render times; verify `sum(parts)` accounts for total TTFF and detect regressions in stage handoffs (for example, unnecessary waits on an unprimed audio or video track).
  - **Bufferbloat & A/V sync trace**: replay recorded and synthetic bufferbloat arrival traces (queue growth until drop, never random loss); verify video freeze count (inter-frame gaps past `2 * frame_interval`), max freeze duration, post-congestion recovery time, audio continuity, and steady-state A/V skew.
  - **ABR bandwidth-staircase trace**: step available bandwidth down below the top rung, hold, and step back up; verify downgrade completes within a bounded number of GOP intervals, rung oscillation stays bounded per step, audio remains continuous, and playback recovers to the higher rung after bandwidth returns.
  - **Failover & publisher-switch trace**: inject relay `GOAWAY`, connection drop/reconnect, and live publisher restart with the same broadcast path; verify bounded stall, clean decoder flush/resync on the new keyframe, and zero permanent wedging.
  - **UI truthfulness (`NeverFrozenSilently`)**: assert that player status signals never remain in a steady `"playing"` state while video presentation timestamps fail to advance past the stall threshold (must transition to buffering/stalled/reconnecting or offline as appropriate, and return cleanly once frames resume).
- Derive every budget from structural/physical invariants (GOP duration, `2 * frame_interval`, trace congestion window, `sum(parts)`) or calibrate from measured Nightly/replay baselines recorded alongside the fixtures rather than arbitrary constants.
- Include negative-control unit checks (intentional injected stall, broken ABR hysteresis, stuck `"playing"` status) proving each UX assertion actually fails when the corresponding behavior regresses.

Public API: none. Wire: none.

## Related

- [Audio continuity, video freeze budgets, and ABR adaptation under bufferbloat](/quest/m3/audio-bufferbloat-av.md) - live real-browser / `moq-shaper` Nightly complement to these deterministic PR replays
- [Video quality](/quest/m3/video-quality/README.md) - VMAF/SSIM perceptual quality harness on GPU runners
- [Watch test waits](/quest/m3/watch-test-waits.md) - removes wall-clock sleeps in `js/watch` tests using `@moq/clock`
- [Replace JS TLA+ flow models with a TypeScript BFS checker](/quest/m3/js-verify-bfs.md) - proves finite-state UI/player invariants exhaustively alongside these trace replays
