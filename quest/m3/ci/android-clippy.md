# [S] Clippy runs on the Android target

## Goal

`just rs android` runs clippy for the Android target, so Nightly and the release gate, which
run the NDK-backed Android workflow, fail on lints in Android-only code
(`rs/moq-video/src/decode/backend/mediacodec.rs` and its encoder), and `main` passes it. The
merge queue's `just ci` has no NDK, so this catches them after merge; adding an NDK to the
queue is out of scope.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

Today `clippy::arc_with_non_send_sync` fails on `main` at
`rs/moq-video/src/decode/backend/mediacodec.rs:243` under Android clippy, which no recipe runs.
Found while landing [moq-dev/moq#9908](https://github.com/moq-dev/moq/pull/9908). Fix the lint
at its cause (the `Arc` holding a non-`Send` codec handle) rather than allowing it, then add
the clippy run to `just rs android`, reusing the build that recipe already does.
