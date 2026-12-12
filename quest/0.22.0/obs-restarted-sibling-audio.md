# [S] Fix OBS "restarted sibling rendition plays its audio whole" failure

## Goal

`restarted sibling rendition plays its audio whole` (`cpp/obs/test/moq-source-test.cpp:1393`) passes reliably on `main` and `release`, fixed at its root cause without raising waits or adding retries. Non-goals: moving OBS's resume trim into `moq-audio`.

## Plan

Failed in `obs.yml` on `release` at the `0.22.0` cut (`c17e69b04d`, run `47703787111`, failing at `WaitFor([&] { write(); return g_audio_rewound.load(); })`). Exercises OBS's resume trim from [moq-dev/moq#10588](https://github.com/moq-dev/moq/pull/10588).

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10899](https://github.com/moq-dev/moq/issues/10899)): ✅ place in `0.22.x` rather than `0-urgent` so an untriaged single test failure does not block `0.22.1` backports.

- Reproduce under `nix develop .#obs -c bash sh/obs/unit.sh plain` (and under load / TSan) to determine whether the failure is a test synchronization race or a real regression where a restarted sibling rendition's audio is not rewound.
- Fix the root cause on `main` and port to `release` if `0.22.0` is affected.

Public API: none. Wire: none.

## Closes

- [#10899](https://github.com/moq-dev/moq/issues/10899)

## Related

- [OBS audio-candidate tests](/quest/0.22.0/obs-audio-candidate-timeouts.md) - sibling `moq-source-test.cpp` audio timeouts from `#10588`
- [Audio decoder resume trim](/quest/m4/audio-decoder-resume-trim.md) - planned move of OBS resume trim into `moq-audio`
