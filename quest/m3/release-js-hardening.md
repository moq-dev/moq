# [M] Preflight exact npm versions and smoke-test candidate npm tarballs before publishing

## Goal

`release-js.yml` and `js/common/release.ts` fail fast before publishing any package if any exact `<name>@<version>` already exists on npm (or if the registry lookup fails), and pack and install all candidate `@moq/*` tarballs into a clean isolated consumer during dry runs to verify exports, `NodeNext` `.d.ts` resolution, bundling, and hosted assets before publish.

Non-goals: changing published `@moq/*` package APIs or slowing dry runs past `release-checks-fast.md`'s target.

## Plan

Combines [moq-dev/moq#10249](https://github.com/moq-dev/moq/issues/10249) and [moq-dev/moq#10248](https://github.com/moq-dev/moq/issues/10248), both hardening `js/common/release.ts` and `.github/workflows/release-js.yml`.

Steps:
- **Whole-release exact version preflight (`#10249`):**
  - Replace `npmHasVersion`'s `npm view <name> version` (which checks only the `latest` tag, swallows lookup errors as unpublished, and skips dry runs) with exact `<name>@<version>` registry checks across all packages before wave 1 publishes.
  - Fail closed on registry/network errors instead of treating them as unpublished, distinguish an idempotent retry of identical artifacts from an occupied version with different contents, and keep `main` dry runs usable when versions already exist on npm.
- **Candidate tarball clean-consumer smoke (`#10248`):**
  - Pack all candidate tarballs once in `release-js.yml`'s dry run, install them together into a temp directory outside the workspace (overriding sibling `@moq/*` deps with the candidate tarballs), and verify `NodeNext` TypeScript compilation, bundler resolution, and hosted worklet/wasm assets (`js/watch/src/assets.ts`).
- Add unit tests for `js/common/release.ts` preflight logic and verify the dry-run workflow end to end.

Public API: none. Wire: none.

## Related

- [Every release candidate runs moq's release checks](/quest/m0/release-checks.md) - runs `Release JS` dry run on every candidate

## Closes

- [#10249](https://github.com/moq-dev/moq/issues/10249)
- [#10248](https://github.com/moq-dev/moq/issues/10248)
