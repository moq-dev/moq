# 0.23.x: additive features, scale, and hardening

## Goal

Semver-additive features, runtime performance, platform support, and operational
hardening queued for the `0.23.x` release line once `0.23.0` cuts, publishes,
and resets `version.json` to `phase = "additive"`.

Changes in this milestone must preserve `0.23.0`'s published public APIs and
frozen wire versions (`just api-diff --deny` passes). Unpublished `-wip` wire
extensions (`moq-lite-08-wip`, `kixel-00-wip`) and non-breaking `rattle`
foundation setup may land here alongside additive Rust, JS, CLI, and media
features.

## Plan

Created ahead of the `0.23.0` breaking cycle (2026-12-28, maintainer) so `0.23`
stays a lean, focused breaking API and wire cut while additive `0.23.x` work
remains cleanly separated from `0.24`'s next-cycle backlog. During
[cycle-cut rollover](/quest/0.24/cycle-cut.md), remove the `## Waiting` and
`## Required` sections below so `0.23.x` unparks as the active additive
milestone.

## Required

- [0.23](/quest/0.23/README.md) - `0.23.0` breaking API and wire changes finish or are deferred before `0.23.x` additive work starts

## Waiting

- Maintainer (action): until `0.23.0` cuts, publishes, and resets `version.json` `phase = "additive"` - holds `0.23.x` additive work while `0.23.0` breaking changes land; remove this waiting item and `## Required` during cycle-cut rollover. Check: `version.json` reads `"minor": "0.23"` and `"phase": "additive"`.
