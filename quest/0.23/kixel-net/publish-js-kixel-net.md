# [S] Publish @kixel/net to npm

## Goal

Configure `js/kixel-net` (`@kixel/net`, landed in [moq-dev/moq#15010](https://github.com/moq-dev/moq/pull/15010)) as a published npm package under the `@kixel` scope with a `release` script, committed API report (`js/kixel-net/api/index.api.md`), `doc/lib/js/index.md` entry, and `version.json` npm versioning setup so browser apps can install `@kixel/net` and `@moq/net` can depend on it in [js-moq-over-kixel.md](/quest/0.23/kixel-net/js-moq-over-kixel.md) and [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md).

Non-goals: replacing `js/kixel-net`'s hand-written TypeScript internals with Rattle (`snek js`) in `0.23` (deferred to [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) in `0.24`, keeping the `@kixel/net` package boundary stable), or publishing under `@moq/`.

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan` 24h repository audit of [#15017](https://github.com/moq-dev/moq/issues/15017)): ✅ publish `@kixel/net` under the `@kixel` npm scope in `0.23` (gated on a `Maintainer (action)` wait for scope claim and trusted publisher setup) and gate [js-moq-over-kixel.md](/quest/0.23/kixel-net/js-moq-over-kixel.md) and [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md) on it, while noting that `0.24`'s [rattle-kixel-push](/quest/0.24/rattle-kixel-push/README.md) will replace its hand-written TypeScript internals behind the same package boundary (rejected: renaming to `@moq/kixel-net`; keeping `js/kixel-net` workspace-internal until `0.24`; dropping `#15017`).

Once the `@kixel` npm scope and trusted publisher are provisioned:

1. **Release wiring and version configuration:**
   - Set the initial version in `js/kixel-net/package.json` (matching `rs/kixel-net`'s independent `0.x` versioning) and add `"release": "bun ../common/release.ts"` to `js/kixel-net/package.json` `scripts`.
   - Add `"@kixel/net"` to `version.json`'s `"exemptions.npm"` list (mirroring `"kixel-net"` in `"exemptions.rust"`) if it versions independently of the `0.23` `@moq/*` lockstep group, and verify `sh/release/` / `.github/workflows/release-js.yml` pick up `js/kixel-net` cleanly (including `--access public` for a scoped npm package).
2. **API report and docs:**
   - Run `just fix` (or the JS API report task) to generate and commit `js/kixel-net/api/index.api.md` and wire `js/kixel-net` into `sh/dispatch.d/js.sh` / `just api-diff js` if not already covered.
   - List `@kixel/net` in `doc/lib/js/index.md` and verify `js/kixel-net/README.md` accurately describes installation and scope.
3. **Verify:**
   - Run `DRY_RUN=true just js release` (or the `js/kixel-net` release script dry-run), `just js check`, `just js test`, `just api-diff js`, and `just ci`.

Public API: publishes `@kixel/net` (already landed in `#15010`) with a tracked API report. Wire: none.

## Waiting

- Maintainer (action): claim the `@kixel` npm scope, publish a placeholder `@kixel/net` package, and configure GitHub Actions trusted publishing matching the `@moq/*` packages (agents have no npm scope or trusted-publisher rights). Verify with `npm view @kixel/net version` returning a published version.

## Closes

- [#15017](https://github.com/moq-dev/moq/issues/15017)

## Related

- [Wire @moq/net Service::Moq onto @kixel/net over kixel-00-wip](/quest/0.23/kixel-net/js-moq-over-kixel.md) - depends on published `@kixel/net` so `@moq/net` can declare a real dependency on it
- [Push and listen from browsers over kixel-00-wip](/quest/0.23/kixel-net/js-kixel-push.md) - browser push service layered over `@kixel/net` and `@moq/net`
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - replaces `@kixel/net`'s hand-written TypeScript link internals with proven Rattle in `0.24`
