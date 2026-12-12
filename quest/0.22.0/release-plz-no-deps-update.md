# [XS] Disable release-plz third-party dependency updates

## Goal

Set `dependencies_update = false` in `.release-plz.toml` on `main` (and backport it to `release`) so `release-plz` PRs bump only workspace crate versions instead of pulling unreviewed third-party `Cargo.lock` upgrades that fail `release`'s merge gate and bypass Dependabot's cooldown.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11141](https://github.com/moq-dev/moq/issues/11141). Placed in `0.22.x` as Wave 1 patch-safe release tooling alongside [Sync standalone Cargo.lock files in Release RS](/quest/0.22.0/release-rs-standalone-locks.md).

Verified state on `main`:
- `.release-plz.toml:2` sets `dependencies_update = true`.
- `queue-build.yml:76-80` runs `just gate` on `release` merge groups, while `.github/workflows/release-rs.yml:102-123` only regenerates `rs/Cargo.nix` on `release-plz` PRs (not `cargo hakari generate`, `cargo deny`, or `opus_license`).
- On [moq-dev/moq#10963](https://github.com/moq-dev/moq/pull/10963) and [moq-dev/moq#11024](https://github.com/moq-dev/moq/pull/11024), third-party upgrades (`rustls`, `kodecs-h264`, `kodecs-h265`, `kodecs-opus`) broke `kuic` lints, `moq-ffi` linking, `opus_license`, and `workspace-hack`, requiring manual lock-restore commits that `release-plz` force-pushes away on the next `release` push.
- Third-party dependency updates are already owned by Dependabot on `main` with a 7-day supply-chain cooldown (`.github/dependabot.yml:73-86`) and reach `release` through cuts after `main`'s checks pass.
- Compatible with `sh/version.py` and `sh/version.test.py:285-327` (which copies `.release-plz.toml` and runs offline `release-plz update`).

Implementation guidance:
- Change `dependencies_update = true` to `dependencies_update = false` in `.release-plz.toml` (updating its comment to note why third-party lock upgrades stay off `release-plz`).
- Verify `sh/version.test.py` passes locally.
- Note: `.release-plz.toml` is read on `release`, so backport to `release` after landing on `main` (same as [Sync standalone Cargo.lock files in Release RS](/quest/0.22.0/release-rs-standalone-locks.md)).

Public API: none. Wire: none.

## Related

- [Sync standalone Cargo.lock files in Release RS](/quest/0.22.0/release-rs-standalone-locks.md) - orthogonal `release-plz` fix for standalone lockfiles
- [Replace release-plz with rust2-release](/quest/m3/release-rust2.md) - long-term replacement waiting on `kixel-ai/rust2` `m1/release`

## Closes

- [#11141](https://github.com/moq-dev/moq/issues/11141)
