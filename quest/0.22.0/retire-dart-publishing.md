# [XS] Retire Dart publishing settings

## Goal

[moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332) deleted the
experimental Dart bindings, so nothing publishes to pub.dev any more. Remove
the GitHub settings and docs that only served that publisher, and tell pub.dev
users the `moq` and `moq_ffi` packages are discontinued.

Non-goals: unpublishing released pub.dev versions; dropping `moq-dart-v*` from
the `release tags` ruleset (it keeps the published tags immutable).

## Plan

- Delete the `pub.dev` row from the Environment table in `infra/README.md`
  once the Environment itself is gone.

## Waiting

- Maintainer (action): delete the `pub.dev` GitHub Environment on moq-dev/moq
  (Settings -> Environments), which only pub.dev's automated publishing used.
  Verify with `gh api repos/moq-dev/moq/environments --jq '.environments[].name'`
  no longer listing `pub.dev`.
- Maintainer (action): mark `moq` and `moq_ffi` discontinued on pub.dev
  (package Admin tab -> Discontinued), which needs an uploader's Google
  account. Verify the package pages show "discontinued".
