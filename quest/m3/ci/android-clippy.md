# [S] Clippy runs on the Android target

## Goal

`just rs android` runs clippy for the Android target, so lints in Android-only code
(`rs/moq-video/src/decode/backend/mediacodec.rs` and its encoder) fail before they land, and
`main` passes it.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

Today `clippy::arc_with_non_send_sync` fails on `main` at
`rs/moq-video/src/decode/backend/mediacodec.rs:243` under Android clippy, which no recipe runs.
Found while landing [moq-dev/moq#9908](https://github.com/moq-dev/moq/pull/9908). Fix the lint
at its cause (the `Arc` holding a non-`Send` codec handle) rather than allowing it, then add
the clippy run to the recipe the merge queue already runs, without rebuilding what that job
already built.
