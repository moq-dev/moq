# [XS] Revoke the crates.io token once a release publishes without it

## Goal

A release from the `release` branch has published every crate through crates.io
trusted publishing, and the long-lived `CARGO_REGISTRY_TOKEN` is deleted from
the `publish` Environment and revoked on crates.io.

## Plan

`main`'s `release-rs.yml` publishes without the token
([moq-dev/moq#13564](https://github.com/moq-dev/moq/pull/13564)), and
[moq-dev/moq#13618](https://github.com/moq-dev/moq/pull/13618) ports that to
`release`. It also sets `publish = false` there on `moq-e2ee`, which has no
trusted publisher and is deleted from `main`
([moq-dev/moq#13615](https://github.com/moq-dev/moq/pull/13615)). The secret
still exists as the way back.

1. After the first release since that backport, check that every version it
   published has `trustpub_data` set
   (`https://crates.io/api/v1/crates/<name>/versions`). If it failed for any
   reason but the 30-minute token expiry (rerun the job for that), revert the
   backport's workflow change: the secret still works.
2. Only then ask the maintainer to approve deleting the secret and revoking the
   token on crates.io. Neither can be undone.

Checked 2026-12-24 as a crate owner: 31 of the 32 published crates name
`moq-dev/moq`, `release-rs.yml` and environment `publish`. `moq-e2ee` has none
and gets none (maintainer, 2026-12-24). `moq-watch`, not on `release` yet, was
claimed the same day as `0.0.0` with the same trusted publisher.

This removes a reusable credential; it does not protect against a compromised
authorized workflow.

## Waiting

- moq-dev/moq: [moq-dev/moq#13618](https://github.com/moq-dev/moq/pull/13618) merges into `release` and the first release after it publishes. Check: a `release-plz-*` PR (or a cut) merged into `release` after it, and that push's `release-rs.yml` run finished

## Related

- [Replace release-plz with rust2-release](/quest/0.24/release-rust2.md) - replaces this quest once `kixel-ai/rust2` `m1/release` lands: whichever lands second carries the OIDC setup over (that quest deletes this one if it lands first)
- [Cut an on-demand patch release](/quest/0.22.0/release/cut.md) - its release counts as the one to check, if it comes first
