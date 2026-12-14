# [S] Port Windows just-action fix to release and reship failed binary/FFI releases

## Goal

`release` carries [moq-dev/moq#11514](https://github.com/moq-dev/moq/pull/11514) (`taiki-e/install-action` `v2.91.1` in `.github/actions/just/action.yml`) so Windows release builds no longer fail with `unzip: command not found`, replacement patch releases of `libmoq`, `moq-relay`, `moq-cli`, and `moq-ffi` publish complete Windows and FFI channel artifacts, and this quest is deleted on `main` once shipped.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11631](https://github.com/moq-dev/moq/issues/11631), [moq-dev/moq#11632](https://github.com/moq-dev/moq/issues/11632), [moq-dev/moq#11633](https://github.com/moq-dev/moq/issues/11633), and [moq-dev/moq#11635](https://github.com/moq-dev/moq/issues/11635)):
- ✅ Backport `#11514` to `release` and ship replacement patch releases for `libmoq`, `moq-relay`, `moq-cli`, and `moq-ffi` so every channel has Windows artifacts (rejected: backport only without re-shipping failed tags; waiting for the next cut from `main`).

Context:

- Culprit: [moq-dev/moq#11379](https://github.com/moq-dev/moq/pull/11379) pinned `taiki-e/install-action` `v2.90.8`, which requires `unzip` on Windows hosted runners (`unzip: command not found`). `main` fixed it in [moq-dev/moq#11514](https://github.com/moq-dev/moq/pull/11514) (`5bc2ac0026`), but `release` still carries `v2.90.8`, failing `libmoq-v0.22.4` (run `49202632817`), `moq-relay-v0.22.3` (run `49203149759`), `moq-cli-v0.22.4` (run `49203861068`), and `moq-ffi-v0.22.4` (run `49204085235`, where only Swift published and Dart/Go/Kotlin/C++ Windows artifacts failed).

Guidance:

1. Cherry-pick `5bc2ac0026` (`.github/actions/just/action.yml`) onto `release` in a PR targeting `release`, run `just gate` and `just api-diff --deny` locally, and land through `release`'s merge queue.
2. Because a tag's code cannot change and a `.github/`-only backport does not trigger `release-plz` crate bumps on its own, ship the next patch releases of `libmoq`, `moq-relay`, `moq-cli`, and `moq-ffi` from `release` (per [RELEASE.md](/RELEASE.md)) and verify every binary zip and FFI package publishes cleanly across platforms.
3. Once the backport and replacement releases succeed, delete this quest in a deletion-only PR into `main`.

Public API: none. Wire: none.

## Closes

- [#11631](https://github.com/moq-dev/moq/issues/11631)
- [#11632](https://github.com/moq-dev/moq/issues/11632)
- [#11633](https://github.com/moq-dev/moq/issues/11633)
- [#11635](https://github.com/moq-dev/moq/issues/11635)
