# [S] kopus moves to kodecs

## Goal

`rs/kopus` (renamed from moq-opus by [k-renames](/quest/m2/k-renames.md))
lives in moq-dev/kodecs with its history and keeps publishing as `kopus`,
continuing its version line. moq-audio depends on it by version, and every
artifact that links it still ships its BSD notice.

## Plan

Agent decisions (2026-11-29, /quest-plan):

- Move after [opus-safe](/quest/m3/opus-safe/README.md) finishes, so its
  spike, decoder, and encoder work don't straddle two repositories.
  opus-safe puts whichever implementation wins behind this same crate, so the
  move stands regardless; only a separate maintainer decision to retire
  kopus would cancel it.
- Move with history (`git filter-repo --path rs/kopus`); its name is
  already on crates.io, so no pointer release. Move its trusted publisher from
  moq-dev/moq to moq-dev/kodecs.
- The `LICENSE-OPUS` packaging from
  [moq-opus-release-config](/quest/m2/moq-opus-release-config.md) now reads
  the notice from the published crate's source (`cargo metadata`) instead of
  `rs/kopus/LICENSE`.

Public API: none; the crate name and API are unchanged. Wire: none.

## Required

- [kodecs repository](/quest/m4/kodecs/repo.md) - somewhere to publish kopus from
- [k-renames](/quest/m2/k-renames.md) - kopus is published under its final name first
- [Opus without unsafe code](/quest/m3/opus-safe/README.md) - finishes its work in this repository first
