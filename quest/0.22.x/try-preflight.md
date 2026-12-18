# [XS] Try and promote the broadcast media preflight

## Goal

The maintainer tries `moq ... export preflight`, from
[#12158](https://github.com/moq-dev/moq/pull/12158), on live broadcasts,
confirms its report helps diagnose playback, shares the example from the
[inspection guide](/doc/bin/inspect.md), and removes this quest.

Non-goals: changing the preflight unless the trial finds a bug. File an issue
for any bug found.

## Plan

Imported 2026-12-17 from [#12160](https://github.com/moq-dev/moq/issues/12160).
Run `moq --connect <relay> --broadcast <name> export preflight --window 10s`
against a publisher that sends stats and one that does not. Both reports
show bitrate, cadence, sync points and A/V skew, the second reports publisher
health as unknown, and a broadcast that stays live ends the check with
`not_observed` for unannounce.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): run the preflight above against a live publisher with stats and one without, confirm both reports read as described, share the example from the inspection guide, then delete this quest.

## Closes

- [#12160](https://github.com/moq-dev/moq/issues/12160)
