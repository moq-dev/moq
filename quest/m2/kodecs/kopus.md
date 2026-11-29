# [S] kopus moves to kodecs

## Goal

`rs/kopus` (renamed from moq-opus by [k-renames](/quest/m2/k-renames.md))
lives in moq-dev/kodecs with its history and keeps publishing as `kopus`,
on its own version line. moq-audio depends on it by version, and every
artifact that links it still ships its BSD notice.

## Plan

Agent decisions (2026-11-29, /quest-plan):

Decided 2026-11-29 (maintainer, /quest-plan): ✅ kopus moves before the
`0.22.0` cut and [opus-safe](/quest/m3/opus-safe/README.md) moves into
kodecs's quest tree with it (rejected: kopus staying here until opus-safe
finishes; finishing opus-safe in m2 before the move). Every opus-safe child
works inside the crate and leaves moq-audio's API alone, and none was claimed
on 2026-11-29. opus-safe waits on this quest, so none of it starts here.

Agent decisions (2026-11-29, /quest-plan):

- This PR moves the opus-safe epic into kodecs's quest tree, carrying its
  Plans and decisions over, and deletes it here with `quest rm`.
- Move with history (`git filter-repo --path rs/kopus`) after
  [k-renames](/quest/m2/k-renames.md) renames it in-tree and
  [moq-opus-release-config](/quest/m2/moq-opus-release-config.md) lands. If
  this lands before the cut, kodecs first-publishes kopus and no moq release
  ships it; drop kopus from `version.json`'s exemptions here, since
  `just version` rejects an exemption for a package outside the workspace. Its trusted
  publisher names moq-dev/kodecs; drop kopus from
  [crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md).
- The `LICENSE-OPUS` packaging from
  [moq-opus-release-config](/quest/m2/moq-opus-release-config.md) now reads
  the notice from the published crate's source (`cargo metadata`) instead of
  `rs/kopus/LICENSE`.

Public API: none; the crate name and API are unchanged. Wire: none.

## Required

- [kodecs repository](/quest/m2/kodecs/repo.md) - somewhere to publish kopus from
- [k-renames](/quest/m2/k-renames.md) - renames rs/moq-opus to rs/kopus, so the move takes the final name
- [moq-opus-release-config](/quest/m2/moq-opus-release-config.md) - its exemption and `LICENSE-OPUS` packaging exist before the move rewrites them
