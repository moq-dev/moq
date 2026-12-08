# 0.23.0-wire: breaking wire changes

## Goal

Wire-changing and combined API+wire work for `0.23.0`, including `kixel-net`
(`kixel-01-wip` and `moq-lite-08-wip`), unbounded-group wire changes, and
session handover.

## Plan

Blocked on [0.23.0](/quest/0.23.0/README.md) and parked until the maintainer
opens the short wire phase by setting `version.json` `phase = "wire"` (after
selected `0.23.0` work finishes or is deferred) and removing `## Parked` below
(dropping `## Required` too if deferred `0.23.0` work remains, or retiring an
empty `0.23.0` with `quest rm`, which drops `Required` links to it). Keeping
wire changes in their own milestone after `0.23.0` lets `main` stay cuttable
throughout `additive` and `api` and keeps the wire window short.

Retire this milestone with `quest rm` once empty after the wire cut publishes.

## Parked

- until `version.json` `phase = "wire"` opens - holds wire-changing quests until the maintainer opens the short wire phase; remove this heading when setting `phase = "wire"`

## Required

- [0.23.0](/quest/0.23.0/README.md) - breaking API changes finish or are deferred before breaking wire changes start
