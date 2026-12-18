# [S] Migrate the 9 JS production files off biome.jsonc's no-double-cast exclusion list

## Goal

Remove all 9 production files from `biome.jsonc`'s `no-double-cast` exclusion list using typed interfaces/narrower types once [PR #12305](https://github.com/moq-dev/moq/pull/12305) lands.

Non-goals: migrating the ~100 legacy test files still on the exclusion list (those burn down opportunistically under the ratchet).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12354](https://github.com/moq-dev/moq/issues/12354)): ✅ migrate only the 9 production files off `biome.jsonc`'s `no-double-cast` exclusion list once [PR #12305](https://github.com/moq-dev/moq/pull/12305) lands, letting the lint ratchet burn down legacy test files opportunistically (rejected: migrating ~100 legacy test files, Close).

The 9 production files excluded in [PR #12305](https://github.com/moq-dev/moq/pull/12305)'s `biome.jsonc`:
- `js/browser/src/libav.ts`
- `js/clock/src/host.ts`
- `js/net/src/connection/liveness.ts`
- `js/net/src/datagram_stream.ts`
- `js/net/src/error.ts`
- `js/net/src/lite/subscriber.ts`
- `js/publish/src/video/capture-worker.ts`
- `js/publish/src/video/processor.ts`
- `js/signals/src/index.ts`

Approach:
- Replace each `as unknown as` double cast in those 9 production files with boundary parsing, narrower structural types, typed ambient declarations, or interface refinements without weakening runtime safety or breaking public TypeScript APIs (verify `MOQ_API_REPORT` stays clean / additive).
- Delete all 9 exclusion lines from `biome.jsonc` in the same PR.
- Verify with `just biome`, `just js check`, `just js test`, and `js/common/no-double-cast.ts` ratchet tests.

Public API: none (internal narrowing/typing only). Wire: none.

## Closes

- [#12354](https://github.com/moq-dev/moq/issues/12354)
