# [XS] Drop deprecated moq-srt Import::program and passphrase fields

## Goal

Remove `#[deprecated]` `moq_srt::Import::program`, `Import::passphrase`, and `Export::passphrase` (superseded by `Import::mode` and `Import::encryption` / `Export::encryption` in [cleanup-srt-import-export](/quest/0.22.0/cleanup-srt-import-export.md)), leaving a single non-conflicting field per concern.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): `Import::program`, `Import::passphrase`, and `Export::passphrase` already shipped in `0.22.0`, so [cleanup-srt-import-export](/quest/0.22.0/cleanup-srt-import-export.md) deprecates them additively in `0.22.x`, and this quest removes them in `0.23`.

Steps:
- Delete `Import::program`, `Import::passphrase`, `Export::passphrase`, and any conflict checks that existed only to guard against setting both old and new fields.
- Update in-repo callers/tests (`moq-cli`, `moq-srt` tests) and document migration under `## Impact` with `!` in the PR title.

Public API: breaking removal of deprecated `moq_srt::Import::{program, passphrase}` and `Export::passphrase`. Wire: none.

## Related

- [Clean up moq-srt Import/Export API](/quest/0.22.0/cleanup-srt-import-export.md) - introduces `mode` and `encryption` and deprecates these fields
- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling `0.23` deprecation sweep
