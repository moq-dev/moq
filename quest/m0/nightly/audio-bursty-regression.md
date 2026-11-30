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

Updated 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes): [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783) (the `lite-05/06` drop-floor workaround for 5,000 sparse timestamp-key drops) is closed as superseded by drop-lite06-rekey-and-timestamps (dropping `lite-05/06` timestamps and `Rekey`), [lite07-finalize](/quest/m2/lite07-finalize.md) (making `lite-07` the default), and [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md). Re-verify the bursty Nightly rows once those land, including a run with `lite-06` forced and sparse wire IDs (since `lite-07` publishers still write their group keys into `lite-06` headers on egress).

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

drop-lite06-rekey-and-timestamps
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

Measured 2026-11-30 (`/quest-start` on
[moq-dev/moq#10037](https://github.com/moq-dev/moq/pull/10037)): step 1 is ported, and its head's
`TrackRun::name_history` (Rust, mirrored in JS) makes it name one history run plus the 4 owed
gaps. Step 2 ran on the Nightly runner with a temporary relay counter, branches
`measure/audio-bursty/*`, all with the stock budgets:

| Variant | Run | chromium opus bursty: target p95, trimmed ms/min | native opus bursty | Longest chromium arrival gap | Most drops within 100 ms of a widening |
| --- | --- | --- | --- | --- | --- |
| main, 20 ms groups | [46511821267](https://github.com/moq-dev/moq/actions/runs/46511821267) | 1002, 861 (fail) | 2052, 1954 (fail) | 808 ms at 3.5 s | 473 |
| moq-dev/moq#10037, 20 ms groups | [46511811959](https://github.com/moq-dev/moq/actions/runs/46511811959) | 682, 460 (fail) | 852, 671 (fail) | 306 ms at 3.5 s | 292 |
| moq-dev/moq#10037, 20 ms, lite-07 publishers, lite-06 players | [46511816801](https://github.com/moq-dev/moq/actions/runs/46511816801) | 862, 569 (fail) | 732, 541 (fail) | 332 ms at 3.5 s | 121 |
| moq-dev/moq#10037, 100 ms groups (as is) | [46511807350](https://github.com/moq-dev/moq/actions/runs/46511807350) | 202, 0 (pass) | 192, 0 (pass) | 151 ms | 298 |

The captures confirm successive opus group keys 20,000 us apart in the 20 ms runs. So the stall
survives at 20 ms, and a widening still sends hundreds to thousands of drops (up to 2,137 before
the next budget change at 20 ms). Two local runs with per-drop logging found the two paths the
head's fix misses, both from lite-05/06's drop window covering keys from 0:

- A budget change that lands before the SUBSCRIBE_START resolves (`Single::Waiting`): the rescan
  it arms reports, after the start, every run `name_skipped` left untold below it, one per gap
  and per stale cached group (852 in one 100 ms run).
- On the relay, `join_start(floor, Duration::MAX)` stops at the copy's own feed start, so the
  head names no history; the front's widened window then reaches below that feed start, and
  the history comes back from upstream as one `NotFound` drop per gap from key 1 (3,229 in
  583 ms in one 20 ms run).

The fallback was tried too: a lite-05/06 publisher that sends no SUBSCRIBE_DROP fails 25 of
`moq-net` and `moq-relay`'s tests, among them `track_tail::skipped_groups_end_without_the_grace`
(a reader waits out the grace for each skipped key), `relay_upstream_close`, and
`quic_sim::one_relay` and `two_relays` (a relayed track never finishes). So it is not an option
without a substitute for those drops. What remains is step 4's fix for both paths: bound a
lite-05/06 subscription's drop window, and its front's reach below a copy's feed start, at the
group a no-start join is placed at under its budget, not at key 0.

Decided 2026-11-30 (maintainer, /quest-run): ✅ start the drop window and front reach at the
budget join (rejected: land the partial fix plus a follow-up quest; the no-SUBSCRIBE_DROP
fallback plus a grace substitute)

Measured 2026-11-30, after `ee8c4751f0` (the drop floor: lite-05/06 drops below where delivery
starts are held until a served group lowers the start, and a budget change names the history the
copy vouches for once):

| Variant | Run | chromium opus bursty: target p95, trimmed ms/min | native opus bursty | Longest chromium arrival gap |
| --- | --- | --- | --- | --- |
| drop floor, 20 ms groups | [46530159981](https://github.com/moq-dev/moq/actions/runs/46530159981) | 502, 301 (fail) | 392, 0 (fail, budget 350) | 323 ms |
| drop floor, 20 ms groups, rerun | [46530165421](https://github.com/moq-dev/moq/actions/runs/46530165421) | 402, 0 (fail, budget 400) | 392, 0 (fail, budget 350) | 176 ms |
| drop floor, 20 ms, lite-07 publishers, lite-06 players | [46530170138](https://github.com/moq-dev/moq/actions/runs/46530170138) | 762, 560 (fail) | 732, 540 (fail) | 564 ms |

The most drops within 100 ms of a widening fell from 473 (chromium) and 270 (native) on main to
about 110 and 6, so the widening bursts are gone, but the 20 ms bursty rows still miss their
budgets by a few ms with nothing trimmed. The 20 ms runs on main and on every variant here also
fail the mild, step, and wide opus rows, so 20 ms groups miss these budgets for a reason beyond the
widening drops.

[lite07-finalize](/quest/m2/lite07-finalize.md) and
[lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md), the other two quests the
maintainer's note names, are not under Required because an m0 quest may not require a later
milestone. lite06-refuse-anchors, which lands after both, carries the rest of the re-check in
its own Validation: 20 ms runs on the finalized lite-07 default, unforced and with the players
forced to lite-06, each with the per-widening drop count.
