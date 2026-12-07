# 0.23.0-wire: breaking wire changes

## Goal

Wire-changing and combined API+wire work for `0.23.0`, including `kixel-net`
(`kixel-01-wip` and `moq-lite-08-wip`), unbounded-group wire changes, and
session handover.

## Plan

Stays parked until `0.23.0` API breaks settle and the maintainer opens the short
wire phase by setting `version.json` `phase = "wire"` and removing `## Parked`
below. Keeping wire changes in their own milestone after `0.23.0` lets `main`
stay cuttable throughout `additive` and `api` and keeps the wire window short.

Retire this milestone with `quest rm` once empty after the wire cut publishes.

## Parked

- until `version.json` `phase = "wire"` opens - holds wire-changing quests until the maintainer opens the short wire phase; remove this heading when setting `phase = "wire"`
