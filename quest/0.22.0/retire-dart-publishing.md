# [XS] Retire Dart publishing settings

## Goal

[moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332) deleted the
experimental Dart bindings from `main`, but `release` keeps
`release-dart-ffi.yml`, `release-dart.yml`, and the `dart` job in
`release-shared-ffi.yml` until the next cut merges `main` into it, so a
`moq-ffi-v*` patch tagged from `release` before then still publishes `moq_ffi`
to pub.dev through the `pub.dev` Environment (recreating it if deleted). Once
`release` no longer carries those publishers, remove the GitHub settings and
docs that only served them, and tell pub.dev users the `moq` and `moq_ffi`
packages are discontinued.

Non-goals: unpublishing released pub.dev versions; dropping `moq-dart-v*` from
the `release tags` ruleset (it keeps the published tags immutable).

## Plan

- Verify `git ls-tree origin/release .github/workflows/` lists no
  `release-dart*.yml` before either `Maintainer (action):` item under
  `## Waiting`.
- Delete the `pub.dev` row from the Environment table in `infra/README.md`
  once the Environment itself is gone.

## Waiting

- moq-dev/moq: `release` still runs the Dart publishers until the next cut
  merges `main` into it. Check that `git ls-tree origin/release
  .github/workflows/` lists no `release-dart*.yml`.
- Maintainer (action): delete the `pub.dev` GitHub Environment on moq-dev/moq
  (Settings -> Environments), which only pub.dev's automated publishing used.
  Verify with `gh api repos/moq-dev/moq/environments --jq '.environments[].name'`
  no longer listing `pub.dev`.
- Maintainer (action): mark `moq` and `moq_ffi` discontinued on pub.dev
  (package Admin tab -> Discontinued), which needs an uploader's Google
  account. Verify the package pages show "discontinued".
