# [S] Re-verify Nightly bursty audio on the lite-07 default

## Goal

Once `moq-lite-07` is the default, Nightly's bursty audio rows show no history-wide drop rescan, with players negotiating `lite-07` and with players forced to `lite-06`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on legacy lite support and on `moq-net` root causes): drop all `lite-05/06` `FETCH` (client and server) as a planned compat break; `m2`, before `0.22.0`, after [Finalize moq-lite-07](/quest/m2/lite07-finalize.md). Supersedes and closes [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783) (`lite-06` sparse timestamp-key drops).

Decided 2026-11-30 (maintainer, /quest-run, on [#9965](https://github.com/moq-dev/moq/pull/9965)): keep the `lite-05/06` datagram bridge as it stands, and send a `lite-05/06` datagram key above 2^53-1 as it is.

Decided 2026-12-03 (maintainer, on [moq-dev/moq#10491](https://github.com/moq-dev/moq/pull/10491)), superseding the 2026-11-29 refusal of time-addressed subscriptions:
- ✅ Keep time starts over `lite-05/06` copies. Copies are untimed since [moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954), so `Start::Time(k)` on an untimed copy is the wire group sequence: a mapping, not emulation (rejected: refusing every unplaced time start, which breaks key-addressed readers through a legacy hop and deletes almost nothing).
- ✅ Keep `edge_from_groups`, `set_live_from`, `fills_from_start` and the `Bounds::legacy` absent-start mapping until `lite-05/06` itself goes; live playback over `lite-05/06` needs them.
- ✅ Accept that a part-of-group fill over `lite-05/06` isn't served without `FETCH`: released `lite-05/06` subscriptions are always live from the latest group, never a mid-group join.

[moq-dev/moq#10590](https://github.com/moq-dev/moq/pull/10590) dropped `lite-05/06` `FETCH` and `Frames::floor`. What remains is the Validation the maintainer asked for on closing [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783), which needs `lite-07` as the default:

- Dispatch a branch Nightly run with `Join::DEFAULT` (`rs/moq-mux/src/container/join.rs`) lowered to 20 ms, since the shipped 100 ms groups hide a history-wide drop rescan: once unforced, confirming publishers and players negotiate `lite-07`, and once with the players forced to `lite-06`, so the relay serves the `lite-07` publishers' sparse group keys as `lite-06` wire IDs.
- In each, the relay sends SUBSCRIBE_DROPs after a budget widening only for the groups it newly covers (count them with a temporary counter), and the opus rows' target p95 and trimmed ms/min stay at `main`'s level.
- Fix any regression at its root in its own PR, then delete this quest.

## Required

- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - makes `lite-07` the default, so only released peers still speak `lite-05/06`
