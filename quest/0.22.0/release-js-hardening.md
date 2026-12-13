# [M] Preflight exact npm versions and smoke-test candidate npm tarballs before publishing

## Goal

`release-js.yml` and `js/common/release.ts` record the set of `@moq/*` packages selected for a cut (stable across retries), run a whole-release exact `<name>@<version>` preflight over that selected publish set before wave 1 (skipping unchanged non-selected sibling dependents even when their locally rebuilt manifest reflects a bumped workspace dependency from `js/common/package.ts`, skipping selected packages whose published npm artifacts are verified identical on retry, publishing missing versions, and failing closed on artifact conflicts or registry lookup errors), and pack and install all candidate `@moq/*` tarballs into a clean isolated consumer during dry runs to verify exports, `NodeNext` `.d.ts` resolution, bundling, and hosted assets before publish.

Non-goals: changing published `@moq/*` package APIs or slowing dry runs past `release-checks-fast.md`'s target.

## Plan

Combines [moq-dev/moq#10249](https://github.com/moq-dev/moq/issues/10249) and [moq-dev/moq#10248](https://github.com/moq-dev/moq/issues/10248), both hardening `js/common/release.ts` and `.github/workflows/release-js.yml`.

Steps:
- **Whole-release exact version preflight (`#10249`):**
  - Replace `npmHasVersion`'s `npm view <name> version` (which checks only the `latest` tag, swallows lookup errors as unpublished, and skips dry runs) with exact `<name>@<version>` registry checks before wave 1 publishes.
  - Determine and record which packages the cut intends to publish (keeping that publish set stable across retries), rather than comparing locally rebuilt tarballs for every unchanged workspace package: an additive patch (for example, bumping only `@moq/clock`) changes a rebuilt `@moq/net` tarball because `js/common/package.ts:93` writes the current workspace dependency version into the packaged manifest even when `@moq/net`'s own version did not change.
  - Skip non-selected unchanged packages, and for every package in the cut's publish set: publish missing versions, skip already-published versions only when their published npm artifacts match the candidate (for idempotent retries after a partial publish), and fail fast before wave 1 on any artifact conflict or registry/network lookup error. Keep `main` dry runs usable when unchanged versions already exist on npm.
- **Candidate tarball clean-consumer smoke (`#10248`):**
  - Pack all candidate tarballs once in `release-js.yml`'s dry run, install them together into a temp directory outside the workspace (overriding sibling `@moq/*` deps with the candidate tarballs), and verify `NodeNext` TypeScript compilation, bundler resolution, and hosted worklet/wasm assets (`js/watch/src/assets.ts`).
- Add unit tests for `js/common/release.ts` preflight logic and verify the dry-run workflow end to end.

Public API: none. Wire: none.

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - runs `Release JS` dry run on every candidate

## Closes

- [#10249](https://github.com/moq-dev/moq/issues/10249)
- [#10248](https://github.com/moq-dev/moq/issues/10248)
