# [S] Fix OBS token-refusal races and Dart QuicConfig option

## Goal

OBS output token refusals ignore stale callbacks from prior epochs and clear
prior refusal state on acceptance, and Dart `ListenOptions` exposes
`QuicConfig`.

## Plan

Decided 2026-11-21 (maintainer, /quest-plan of the exhaustive pre-cut
full-codebase audit): ✅ bundle these real low-severity OBS and Dart binding
bugs into a compact `m3` quest (rejected: dropping low-severity bugs; also
dropped `moq-boy` and `moq-ffi` internal lock refactors).

1. **`cpp/obs/src/moq-output.cpp:631-667`**: track a generation counter for
   `PresentToken` refusal callbacks so a late refusal from a superseded
   session cannot overwrite current state, and clear `token_refusal` when a
   token is accepted.
2. **`dart/moq/lib/src/server.dart:11-52,95-98`**: expose `QuicConfig` on
   `ListenOptions` and forward it into the underlying FFI listen config for
   parity with the other bindings.

Public API: additive optional `quic` field on Dart `ListenOptions`. Wire: none.
Add unit tests covering OBS stale refusal callbacks and Dart `ListenOptions`
forwarding.
