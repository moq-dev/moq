# 0.23.0-wire: breaking wire changes

## Goal

Wire-changing and combined API+wire work for `0.23.0`, including `kixel-net`
(`kixel-01-wip` and `moq-lite-08-wip`), unbounded-group wire changes, and
session handover.

## Plan

Blocked on [0.23.0](/quest/0.23.0/README.md) (and transitively `0.22.x` and
`0.22.x-later`) and parked until the maintainer opens the short wire phase by
setting `version.json` `phase = "wire"`, retiring or deferring remaining
`0.23.0` quests (dropping any on-demand `0.23.0/release/cut.md`, since the wire
phase ends with `/quest/0.24.0/cycle-cut.md`), retiring empty `0.23.0` with
`quest rm`, and removing `## Parked` below. Keeping wire changes in their own
milestone after `0.23.0` lets `main` stay cuttable throughout `additive` and
`api` and keeps the wire window short.

Retire this milestone with `quest rm` once empty after the wire cut publishes.

## Parked

- until `version.json` `phase = "wire"` opens - holds wire-changing quests until the maintainer opens the short wire phase; remove this heading when setting `phase = "wire"`

## Required

- [0.23.0](/quest/0.23.0/README.md) - breaking API changes finish or are deferred before breaking wire changes start
