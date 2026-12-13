# [XS] Delete the unused Maven Central secrets

## Goal

The `publish` Environment no longer holds `MAVEN_CENTRAL_USERNAME` or `MAVEN_CENTRAL_PASSWORD`, and the Central Portal user token behind them is revoked.

## Plan

[moq-dev/moq#11471](https://github.com/moq-dev/moq/pull/11471) deleted `.github/workflows/central-check.yml`, their only reader, since Kotlin publishes to `maven.moq.dev` instead of Maven Central (decided 2026-11-29 in [the FFI exporter quest](/quest/0.23/ffi-exporter.md)). `release` keeps its copy, dispatchable on `release` inside `publish`, until a cut merges `main` into it. Once it does, confirm nothing on `main` or `release` reads them (`git grep MAVEN_CENTRAL origin/main origin/release`), then `gh secret delete MAVEN_CENTRAL_USERNAME --env publish --repo moq-dev/moq` and the same for `MAVEN_CENTRAL_PASSWORD`. `SIGNING_KEY` and `SIGNING_PASSWORD` stay: `release-kt-*.yml` signs `maven.moq.dev` uploads with them.

## Waiting

- moq-dev/moq: a cut merges `main` into `release`, removing `central-check.yml` there; check `git fetch origin release && git ls-tree origin/release .github/workflows/central-check.yml` prints nothing.
- Maintainer (action): revoke the Central Portal user token behind `MAVEN_CENTRAL_USERNAME` at https://central.sonatype.com/account (only the account owner can sign in); verify it no longer appears under the account's user tokens.
