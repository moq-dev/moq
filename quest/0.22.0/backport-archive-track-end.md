# [S] Backport archive replay clean track end onto release

## Goal

Port [moq-dev/moq#12989](https://github.com/moq-dev/moq/pull/12989)'s fix onto the `release` branch so a completed recording's unfinished tracks end cleanly just past their newest stored group rather than dropping readers with `Error::Dropped`, shipping in the next release. If an additive cut from `main` lands first and already brings `#12989` onto `release`, retire this quest with a deletion-only PR on `main`.

Non-goals: porting unrelated `main` `moq-archive` changes onto `release`, or changing any public API or stored archive format.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#12990](https://github.com/moq-dev/moq/issues/12990)):
- ✅ Backport [moq-dev/moq#12989](https://github.com/moq-dev/moq/pull/12989)'s completed-archive unfinished-track clean-end fix onto `release` once `#12989` merges to `main`, adapting for the ~520-line divergence in `rs/moq-archive` between `release` and `main` (not a clean cherry-pick). If an additive cut ([on-demand cut](/quest/0.22.0/release/cut.md)) lands first carrying `#12989`, retire this quest on `main` without opening a backport PR.

Guidance:

1. **Check if `release` already has the fix**:
   - Once `#12989` merges to `main`, verify whether its merge commit is already an ancestor of `origin/release` (e.g., via an additive cut). If so, skip the backport and open a deletion-only PR on `main` removing this quest.
2. **Pre-queue check**:
   - Per [Releases](/RELEASE.md#releases), confirm `main`'s `quest/0/` holds no quest before queueing the backport PR into `release`.
3. **Port onto `release`**:
   - Open a PR targeting `release` (keeping the published API unchanged).
   - Adapt `#12989`'s changes in `rs/moq-archive/src/consumer/track.rs` (`Live::producer` as `track::Producer` instead of `Option<track::Producer>`, and `Live::end` at `rs/moq-archive/src/consumer/track.rs:354` on `release` vs `:420` on `main`, finishing at `Position::new(next, 0)` when `end` is `None`), plus the matching doc comment update in `rs/moq-archive/src/consumer/mod.rs` and regression tests in `rs/moq-archive/src/consumer/tests.rs`.
   - Run the release backport checks required by [Releases](/RELEASE.md#releases) (`just gate` and `just api-diff --deny` once `release` carries them, or `release`'s existing `Check` and `Release gate` checks) before pushing.
4. **Retire on `main`**:
   - Once the backport PR merges into `release`, delete this quest in a deletion-only PR into `main` linking the merged backport PR.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [fix(archive): end a completed recording's unfinished tracks cleanly](https://github.com/moq-dev/moq/pull/12989) merges to `main` (check with `gh pr view 12989 -R moq-dev/moq --json state`)

## Related

- [Cut an on-demand patch release](/quest/0.22.0/release/cut.md) - if an additive cut carries `#12989` onto `release` first, this port quest retires

## Closes

- [#12990](https://github.com/moq-dev/moq/issues/12990)
