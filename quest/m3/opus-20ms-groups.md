# [M] The opus audio rows pass their budgets at 20 ms groups

## Goal

Nightly's `Audio quality` passes every opus row, chromium and native, with the importers'
groups lowered to 20 ms (`Join::DEFAULT` in `rs/moq-mux/src/container/join.rs`), as
`3717c893a9` did, with the cause found by a bisect and fixed, without loosening a budget.

## Plan

Found while measuring [moq-dev/moq#10037](https://github.com/moq-dev/moq/pull/10037), which
fixed the lite-05/06 drop bursts after each budget widening. The shipped 100 ms groups pass the
bursty rows (chromium opus target p95 202 ms, native 192 ms, trimmed 0, run
[46511807350](https://github.com/moq-dev/moq/actions/runs/46511807350)). At 20 ms groups every
opus row fails, before and after that fix, and with lite-07 publishers too, so the cause is not
the widening drops. [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783)'s runner
measured `3717c893a9` (before [moq-dev/moq#9530](https://github.com/moq-dev/moq/pull/9530)) at
20 ms: target p95 232 to 252 ms on the opus bursty row, trimmed 0.

Decided 2026-11-30 (maintainer, /quest-run): ✅ land moq-dev/moq#10037, judging the bursty rows
at the shipped 100 ms groups, which pass, and bisect the 20 ms failures in this m3 quest
(rejected: keep open until the 20 ms rows pass; re-baseline the 20 ms budgets; bisect in m0)

Measured 2026-11-30 on the Nightly runner (`ubuntu-24.04-arm`), Nightly trimmed to
`Audio quality` with stock budgets, chromium opus target p95 / trimmed ms/min (the first number
of each pair is target p95):

| Variant | Run | bursty (400 / 280) | mild (200 / 280) | step (200 / 280) | wide (620 / 280) | native opus rows |
| --- | --- | --- | --- | --- | --- | --- |
| main | [46511821267](https://github.com/moq-dev/moq/actions/runs/46511821267) | 1002 / 861 | 1242 / 1233 | 1302 / 1194 | 1442 / 1266 | all four fail, target p95 1012 to 2052 |
| first fix | [46511811959](https://github.com/moq-dev/moq/actions/runs/46511811959) | 682 / 460 | 742 / 565 | 802 / 712 | pass | all four fail, target p95 532 to 852 |
| first fix, lite-07 publishers, lite-06 players | [46511816801](https://github.com/moq-dev/moq/actions/runs/46511816801) | 862 / 569 | 522 / pass | 582 / 392 | 662 / 396 | all four fail, target p95 692 to 812 |
| drop floor | [46530159981](https://github.com/moq-dev/moq/actions/runs/46530159981) | 502 / 301 | 342 / pass | 502 / 350 | pass | bursty 392, mild 192, step 175 fail target p95 |
| drop floor, rerun | [46530165421](https://github.com/moq-dev/moq/actions/runs/46530165421) | 402 / pass | 362 / pass | 442 / pass | pass / 306 | all four fail target p95, 173 to 412, trimmed 0 |
| drop floor, lite-07 publishers, lite-06 players | [46530170138](https://github.com/moq-dev/moq/actions/runs/46530170138) | 762 / 560 | 522 / 367 | 582 / pass | 822 / 369 | all four fail, target p95 732 to 812 |

Measured 2026-12-04 on `main` with lite-07 the default ([moq-dev/moq#10595](https://github.com/moq-dev/moq/pull/10595)), chromium only:

| Variant | Run | bursty (400 / 280) | mild (200 / 280) | step (200 / 280) | wide (620 / 280) |
| --- | --- | --- | --- | --- | --- |
| lite-07 players | [47414638572](https://github.com/moq-dev/moq/actions/runs/47414638572) | pass (222 / 0) | pass (102 / 0) | pass (142 / 0) | pass (242 / 0) |
| lite-06 players, sparse-join fix ([moq-dev/moq#10635](https://github.com/moq-dev/moq/pull/10635)) | [47458960976](https://github.com/moq-dev/moq/actions/runs/47458960976) | pass (342 / 0) | 242 / pass | 402 / pass | pass (402 / 0) |

The lite-07 rows now pass at 20 ms (native opus too, target p95 212 on bursty), so what is left
is lite-06 players' mild and step target p95, with no trimming and no drop bursts. That applies
only to lite-07 publishers reaching lite-06 players through a relay (0.21 clients during a
rollout); decided 2026-12-04 (maintainer, on [moq-dev/moq#10635](https://github.com/moq-dev/moq/pull/10635)):
✅ accept those rows there and defer them to this quest (rejected: holding #10635 until they pass). Bisect with
the players forced to lite-06 (`watch.setAttribute("versions", "moq-lite-06")` in the harness
page, `--connect-version moq-lite-06` for native):
the default lite-07 players pass on `main`.

Native budgets: target p95 350 (bursty), 150 (mild), 170 (step), 300 (wide); trimmed 110.

Since lite-07 players pass, look for a per-group cost that grows five times with 20 ms groups
on the lite-06 path only: per-group streams or headers, newest-first delivery, the player's
per-group fill and skip verdicts, or the relay's per-group bookkeeping.

1. Dispatch Nightly's `Audio quality` at 20 ms groups (lower `Join::DEFAULT`, trim Nightly to
   that job as `kixel-bisect/*` branches do) with the players forced to lite-06 as above and the
   publishers pinned to lite-07 at every step (`moq-lite-07-wip` before
   [moq-dev/moq#10595](https://github.com/moq-dev/moq/pull/10595), `moq-lite-07` after), since
   the publishers' default switched to lite-07 inside the range. Run it on `3717c893a9` to
   confirm the baseline still passes on today's runner, then bisect `3717c893a9..main` on the
   opus mild row, which no budget widening confounds. Run each step at least twice: single runs
   vary by 100 ms of target p95.
2. Fix the cause in the layer the bisect names, in Rust and JS where it has a counterpart.
3. In the PR, ask the maintainer whether 20 ms groups become a Nightly variant once they pass,
   since nothing else keeps them from regressing again.
