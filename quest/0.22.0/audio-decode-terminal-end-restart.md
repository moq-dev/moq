# [S] Reset audio decoder when a terminal End opens a new group

## Goal

Fix both `moq-audio` (`rs/moq-audio/src/decode/consumer.rs`) and `@moq/watch` (`js/watch/src/audio/terminal.ts`) so a terminal `End` opening a new group after a prior terminal group triggers an encoder-restart reset and Opus pre-skip trimming, with regression tests on both sides and no API or wire changes.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11069](https://github.com/moq-dev/moq/issues/11069) (found during review of [moq-dev/moq#11021](https://github.com/moq-dev/moq/pull/11021)). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped Rust and JS decoders (Cross-Package Sync).

Verified state on `main`:
- Rust (`rs/moq-audio/src/decode/consumer.rs:705-715, 772-778`): `Step::End { group, end }` unconditionally overwrites `self.end = Some(end); self.end_group = group;`. `begin()` only calls `self.restart()?; self.fresh_encoder();` when a `Packet` arrives with `self.end.is_some() && group != self.end_group`. If a new group starts with `Step::End` while `self.end.is_some()` from a prior terminal group, `self.end_group` is overwritten before its packets run `begin()`, so the decoder never resets (missing Opus pre-skip trim and retaining the prior epoch's resampler tail).
- JS (`js/watch/src/audio/terminal.ts:106-110`): identical bug: `if (read.kind === "end")` overwrites `this.#endGroup = read.group` and returns `false` without signaling a restart when `#endGroup !== undefined && read.group !== this.#endGroup`.
- Reachable on `main` via `Producer::discontinuity()` -> sub-frame `write()` -> `Producer::finish()`, and directly exercised by [moq-dev/moq#11021](https://github.com/moq-dev/moq/pull/11021).

Implementation guidance:
- In `rs/moq-audio/src/decode/consumer.rs`, when `Step::End { group, end }` arrives while `self.end.is_some() && group != self.end_group`, trigger `self.restart()?; self.fresh_encoder();` (or preserve a pending-restart flag consumed by the group's first packet) before updating `self.end` and `self.end_group`.
- Mirror the exact fix in `js/watch/src/audio/terminal.ts` so `Terminal` signals a restart when a new group opens with an `end` after a prior terminal group.
- Add regression tests in both `rs/moq-audio` and `js/watch` verifying encoder restart and Opus pre-skip trim across consecutive terminal-`End` groups.

Public API: none. Wire: none.

## Closes

- [#11069](https://github.com/moq-dev/moq/issues/11069)
