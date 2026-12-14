# [S] Delete preview-transcode.ts and encoded preview mode from @moq/publish

## Goal

Remove `js/publish/src/preview-transcode.ts` (the duplicate local `VideoEncoder` + `VideoDecoder` preview loop) and the `"encoded"` preview mode from `@moq/publish`, leaving `"none"` and `"source"` as the preview modes.

Non-goals: tapping `EncodedVideoChunk`s from the published rendition for an encoded preview (superseding the earlier tap plan in `#10236`); changing `@moq/publish`'s TypeScript Opus VAD/tonality gate or custom CEA-608 rendering.

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` feature audit): ✅ delete `preview-transcode.ts` and `"encoded"` preview mode while keeping the TypeScript Opus VAD/tonality gate and custom CEA-608 (rejected: implementing an `EncodedVideoChunk` preview tap; replacing the Opus VAD port; keeping `preview-transcode.ts` as-is). Supersedes the deleted `quest/m4/publish-encoded-preview-tap.md` (`#10236`). Placed in `0.23` because narrowing exported `Mode = "none" | "source" | "encoded"` to `"none" | "source"` (and removing any `"encoded"` element attribute/UI option) is a public API break in `@moq/publish`.

Steps:
- Delete `js/publish/src/preview-transcode.ts` and `js/publish/src/preview-transcode.test.ts`.
- Narrow `Mode` in `js/publish/src/preview.ts` to `"none" | "source"`, drop the `encoder` input on `RendererInput` if unused elsewhere, and remove `"encoded"` mode handling from `js/publish/src/element.ts`, `js/publish/src/ui/`, `demo/web/`, and `doc/lib/js/publish.md`.
- Document the breaking removal in the PR’s `## Impact` section for the 0.23 cut’s `js/publish/MIGRATE.md`.
- Run `just js check` and `bun test` in `js/publish`.

Public API: breaking removal of `"encoded"` from `@moq/publish` preview `Mode` (and `RendererInput.encoder` if unused). Wire: none.

## Closes

- [#10236](https://github.com/moq-dev/moq/issues/10236)
