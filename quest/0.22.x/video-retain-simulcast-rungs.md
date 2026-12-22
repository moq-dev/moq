# [S] Retain unwatched simulcast rungs when Options::retain is set

## Goal

A simulcast rung (`Options::lower: Some(_)`) with `Options::retain` keeps encoding unwatched so a late viewer or fetch reads its recent past, while still enforcing bandwidth grants (disabling when unfunded and re-enabling when funded), and `moq import capture --video-file ... --video on --rendition` retains every size's recent past.

Non-goals: changing device capture (`rs/moq-video/src/encode/capture.rs`, where only the captured original retains unwatched history), bypassing bandwidth grant enforcement at ceiling, or changing public method signatures or wire format.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#13006](https://github.com/moq-dev/moq/issues/13006)):
- ✅ Honor `Options::retain` on simulcast rungs (`lower: Some(_)`) while preserving bandwidth grant enforcement, and retain every rung under `--video-file ... --video on --rendition`, partially superseding the 2026-12-20 decision in [video-unwatched-simulcast-rungs](https://github.com/moq-dev/moq/pull/12860) ([moq-dev/moq#12782](https://github.com/moq-dev/moq/issues/12782)) that kept `retain` base-only (rejected: keeping `retain` ignored whenever `lower.is_some()`; bypassing `unwatched` into `write_captured` at ceiling; extending device capture to retain scaled rungs). Non-retained rungs (`retain: false`, including `--video demand`) keep `#12860`'s drain-and-close behavior; callers who opt into `retain: true` or `--video on` (the CLI default) accept the continuous encode cost across funded rungs so late viewers joining a file publish can fetch any rung's recent past.

Guidance:

1. **Preserve grant enforcement for retained simulcast rungs (`rs/moq-video/src/encode/producer.rs`)**:
   - In [moq-dev/moq#12860](https://github.com/moq-dev/moq/pull/12860) (`18b1feca`), `Producer::write` (`producer.rs:424`) gates `write_captured` on `self.retain && self.lower.is_none()`, routing retained simulcast rungs into `!self.demand.wanted()` -> `close()` + `unwatched()` (`:442`), which closes the encoder instead of retaining history.
   - Keep `write_captured` for retained base renditions (`self.retain && self.lower.is_none()`), where unwatched writes rest at ceiling and encode without following a viewer's grant.
   - For a retained simulcast rung (`self.retain && self.lower.is_some()`), do **not** bypass into `write_captured` at ceiling (which skips grant enforcement) and do **not** enter `close()` + `unwatched()`. Follow the bandwidth grant (`self.follow().await`) and encode (`self.encode(frame).await`) whether or not a viewer is attached, so a congestion-unfunded rung still disables and drops frames until funded again, and viewer departure emits no spurious timeline discontinuity (`mark()`).
   - Update doc comments on `Options::retain`, `Producer`, and `Producer::write` in `rs/moq-video/src/encode/producer.rs` (and mirror any affected wording in `rs/moq-ffi/src/video.rs`, `rs/libmoq/src/video.rs`, `doc/lib/rs/moq-video.md`, and `doc/bin/cli.md`, explicitly noting that `--video-file` with `--video on --rendition` retains every funded rung whereas device capture encodes scaled rungs only while watched).
   - Leave device capture (`rs/moq-video/src/encode/capture.rs:925`, `retained = (!on_demand).then_some(original)`) unchanged.
2. **Retain all rungs on `--video-file` with `--video on` (`rs/moq-cli/src/publish/file.rs`)**:
   - Remove `rung.retain = false;` on scaled rungs (`file.rs:215`) so every rung inherits `options.retain` (`args.video == Mode::On`, `:187`), and update the comment at `:185-186`.
3. **Tests**:
   - `rs/moq-video/src/encode/producer/test.rs`: verify a `lower: Some` rung with `retain: true` keeps encoding unwatched while funded, disables when the grant drops below its floor and resumes on a keyframe when funded again, and marks no discontinuity when a viewer leaves.
   - `rs/moq-cli/src/publish/file/test.rs`: verify `--video on --rendition` retains frames across scaled and full-size rungs before a viewer arrives, while `--video demand --rendition` still gates every rung on demand.

Public API: none (behavior change on `Options::retain`). Wire: none.

## Waiting

- moq-dev/moq: [fix(video): stop encoding unwatched simulcast rungs in Producer::write](https://github.com/moq-dev/moq/pull/12860) merges to `main` (check with `gh pr view 12860 -R moq-dev/moq --json state`)

## Closes

- [#13006](https://github.com/moq-dev/moq/issues/13006)
