# [S] Reduce CPU time and harden teardown in js/net history_after_live.test.ts

## Goal

Reduce per-case CPU time in `js/net/src/history_after_live.test.ts` well below Bun's 5 s timeout without raising the timeout or losing history-after-live boundary coverage, and ensure timed-out runs tear down their relay chains via `onTestFinished` / `fixture()`.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-11/README.md).

Evidence:

- `js/net/src/history_after_live.test.ts:144-160`: `drain()` wraps every single `reader.nextGroup()` and `group.readFrame()` call in `clock.drive(timeout(STALL, ...))` (roughly 1,200 timer/drive loops per 200-group x 5-frame drain, and x2 in prewarmed cases across the 26 cases at lines 165-204, with `FRAMES = 5` at line 48). That burns 2.0-2.5 s of CPU per case alone and times out at 5 s on busy hosts.
- `rs/moq-net/tests/integration/history_after_live.rs:131-138`: the Rust counterpart wraps the whole `drain(&mut reader)` once in `kio::clock::timeout(TIMEOUT, read)` instead of wrapping every group and frame read.
- `js/net/src/fixture.test-util.ts` (added in `0e8fda5a2e` / [moq-dev/moq#14228](https://github.com/moq-dev/moq/pull/14228)): provides `fixture()` using `onTestFinished` so timed-out Bun tests tear down resources immediately rather than leaking relay chains into the next test.
- Overlap note: open PR [moq-dev/moq#14692](https://github.com/moq-dev/moq/pull/14692) also edits `js/net/src/history_after_live.test.ts`; coordinate or rebase onto it if it lands first.

Steps:

1. Move `clock.drive(timeout(STALL, ...))` outside the per-group / per-frame loop in `js/net/src/history_after_live.test.ts` so each `drain()` (or `read()` / `probe()`) drives one outer timeout, matching `rs/moq-net/tests/integration/history_after_live.rs:131-138`.
2. Profile per-case runtime of `js/net/src/history_after_live.test.ts` after removing the per-frame drive overhead. Only trim `groups: 200` / `FRAMES = 5` if cases are still close to Bun's 5 s limit, and if trimmed, explicitly preserve multi-batch history/fill boundary coverage (never raise the timeout).
3. Migrate relay chain and reader cleanup in `js/net/src/history_after_live.test.ts` to `onTestFinished` / `fixture()` from `js/net/src/fixture.test-util.ts` (`0e8fda5a2e` pattern) so any timed-out case tears down cleanly.
4. Verify with `just js fast net history_after_live` and confirm per-case runtime is well below 5 s.

Public API: none. Wire: none.

## Closes

- [#14765](https://github.com/moq-dev/moq/issues/14765)
