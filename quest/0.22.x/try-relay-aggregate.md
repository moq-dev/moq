# [XS] Try and promote relay aggregate metrics

## Goal

The maintainer verifies on a live relay and promotes the aggregate metrics mode introduced in [the relay change](https://github.com/moq-dev/moq/pull/11832).

## Plan

Decided 2026-12-14 (afk, /quest-afk): try the opt-in mode on a relay with live traffic before promoting it.

## Waiting

- Maintainer (action): Run a relay with an internal listener and an untouched `[stats]` section (aggregate is now the default there). Verify media counters increase on `/metrics` without a local `.stats` broadcast, then remove this quest.
