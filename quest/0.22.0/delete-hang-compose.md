# [S] Delete hang::compose, @moq/hang/compose, and draft-lcurley-moq-compose

## Goal

All unpublished `compose.json` v1 code, JS entrypoint, and draft specification introduced in [moq-dev/moq#12333](https://github.com/moq-dev/moq/pull/12333) are completely removed from `rs/hang`, `js/hang`, and `drafts/`, while keeping `@moq/json`'s `Snapshot.Consumer.info()`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ delete `hang::compose`, `@moq/hang/compose`, `drafts/draft-lcurley-moq-compose.md`, `quest/0.22.x/layers/`, and `quest/0.24/moq-compose/` completely (rejected: reverting code while keeping `layers/` alive; keeping `compose.json` v1 on `main`). `moq-dev/studio` already deleted viewer-side composition on 2026-12-10, zero callers exist in `rs/`, `js/`, or `demo/`, and publishing strict v1 (`deny_unknown_fields` / `z.strictObject`) locks in an unvalidated wire spec.

Steps:
- Delete `rs/hang/src/compose/` and its re-exports, error variants (`hang::Error::UnsupportedCompose`, `hang::Error::UntimedCompose`, and any compose-only numeric error variants), tests, and doc references.
- Delete `js/hang/src/compose/`, `js/hang/api/compose.api.md`, the `./compose` export from `js/hang/package.json`, and `export * as Compose` from `js/hang/src/index.ts` (regenerating `js/hang/api/index.api.md`).
- Delete `drafts/draft-lcurley-moq-compose.md` and remove any references in draft checks/docs/CI.
- Keep `js/json/src/snapshot/consumer.ts` `Snapshot.Consumer.info()` (clean Rust parity, independently useful).
- Verify `just api-diff --deny --changed=origin/release rust js` passes cleanly.

Public API: removes unpublished `hang::compose` and `@moq/hang/compose`. Wire: removes unpublished `draft-lcurley-moq-compose`.
