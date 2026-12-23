# [S] Diagnose and fix interop steady-state audio gaps without loosening the gate

## Goal

Keep the interop audio gap gate catching real underruns, diagnose why steady-state underruns occur 3.4 to 4.1 s after a track change in `followAudio` (`test/interop/clients/js/media.ts`), and fix the root cause (or report handoff vs steady-state phases while still failing regressions) rather than silently waiving steady-state silences.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ reject the 2026-12-22 AFK plan to make steady-state underruns report-only behind a hardcoded `buffered + 1 s` handoff margin. Do not loosen the interop audio-gap gate to mask flakes.

- Reproduce and trace the 3.4–4.1 s post-change audio silence in `followAudio` (`test/interop/clients/js/media.ts:739-810`) to determine whether it is a playout/buffering bug in `@moq/watch` or host contention in the browser harness.
- If handoff vs steady-state silences are reported separately in `test/interop/clients/js/public/gap-worklet.js`, keep both enforced (or fix the underlying underrun/harness contention rather than turning steady-state silence checks off).
- Verify with `just test media`.

Public API: none. Wire: none.

## Closes

- [#13067](https://github.com/moq-dev/moq/issues/13067)
