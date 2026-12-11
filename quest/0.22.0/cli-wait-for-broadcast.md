# [S] moq-cli's followers wait for a broadcast that is not there yet

## Goal

Every `moq-cli` command that follows a broadcast (`run_container`, `webrtc`, `rtmp`, `hls`, `export report`/`export health`, `transcode`, archive, and `play`), started before its publisher, waits until the broadcast is served, then serves it, rather than exiting with "failed to resolve" or "went offline before serving". It stops when the session closes or the command is cancelled. Non-goals: `moq-cli fetch`, which deliberately fails fast on a missing path; and any change to `moq-net` the maintainer has not approved.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3, waiting by default with no flag (rejected: an opt-in `--wait` flag as the reporter asked, because waiting is the right default for a follower, so a flag adds nothing; and closing).

Root cause (checked on `main` at `8bb6965325`): the issue blames a placeholder instance taken over by the real one, but "failed to resolve" comes from the *first* `available()` returning an error. That happens when a covering route (a dynamic claim, or a relay prefix) refuses a path that has no publisher yet. moq-net already handles this: a refusal is returned once, and the next call waits for the serving route to change (`rs/moq-net/src/model/follow.rs`, test `announced_waits_for_a_route_change_after_a_refusal`). The bug is that moq-cli exits on that first refusal:
- It reads once in `rs/moq-cli/src/main.rs` `run_container` (which also exits on `Ok(None)`), `webrtc.rs`, `rtmp.rs`, `hls.rs`, and `report.rs` `follow_report` (behind `export report` and `export health`).
- It loops but exits on a refusal in `transcode.rs` `Following::run` (`event?`), `archive.rs` `follow`, and `play/media.rs`.

Only `report.rs` `read_echo` waits the right way: it skips `Ok(None)`, logs a refusal, and waits. Factor one shared helper and use it at every call site above. `read_echo`, `media.rs`, and `archive.rs` stop by matching `moq_net::Error::Closed`, which AGENTS.md forbids ("Never match on errors"). Retrying on every error instead would spin, because `available()` returns `Closed` at once on every call after the origin closes. So the helper takes a stop signal the caller already has, such as the command's cancellation token or `moq_net::Session::closed()` (`rs/moq-net/src/session.rs`), threaded in where a caller holds only an origin. `origin::Consumer` has no closed signal of its own. If threading the session in proves impractical, adding one is public API: ask the maintainer before adding it.

Test it against an in-process relay with a dynamic origin whose covering claim refuses the first request. Wait until the export has received that refusal and is waiting for a route change (an awaited event, or a paused or simulated clock, never a real sleep), then publish, and check that the export serves media. Publishing while the first `available()` is still pending would let today's one-shot read pass.

The reporter, [ksletmoe-aws](https://github.com/ksletmoe-aws), offered a PR. Invite them to take this quest.

Public API: none. CLI: behavior only (waiting instead of exiting).

## Closes

- [#10494](https://github.com/moq-dev/moq/issues/10494)
