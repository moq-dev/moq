# [S] Render both sides of the JS API diff through declare() and fail on empty bundling

## Goal

`just api-diff js` never flags compatible TypeScript union additions as false breaks and fails loudly when `bundleDeclarations` emits no `.d.ts` for a rewritten private dependency, on both `main` and `release`, so `just api-diff --deny` stays trustworthy without silently hiding unresolved types. Non-goals: changing public JS APIs or Rust/FFI diff rules.

## Plan

Follow-up from [moq-dev/moq#10920](https://github.com/moq-dev/moq/pull/10920) and draft [moq-dev/moq#10924](https://github.com/moq-dev/moq/pull/10924).

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10921](https://github.com/moq-dev/moq/issues/10921)): ✅ render both sides alike through `declare()` and stop sorting unions (rejected: keeping `#10924`'s literal-discriminator sort with its two known gaps for untagged object unions and re-exported named types; keeping `#10914`'s plain text sort and fixing only silent empty bundling).

- In `sh/api-diff`, render the PR side through the same `declare()` path the baseline uses instead of reading committed `dist` reports, and remove union-member sorting from `js/common/api.ts`, so TypeScript emits identical union ordering on both sides without sort-key edge cases.
- In `js/common/bundled.ts`, make `bundleDeclarations` verify that every rewritten import's `.d.ts` exists under `dist/bundled/` and throw when tsc emitted nothing (as `declare()` already does for its own output).
- Add regression tests in `js/common/api.test.ts` covering both union additions and empty-bundling failure, land on `main` first (superseding or updating draft `#10924`), and port to `release` so the backport queue uses the same rule.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10914](https://github.com/moq-dev/moq/pull/10914) lands `js/common/bundled.ts` on `main`. Check: PR #10914 is merged.

## Closes

- [#10921](https://github.com/moq-dev/moq/issues/10921)
