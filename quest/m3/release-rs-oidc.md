# [S] Rust releases publish through OIDC

## Goal

`release-rs.yml` publishes crates with crates.io trusted publishing through
release-plz's native OIDC support, and the long-lived `CARGO_REGISTRY_TOKEN`
secret is removed and revoked.

## Plan

Moved to m2 on 2026-11-05 (/quest-unblock), with
[crates.io trusts the workflow](/quest/0.22.0/crates-trusted-publisher.md), which
waits on the cut's first publishes.


Moved from m2 to m1 on 2026-10-29 (maintainer): after
[moq-dev/moq#7166](https://github.com/moq-dev/moq/pull/7166) moved publish
secrets into the `publish` Environment, `CARGO_REGISTRY_TOKEN` is the
remaining long-lived registry token where npm and PyPI already use OIDC.

Decided 2026-10-22 from the repository improvement audit. release-plz (0.3.172
in the dev shell) exchanges the GitHub OIDC token itself, so no separate
authentication Action is needed.

- Grant the publishing job `id-token: write` and drop `CARGO_REGISTRY_TOKEN`
  from its environment. Keep the existing release guards. A job-level
  `permissions` block replaces the workflow's `contents: write` and
  `pull-requests: write`, which release-plz needs for tags, releases, and
  PRs, so add `id-token: write` beside them or repeat all three.
- Verify on the next approved release that every crate published, then delete
  the repository secret and revoke the token on crates.io.
- This removes a reusable credential; it does not protect against a
  compromised authorized workflow.

## Required

- [crates.io trusts the workflow](/quest/0.22.0/crates-trusted-publisher.md) - every published crate has the trusted publisher configured

## Related

- [Replace release-plz with rust2-release](/quest/m3/release-rust2.md) - replaces this quest once `kixel-ai/rust2` `m1/release` lands: whichever lands second carries the OIDC setup over (that quest deletes this one if it lands first)
