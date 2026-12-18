# [XS] Stop publishing bare Linux release executables

## Goal

Stop publishing unwrapped bare Linux release executables so every published binary release asset ships its generated `THIRD-PARTY-NOTICES`.

Non-goals: changing tarball, Windows ZIP, deb/rpm, Homebrew, Nix, or Docker asset formats, or publishing a sibling standalone notice file.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12355](https://github.com/moq-dev/moq/issues/12355)): ✅ drop `--bare` from `.github/workflows/release-binary.yml` and remove `--bare` support from `sh/rs/package-binary.sh` (coordinated with [PR #12325](https://github.com/moq-dev/moq/pull/12325); verified neither `moq` nor `moq.pro`, `infra/moq-sh/install.sh`, nor `crabx` downloads the bare asset; rejected: keeping bare + sibling notice asset, Close).

A lone unwrapped Linux executable cannot carry `THIRD-PARTY-NOTICES` (shipped in every tarball, ZIP, deb/rpm, and Nix output by [PR #12325](https://github.com/moq-dev/moq/pull/12325)), so keeping it redistributes MIT/BSD-licensed dependencies without their notices.

Approach:
- Remove `--bare` from the `Package release assets` step of `.github/workflows/release-binary.yml:117`.
- Remove the `--bare` option, `BARE` handling, and usage text from `sh/rs/package-binary.sh`.
- Update any workflow/packaging tests (e.g. `sh/rs/package-rename.test.py`, `sh/gh/publish.test.ts`, `doc/setup/install.md` if wording references standalone bare binaries) and verify with `just gh test` and `just check`.

Public API: none. Wire: none.

## Closes

- [#12355](https://github.com/moq-dev/moq/issues/12355)

## Related

- [Native artifacts ship every linked dependency's license notice](/quest/0.22.0/third-party-notices.md) - ships `THIRD-PARTY-NOTICES` in tarballs and also touches `release-binary.yml` and `sh/rs/package-binary.sh` ([PR #12325](https://github.com/moq-dev/moq/pull/12325))
