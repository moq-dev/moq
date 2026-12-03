# [S] TS congested path's audio joins inside the 3 s limit

## Goal

`TS congested path` (`just test ts --headroom --rate 7000000 --duration 120`) passes every scheduled run: each audio PID starts within the 3.0 s join limit of its source, as video already does.

## Plan

Imported 2026-12-03 (maintainer, `/quest-import`) as a child of `test-flakes-5`, from [moq-dev/moq#10469](https://github.com/moq-dev/moq/issues/10469). All four audio PIDs started 3.008 to 3.024 s after their source in TS [47078665036](https://github.com/moq-dev/moq/actions/runs/47078665036) (`6f42b0c209`), repeating 11-27's [46044376056](https://github.com/moq-dev/moq/actions/runs/46044376056) after [moq-dev/moq#9621](https://github.com/moq-dev/moq/pull/9621) (a live-start export joins at the live edge).

Find why audio joins about 1.5 s later than video under congestion, e.g. from the run's logs or a local run with the same rate on a bufferbloated link. Fix that join. Raising the 3.0 s limit is not a fix (per the epic's rules). If the limit itself is wrong for this lane, bring the case to the maintainer instead.

Public API: none. Wire: none.

## Closes

- [#10469](https://github.com/moq-dev/moq/issues/10469)
