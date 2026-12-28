# [S] Clean up 0.22.x JS additive shims in @moq/net and @moq/hang

## Goal

Remove every `0.22.x` additive optional shim and naming quirk left in `@moq/net` and `@moq/hang/catalog`: make `Origin.Reader.routes`, `Origin.RouteInfo.incarnation`, `Connection.Session.consumeBroadcast`, and `Catalog.Skipped.thumbnail` required, deduplicate `Connection.Dials`, align `Announce.Options.exact` with Rust (`origin::View` / listing options), and normalize `OpusConfig` casing in `@moq/hang/catalog`.

Non-goals: `@moq/watch`, `@moq/publish`, and `@moq/room` shims (consolidated into [js-app-api-redesign](/quest/0.23/js-app-api-redesign.md)).

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ keep `Origin.Reader.routes` ([moq-dev/moq#12284](https://github.com/moq-dev/moq/pull/12284)) and `Catalog.Skipped.thumbnail` ([moq-dev/moq#11875](https://github.com/moq-dev/moq/pull/11875)) additive in `0.22.x` and clean up their optional shims in `0.23`.

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ move the `@moq/watch` shims into [js-app-api-redesign](/quest/0.23/js-app-api-redesign.md) and expand this lower-level sweep to cover the additional `0.22.x` shims caught in the API diff (`Origin.RouteInfo.incarnation?`, `Connection.Session.consumeBroadcast?`, duplicate `Connection.Dials`, `Announce.Options.exact`, and `OpusConfig` casing).

Steps:

- **`@moq/net` (`js/net/src/`)**:
  - `origin.ts`: make `Origin.Reader.routes` required (remove `?`) and make `Origin.RouteInfo.incarnation` required (matching Rust).
  - `connection/`: make `Connection.Session.consumeBroadcast` required (remove `?`) and remove the duplicate `Connection.Dials` type export.
  - `announce.ts` / `origin.ts`: align `Announce.Options.exact` with Rust's `origin` listing options.
- **`@moq/hang/catalog` (`js/hang/src/catalog/`)**:
  - `root.ts`: make `Skipped.thumbnail: Record<string, number>` required (matching `rs/hang/src/catalog/skipped.rs`).
  - Normalize `OpusConfig` casing/export naming to match the rest of `@moq/hang/catalog`.
- Regenerate `js/{net,hang}/api/*.api.md` via `just js fix`, update callers/tests, mark the PR title with `!`, and list every breaking change under `## Impact` for `MIGRATE.md`. Run `just check`.

Public API: breaking in `@moq/net` and `@moq/hang/catalog`. Wire: none.

## Related

- [Redesign @moq/watch, @moq/publish, and @moq/room app APIs](/quest/0.23/js-app-api-redesign.md) - sweeps `@moq/watch`, `@moq/publish`, and `@moq/room` `0.22.x` shims
