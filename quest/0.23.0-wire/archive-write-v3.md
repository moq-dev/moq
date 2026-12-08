# [XS] moq-archive recorders write object version 3

## Goal

Recorders write `moq-archive` object version 3 by default, so new archives
persist every upstream skip and replays answer them `Skipped`.

## Plan

The second half of the expand-before-contract rollout
[archive-skip-ranges](/quest/0.22.x/archive-skip-ranges.md) starts: that quest
ships v3 decoding and the v3 writer while the default stays v2. A stored-format
change is a wire change by [Releases](/RELEASE.md#releases), so the default
flips in the wire phase, after a release that decodes v3 has shipped. Note in
`doc/setup/upgrade.md` and the PR's `Impact` section that a prefix still read
by v2-only readers needs a fresh prefix, leaving `rs/moq-archive/MIGRATE.md`
to the release cut. Supersedes the closed
[moq-dev/moq#11012](https://github.com/moq-dev/moq/issues/11012).

Stored format: `moq-archive` writes object version 3. Public API: none.

## Required

- [archive-skip-ranges](/quest/0.22.x/archive-skip-ranges.md) - v3 decoding and the v3 writer
