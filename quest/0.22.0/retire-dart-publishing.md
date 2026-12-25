# [XS] Retire Dart publishing settings

## Goal

pub.dev users see that the `moq` and `moq_ffi` packages are discontinued, and
`infra/README.md` no longer lists the deleted `pub.dev` Environment.
[moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332) deleted the
experimental Dart bindings, and `release` no longer carries their publishing
workflows.

Non-goals: unpublishing released pub.dev versions; dropping `moq-dart-v*` from
the `release tags` ruleset (it keeps the published tags immutable).

## Plan

- The `pub.dev` GitHub Environment is gone (deleted by the maintainer and
  verified absent 2026-12-25). No workflow on `main` or `release` names it, so
  nothing recreates it.
- Delete the `pub.dev` row from the Environment table in `infra/README.md`.

## Waiting

- Maintainer (action): mark `moq` and `moq_ffi` discontinued on pub.dev
  (package Admin tab -> Discontinued), which needs an uploader's Google
  account. Verify the package pages show "discontinued".
