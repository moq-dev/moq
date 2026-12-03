# [S] moq-cli's exports wait for a broadcast that is not there yet

## Goal

A `moq-cli` export (the container export in `run_container`, plus `webrtc`, `rtmp`, and `hls`) started before its publisher waits until the broadcast is served, then serves it, rather than exiting with "failed to resolve" or "went offline before serving". It stops when the session closes or the command is cancelled. Non-goals: `moq-cli fetch`, which deliberately fails fast on a missing path; and any change to `moq-net`.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3, waiting by default with no flag (rejected: an opt-in `--wait` flag as the reporter asked, because AGENTS.md avoids opt-in flags; and closing).

Root cause (checked on `main` at `8bb6965325`): the issue blames a placeholder instance taken over by the real one, but "failed to resolve" comes from the *first* `available()` returning an error. That happens when a covering route (a dynamic claim, or a relay prefix) refuses a path that has no publisher yet. moq-net already handles this: a refusal is returned once, and the next call waits for the serving route to change (`rs/moq-net/src/model/follow.rs`, test `announced_waits_for_a_route_change_after_a_refusal`). The bug is that moq-cli reads only once:
- `rs/moq-cli/src/main.rs` `run_container` (`follow.available()`, also exiting on `Ok(None)`)
- `rs/moq-cli/src/webrtc.rs`, `rs/moq-cli/src/rtmp.rs`, and `rs/moq-cli/src/hls.rs`

`rs/moq-cli/src/report.rs` already loops the right way: it skips `Ok(None)`, logs a refusal, and waits. `rs/moq-cli/src/play/media.rs` loops on `Ok(None)` but still exits on a refusal. Factor one shared helper that waits for the first broadcast, use it in all four exports, and in `play` if it fits. Both `report.rs` and `media.rs` stop by matching `moq_net::Error::Closed`, which AGENTS.md forbids ("Never match on errors"). Stop on the session's or origin's closed signal instead, and move those two callers over if the helper replaces their loops.

Test it against an in-process relay with a dynamic origin: subscribe first, publish a moment later, and check that the export serves media.

The reporter, [ksletmoe-aws](https://github.com/ksletmoe-aws), offered a PR. Invite them to take this quest.

Public API: none. CLI: behavior only (waiting instead of exiting).

## Closes

- [#10494](https://github.com/moq-dev/moq/issues/10494)
