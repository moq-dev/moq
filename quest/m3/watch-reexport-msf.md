# [XS] Watch re-exports @moq/msf as Msf

## Goal

`@moq/watch` re-exports `@moq/msf` as the `Msf` namespace from its package root,
beside `Clock`, `Hang`, `Net`, and `Signals`, so a consumer calling `toHang` can
name its argument type (`Msf.Catalog`) without its own version-matched
`@moq/msf` dependency.

## Plan

Decided (maintainer, 2026-12-01, [moq-dev/moq#10133](https://github.com/moq-dev/moq/pull/10133#issuecomment-7328564374)):
widen the public API with this re-export. Additive, so it ships in a patch.

- Add `export * as Msf from "@moq/msf";` to `js/watch/src/index.ts`, in
  alphabetical order with the other re-exports, with the same one-line TSDoc
  form they use. `@moq/msf` is already a runtime dependency of `@moq/watch`, so
  `package.json` does not change.
- Regenerate `js/watch/api/index.api.md` (the API report) in the same PR.
- Extend `js/watch/test-dts/to-hang.ts` (added with `toHang`) to type a catalog
  as `Msf.Catalog` imported from `@moq/watch` and pass it to `toHang`, so the
  declaration emit keeps the namespace public.
- No doc-site change: `doc/.vitepress/api/dedupe.ts` already folds any
  `export * as X from "@moq/x"` copy into the owning package.

## Required

- [Watch exports toHang](/quest/m3/watch-export-to-hang.md) - the re-export exists to name `toHang`'s argument, and the dts test extends its `test-dts/to-hang.ts`

## Related

- [Text jitter keeps zero](/quest/m3/watch-text-jitter-zero.md) - the other follow-up from the same `toHang` review
