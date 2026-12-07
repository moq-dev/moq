# 0.23.0: breaking API changes

## Goal

Semver-breaking public API, CLI flag, config key, environment variable, and
binding changes for `0.23.0` that make no wire changes (for example, switching
bindings to `rust2`'s exporter and generated `c/` bindings, aligning gateway
`Import`/`Export` APIs, removing error-variant matches, splitting `moq-tokio`
binary scaffolding, `embedder-slots` CID generator and external sockets, and
non-wire `kixel-net` API seams).

## Plan

Stays parked while `version.json` `phase = "additive"` so spare agents never
start breaking PRs while `just api-diff --deny` refuses them. The maintainer
opens this milestone in the PR that sets `version.json` `phase = "api"` by
removing `## Parked` below.

API-only breaks may ship in an optional mid-cycle `0.23.0` cut (which then
advances the subsequent wire cut to `0.24.0`) or together with `0.23.0-wire`
at the cycle cut. Retire this milestone with `quest rm` once empty after its
cut ships.

## Parked

- until `version.json` `phase = "api"` opens - holds breaking API quests while `phase = "additive"` enforces `just api-diff --deny`; remove this heading when opening the `api` phase
