# [M] Fix moq-net rs sweep lost wakeups and history_after_live failures

## Goal

Restore green `just rs sweep` on `main` by fixing the lost wakeups in `rs/moq-net/src/lite/publisher/tests.rs` (`a_producer_decode_error_stays_on_its_request`, `a_request_ends_when_the_requester_leaves`) and any remaining adversarial-schedule history failures in `rs/moq-net/tests/integration/history_after_live.rs` (`a_wider_reader_beside_an_empty_bounded_one_gets_the_track`, `lite06_warm_lite06`, `lite07_cold_draft22`) across all 7 recorded seeds from `#14712`, with zero loosened assertions.

Non-goals: disabling `KIO_SIM_PROBE=1`, relaxing timeouts or assertions, excluding tests from `sh/rs/sweep.py`, or leaving Weekly release `rs sweep` red until legacy `lite::publisher` is deleted in `0.23/moq-net-redesign/cutover-rs.md`.

## Plan

Decided 2026-12-28 (maintainer, `/quest-import` triage of `#14712`): ✅ fix `rs sweep` in `quest/0.22.0/` to keep Weekly release `rs sweep` green on `main` (rejected: leaving legacy `lite::publisher::tests` red until [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md); placing `#14712` in `quest/0/`).

### Milestone placement exception (`0.22.0` rather than `0`)

`rs sweep` runs in `.github/workflows/suite-tests.yml` `weekly-release` and is listed as a release-gate member in [release-checks.md](/quest/0.24/release-checks.md#L31). However, `#14712` was discovered by a local `just rs sweep` run on `a59d15205d` while landing `#14339` (not by a Nightly batch or release-check alert), and the maintainer explicitly placed it in `quest/0.22.0/` rather than `quest/0/` so it runs immediately after `quest/0/` ahead of `0.22.x`/`0.23` without hard-blocking emergency `release` patch/backport cuts while the 7 pre-existing seeds (some potentially already resolved by `#14687`/`#14696`/`#14698`/`#14699`, and 4 in legacy `lite::publisher::tests` / `ScriptedSession`) are replayed and fixed. Weekly release still validates `rs sweep` on release candidate SHAs per `.github/workflows/weekly-release.yml` and [RELEASE.md](/RELEASE.md); promote this quest to `quest/0/` per [quest/README.md](/quest/README.md) if a release check or Weekly release alert fails on it.

### Recorded seeds from `#14712` (originally captured on `a59d15205d`)

- **Lost wakeups** (`--lib`, both `random` and `pct`):
  - `lite::publisher::tests::a_producer_decode_error_stays_on_its_request`: `random` seed `3287154720034551550`, `pct` seed `610893160486351797`
  - `lite::publisher::tests::a_request_ends_when_the_requester_leaves`: `random` seed `5266316741887698368`, `pct` seed `10097409806335640032`
- **Wrong or missing history** (`--test integration`, which survive [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)):
  - `history_after_live::a_wider_reader_beside_an_empty_bounded_one_gets_the_track`: `random` seed `13198215316899303318` (got 1 group from 3, expected 4 from 0)
  - `history_after_live::history_after_a_finished_live_edge_read_gets_every_group::lite06_warm_lite06`: `random` seed `17329152132157624232` (got 1 group from 199, expected 200 from 0)
  - `history_after_live::history_after_a_finished_live_edge_read_gets_every_group::lite07_cold_draft22`: `pct` seed `7285184516892304088` (`probe.answered()` returned `None` at `rs/moq-net/tests/integration/history_after_live.rs:144`)

### Steps

1. **Replay all 7 seeds on current `main` first**: commits `#14687` (`e8da9b5ef4`), `#14696` (`35a910bc9a`), `#14698` (`bc469a8471`), and `#14699` (`1c972f1d1f`) landed since `a59d15205d` and may have already resolved part of `history_after_live`. Record which seeds still reproduce on `HEAD`.
2. **Fix lost wakeups in `rs/moq-net/src/lite/publisher/tests.rs:592-692, 697-745, 1975-2010, 2098-2126`**: trace `RequestServe`, `Control`, and `ScriptedSession` wakeup registration around `drive()` (`:592-596`) and `control.poll(waiter)` (`:2108, 2118`) under `KIO_SIM_PROBE=1` and fix the dropped/missed wakeup at its root cause (whether in production code or `ScriptedSession`).
3. **Fix remaining `history_after_live` schedule failures (`rs/moq-net/tests/integration/history_after_live.rs:141-149, 210, 212, 258-290`)**: trace `probe()` and each failing test under its reproducing seed; fix the underlying state/wakeup/history bug in `rs/moq-net` (mirroring in `js/net` per `AGENTS.md` if shared track/copy logic changes) without loosening assertions.
4. **Verify full sweep**: confirm all 7 seeds pass and `just rs sweep` passes on `moq-net`.

### Verification

- Replay each of the 7 seeds with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=<schedule> KIO_SIM_SEED=<seed> just rs test -p moq-net --lib --test integration -E 'test(=<name>)'`.
- Run `just rs sweep` (covering `moq-net`), `just js fast net` (if `js/net` changes), and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14712](https://github.com/moq-dev/moq/issues/14712)

## Related

- [Fix latest reader getting older group past a draft-22 to lite-06 relay](/quest/0.22.0/fix-draft22-lite06-latest.md) - overlaps `history_after_live.rs` (open PR `#14692`)
