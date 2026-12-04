# [XS] Nest the transcript entity word range under words

## Goal

A hang transcript entity names its word range as `words: {start, end}` instead of `start_word`/`end_word` before the transcript format ships, matching hang's JSON conventions.

## Plan

Decided 2026-12-03 (maintainer, 0.22 API review https://github.com/moq-dev/moq/pull/10380, decision 8): ✅ replace `start_word`/`end_word` with a nested `words: {start, end}` (rejected: renaming to `startWord`/`endWord`, the review's recommendation; keeping snake case). Keep the refusal rule (`0 <= start < end <= words.length`, final revisions only), and say in the draft's MUST that `words.start`/`words.end` are word indices, since every other `start`/`end` in the schema is in seconds.

Update `js/hang/src/catalog/text.ts` and `text.test.ts`, `js/hang/api/catalog.api.md`, and `drafts/draft-lcurley-moq-hang.md` (the example and the MUST). Rust has no entity struct today (`rs/hang/src/catalog/text/format.rs` names only the format); if one lands first, mirror it. The Deepgram producer plan ([stt-features](/quest/m3/transcribe/stt-features.md)) already emits the nested form.

Public API: breaking for the unreleased transcript schema in `@moq/hang` and the hang draft. Sync: JS and the draft; Rust only if it has gained a mirror.
