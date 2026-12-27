# 0.23: breaking changes (API and wire)

## Goal

All semver-breaking changes for `0.23`: breaking public API, CLI flag, config
key, environment variable, and binding changes together with wire-changing and
combined API+wire work (`moq-lite-08-wip`, `kixel-00-wip` default promotion +
`@kixel/net` JS + `Service::Datagram`, N:1 anycast MoQ `LISTEN`/`PUBLISH` push,
catalog or container format breaks, cache-aware routing, and in-place MPEG-TS
descriptor updates).

## Plan

Blocked on [0.22.0](/quest/0.22.0/README.md) and
[0.22.x](/quest/0.22.x/README.md) and parked while `version.json`
`phase = "additive"`, so spare agents never start breaking PRs before `0.22`
fixes and additive work settle or while `just api-diff --deny` refuses them.

The maintainer opens this milestone in the PR that sets `version.json`
`phase = "breaking"` (after selected `0.22.0` and `0.22.x` work finishes or
moves to [0.24](/quest/0.24/README.md) / [parked](/quest/parked/README.md)) by
removing the phase item under `## Waiting` and `## Required` below. Keeping `0.22.0` and
`0.22.x` alive until `0.23` publishes leaves `0.22.0` open for `release`
backport ports, velocity/signal-only flakes, and the recurring on-demand
`release/cut.md`, and leaves `0.22.x` open for its recurring audits without re-blocking `0.23`; both still sort ahead of `0.23` in
`comparePaths`.

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ evicted the 12 patch-safe nice-to-haves previously punted from `0.22.x` in `#14540` out to [0.24](/quest/0.24/README.md) so `0.23` stays focused on breaking API and wire changes (keeping `relay-session-failure-and-drain-metrics.md` here only because `0.24/session-failure-kinds-024.md` depends on its `0.23` reader-tolerance ship).

Retire this milestone with `quest rm` once empty after `0.23` publishes.

## Waiting

- Maintainer (action): until `version.json` sets `phase = "breaking"` - holds breaking API and wire quests while `phase = "additive"` enforces `just api-diff --deny`; remove this waiting item alongside `## Required` when opening `phase = "breaking"`

## Required

- [0.22.0](/quest/0.22.0/README.md) - `0.22` bug fixes and release ports finish or are deferred before breaking changes start
- [0.22.x](/quest/0.22.x/README.md) - `0.22` additive changes finish or are deferred before breaking changes start
