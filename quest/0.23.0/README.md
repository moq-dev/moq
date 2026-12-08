# 0.23.0: breaking API changes

## Goal

Semver-breaking public API, CLI flag, config key, environment variable, and
binding changes for `0.23.0` that make no wire changes (for example, switching
bindings to `rust2`'s exporter and generated `c/` bindings, aligning gateway
`Import`/`Export` APIs, removing error-variant matches, splitting `moq-tokio`
binary scaffolding, `embedder-slots` CID generator and external sockets, and
non-wire `kixel-net` API seams).

## Plan

Blocked on [0.22.x](/quest/0.22.x/README.md) and
[0.22.x-later](/quest/0.22.x-later/README.md) and parked while `version.json`
`phase = "additive"`, so spare agents never start breaking PRs before additive
work settles or while `just api-diff --deny` refuses them. The maintainer opens
this milestone in the PR that sets `version.json` `phase = "api"` (after
selected `0.22.x` and `0.22.x-later` work finishes or is deferred) by removing
both `## Parked` and `## Required` below. Keeping `0.22.x` and `0.22.x-later`
alive until the next minor ships leaves `0.22.x` open for `release` backport
ports and the recurring on-demand `release/cut.md`, and leaves `0.22.x-later`
open for `cut-gate/` and signal-only flakes without re-blocking `0.23.0`; both
still sort ahead of `0.23.0` in `comparePaths`.

API-only breaks may ship in an optional mid-cycle `0.23.0` cut or together with
`0.23.0-wire` at the cycle cut; see
[release-and-audits](/quest/0.22.x/resplit-milestones/release-and-audits.md)
(and `/quest/0.24.0/cycle-cut.md` once created) for the exact version rollover
and wire-milestone rename rules. Retire this milestone with `quest rm` once
empty after its cut ships.

## Parked

- until `version.json` `phase = "api"` opens - holds breaking API quests while `phase = "additive"` enforces `just api-diff --deny`; remove this heading when opening the `api` phase

## Required

- [0.22.x](/quest/0.22.x/README.md) - Wave 1 additive work finishes or is deferred before breaking API changes start
- [0.22.x-later](/quest/0.22.x-later/README.md) - Wave 2 additive work finishes or is deferred before breaking API changes start
