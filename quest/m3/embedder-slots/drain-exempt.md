# [S] Exempt internal cluster peer listeners from the external drain cutoff

## Goal

A `moq-relay` embedder running blue/green slots can exempt its internal `cluster.listen` peer listener (and dialed cluster links) from the short external native-MoQ drain deadline so cross-slot internal links stay alive until long-lived gateway sessions finish and final shutdown runs.

Non-goals: reversing the terminal drain contract or changing standalone `handoff.socket` behavior.

## Plan

Tracked in [moq-dev/moq#10291](https://github.com/moq-dev/moq/issues/10291) under the [embedder-slots](/quest/m3/embedder-slots/README.md) epic.

Today `Relay::load_inner` (`rs/moq-relay/src/relay.rs`) wires one `shutdown::Observer` (with a single `Window { started, deadline }` and `admission` in `rs/moq-relay/src/shutdown.rs`) into every listener, including `peers` (`cluster.listen`) and dialed cluster links, so cutting external native-MoQ stragglers at a short deadline also cuts the cross-slot internal peer link.

Steps:
- Add an additive embedder mechanism (separate internal shutdown/drain observer or explicit drain-exemption option on `cluster.listen` / cluster peer links) so external drain deadlines close only external listeners while internal peer links stay open until final shutdown.
- Verify no public `moq-relay` CLI/config break, and add a paused-clock integration test confirming external connections cut at the drain deadline while internal cluster peer sessions remain active until final shutdown.

Public API: additive embedder option/handle in `moq-relay`. Wire: none.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to pick the embedder API shape (separate internal shutdown/drain observer vs serde-skipped `Config` option on `cluster.listen`/peer links aligned with `Relay::load(config)`) before implementation starts (verify: chosen API shape is recorded in Plan and this wait is deleted).

## Closes

- [#10291](https://github.com/moq-dev/moq/issues/10291)
