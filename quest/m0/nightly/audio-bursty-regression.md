# [M] The bursty audio rows pass their budgets again

## Goal

Nightly's `Audio quality` (`just test audio-quality --runtimes chromium --enforce`) passes the
`chromium-opus-48000-bursty` and `chromium-aac-44100-bursty` rows on a scheduled run on
`main`, fixed at the cause, without loosening a budget.

## Plan

Found by the Nightly triage of 2026-11-26. Both rows passed in run
[45459585582](https://github.com/moq-dev/moq/actions/runs/45459585582) (`5d86f05321`), then
regressed in two steps.

The 11-26 step, mid-run underruns and trims that grow with the run's length, is fixed by
[moq-dev/moq#9746](https://github.com/moq-dev/moq/pull/9746): a JS arrival read kept a fill
verdict for every skipped stretch since its join and judged them all again on each budget
change, so main-thread long tasks grew to a second. What remains is the 11-25 step, seen only on
the Nightly runner (`ubuntu-24.04-arm`):

- About 3 s after the join, arrivals stop for 300 to 800 ms and then land together. The opus
  row's target jumps to 700 to 900 ms, holds for one 20 s half-life, and trims about 450 ms when
  it falls, failing `trimmed_ms_per_min` and `target_ms_p95` in about half the runs (the bisect
  runs [45910365489](https://github.com/moq-dev/moq/actions/runs/45910365489),
  [45931921427](https://github.com/moq-dev/moq/actions/runs/45931921427), and
  [45950231382](https://github.com/moq-dev/moq/actions/runs/45950231382) among them). Nightlies
  up to 11-24 had no such gap.
- `native-opus-48000-bursty` has failed `trimmed_ms_per_min` and `target_ms_p95` since the same
  night, so the cause may sit below both players (relay or transport).
- The aac row failed only once, `av_lag_ms_p50` 8.2 on 11-25, and passed after.

Six local runs on an x86_64 developer host never showed the startup gap, before or after
[moq-dev/moq#9561](https://github.com/moq-dev/moq/pull/9561). The read-and-bisect step this
Plan used to name is done: the 11-29 Nightly is read below, and moq-dev/moq#9783's runner bisect
already found the first bad commit, so do not bisect `5d86f05321..420b8dcb0d` again.

Public API: none expected. Wire: none expected.

Updated 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes): [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783) (the `lite-05/06` drop-floor workaround for 5,000 sparse timestamp-key drops) is closed as superseded by [drop-lite06-rekey-and-timestamps](/quest/m0/drop-lite06-rekey-and-timestamps.md) (dropping `lite-05/06` timestamps and `Rekey`), [lite07-finalize](/quest/m2/lite07-finalize.md) (making `lite-07` the default), and [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md). Re-verify the bursty Nightly rows once those land, including a run with `lite-06` forced and sparse wire IDs (since `lite-07` publishers still write their group keys into `lite-06` headers on egress).

Verified 2026-11-29 (`/quest-start` takeover): the Waiting item cleared. The scheduled
Nightlies of 11-27 ([46038678705](https://github.com/moq-dev/moq/actions/runs/46038678705),
`f7a41c3ea5`), 11-28 ([46162157084](https://github.com/moq-dev/moq/actions/runs/46162157084),
`f101d7908e`), and 11-29 ([46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323),
`3be969a376`, the first with moq-dev/moq#9561 and moq-dev/moq#9746) pass `Audio quality` with all four bursty rows
inside their budgets, which are unchanged since `5d86f05321`. On 11-29 the opus rows' target p95
is 202 ms (chromium) and 192 ms (native), trimmed 0, and the chromium opus arrivals' largest gap
is 130 ms (11-24's was 178 ms), so no startup gap. That is not yet the Goal's "fixed at the
cause": the runner bisect on [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783) put the
11-25 step at [moq-dev/moq#9530](https://github.com/moq-dev/moq/pull/9530) (`f031ffec29`), where
every budget-widening update makes a lite-05/06 publisher's drop scan give up each run between
cached groups again, about 5,000 drops per widening for a minute of 20 ms audio, and found that
moq-dev/moq#9561's 100 ms groups only hide it (five times fewer runs).

[drop-lite06-rekey-and-timestamps](/quest/m0/drop-lite06-rekey-and-timestamps.md)
([moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954)) keys lite-05/06 copies by wire
sequence, but a publisher's lite-06 egress still writes the group's key as the wire sequence
(`lite::Group { key }` in `rs/moq-net/src/lite/publisher.rs`), and the harness's importers key
groups by media time (its arrivals show keys 100,000 apart, microseconds). So the harness's own
lite-06 publishers keep putting sparse wire IDs on the relay after it lands, and the default run
already covers the sparse case the maintainer asked for. Once it lands:

1. Measure the cause directly: port moq-dev/moq#9783's `a_join_names_no_gap_past_a_skipped_group`
   (Rust and JS, from `refs/pull/9783/head`), which widens a lite-06 join's budget from 100 ms
   to 200 ms over 20 ms groups. On main's code of 11-28 it named 82 runs, the whole history,
   where only the 4 gaps between the 5 newly served groups are owed. Keep it as a regression test
   once it names only those.
2. Dispatch Nightly's `Audio quality` on a branch (as `kixel-bisect/*` branches do), keeping
   Nightly's preceding rows so the bursty rows follow six 60 s rows on the same relay: as is;
   with `Join::DEFAULT` (`rs/moq-mux/src/container/join.rs`, which both `import fmp4` and
   `import ts` use) lowered to 20 ms, confirming in the capture that successive opus group keys
   start 20,000 us apart; and with the relay's `[listen] version` adding `moq-lite-07-wip` (as
   `test/drain/relay.toml` does), the publishers on `--connect-version moq-lite-07-wip`, and the
   players on lite-06. In the 20 ms runs, count the SUBSCRIBE_DROPs the relay sends after each
   budget-widening update with a temporary counter, as moq-dev/moq#9783's instrumented relay
   did: 2,500 to 5,000 per widening at `f031ffec29`. A clean playback run alone does not show
   the cause is gone, since the bad commit stalled in only about half the runs.
3. Compare the opus bursty rows against moq-dev/moq#9783's runner numbers: `3717c893a9` (before
   moq-dev/moq#9530, 20 ms) gave target p95 232 to 252 ms and trimmed 0; `f031ffec29` gave 752
   to 832 ms and 563 to 677 trimmed ms/min.
4. If step 1 still names the whole history, or the drop count per widening still scales with
   the cached groups, fix the cause in `moq-net`: a widening re-offers only the groups the new
   budget covers instead of rescanning the whole cached history, in Rust and JS (not
   moq-dev/moq#9783's drop-floor machinery, which the maintainer closed as superseded).
   Decided 2026-11-30 (maintainer, /quest-run): publishers may instead stop sending
   `SUBSCRIBE_DROP` on lite-05/06 subscriptions altogether, whichever is simpler; the
   closing criteria then read zero drops on those versions.
5. Close the quest when step 1 names only the owed gaps, the 20 ms runs send drops only for the
   groups each widening covers, and the next scheduled Nightly on `main` after
   drop-lite06-rekey-and-timestamps lands passes the bursty rows.

[lite07-finalize](/quest/m2/lite07-finalize.md) and
[lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md), the other two quests the
maintainer's note names, are not under Required because an m0 quest may not require a later
milestone. lite06-refuse-anchors, which lands after both, carries the rest of the re-check in
its own Validation: 20 ms runs on the finalized lite-07 default, unforced and with the players
forced to lite-06, each with the per-widening drop count.

## Required

- [Drop lite-05/06 timestamps and delete Rekey](/quest/m0/drop-lite06-rekey-and-timestamps.md) - keys lite-05/06 copies by wire sequence, the state the re-verification must measure
