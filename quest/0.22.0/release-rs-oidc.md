# [XS] Rust releases publish through OIDC

## Goal

A release from the `release` branch publishes every crate through crates.io
trusted publishing, and the long-lived `CARGO_REGISTRY_TOKEN` is deleted from
the `publish` Environment and revoked on crates.io.

## Plan

`main`'s `release-rs.yml` already publishes without the token
([moq-dev/moq#13564](https://github.com/moq-dev/moq/pull/13564)), but releases
run the `release` branch's copy, which still passes it.

1. Backport the workflow change to `release`, unless a cut already carried it.
   `release` still carries `moq-e2ee`, which has no trusted publisher and is
   being [deleted](/quest/0.22.0/delete-e2ee.md), so set `publish = false` on
   it in the same PR. Landing it starts a run that publishes nothing, so the
   next release PR is the first real test.
2. After that release, check that every version it published has
   `trustpub_data` set (`https://crates.io/api/v1/crates/<name>/versions`). If
   it failed for any reason but the 30-minute token expiry (rerun the job for
   that), revert the backport: the secret still works.
3. Only then ask the maintainer to approve deleting the secret and revoking the
   token on crates.io. Neither can be undone.

Checked 2026-12-24 as a crate owner: 31 of the 32 published crates name
`moq-dev/moq`, `release-rs.yml` and environment `publish`. `moq-e2ee` has none
and gets none (maintainer, 2026-12-24). `moq-watch`, not on `release` yet, was
claimed the same day as `0.0.0` with the same trusted publisher.

This removes a reusable credential; it does not protect against a compromised
authorized workflow.

## Waiting

- moq-dev/moq: the security backport [moq-dev/moq#13484](https://github.com/moq-dev/moq/pull/13484) merges and the release PR after it publishes, so the switch cannot delay those fixes. Check: `kio` and `moq-e2ee` versions newer than `0.7.3` and `0.0.31` are on crates.io

## Related

- [Replace release-plz with rust2-release](/quest/0.24/release-rust2.md) - replaces this quest once `kixel-ai/rust2` `m1/release` lands: whichever lands second carries the OIDC setup over (that quest deletes this one if it lands first)
- [Cut an on-demand patch release](/quest/0.22.0/release/cut.md) - also brings `main`'s workflow to `release`
- [Delete moq-e2ee](/quest/0.22.0/delete-e2ee.md) - removes the one published crate with no trusted publisher from `main`
