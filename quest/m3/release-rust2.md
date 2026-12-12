# [M] Replace release-plz with rust2-release

## Goal

MoQ cuts and publishes its Rust crates with `rust2-release` from the pinned `rust2` flake input instead of `release-plz`, using `[workspace.metadata.release]` for shared-minor/independent-patch crate groups, native crates.io OIDC trusted publishing, `just rs cargo-nix` + `just api-diff` hooks, auto-published patches on `stable`, and a single gated Release PR for minor/major cuts with GitHub Releases + `MIGRATE.md` replacing per-crate `CHANGELOG.md` files.

## Plan

Imported 2026-12-02 from [moq-dev/moq#10400](https://github.com/moq-dev/moq/issues/10400) (from the maintainer's 2026-12-02 `/quest-plan` in `kixel-ai/rust2` `m1/release`, solving ~45 to 60 min hosted `release-plz` runs, the `version_group` ping-pong bug in [moq-dev/moq#10377](https://github.com/moq-dev/moq/pull/10377), `dependencies_update = true` `Cargo.lock` follow-up PRs, doc-only patch cascades, and `rs/Cargo.nix` workarounds).

Placed at `quest/m3/release-rust2.md` (outside `quest/m3/release/` so it does not gate the `0.22.0` cut).

Scope once `kixel-ai/rust2` `m1/release` lands:

1. Replace `.release-plz.toml`, `.github/workflows/release-rs.yml`, and `just rs release` with `rust2-release` from the pinned `rust2` flake input, and migrate the Rust bump in `sh/version.py` (`just version` calls `release-plz set-version` there before writing the JS and binding versions) so minor cuts keep the shared version check `RELEASE.md` documents.
2. Declare MoQ's shared-minor/independent-patch crate groups (`moq` shared minor, `kuic`/`kuic-sock`/`kongest`, `kio`/`kio-macros`, then have the shared-minor check read group membership from rust2's release metadata and delete `version.json`'s `groups`, `check_groups`, and `just version --group` so membership lives in one place; deleting `groups` first would pull `kio` and `kuic` onto the shared minor), `post-bump` hook (`just rs cargo-nix`), and `[workspace.metadata.release].check` hook (`just api-diff` or `rust2-ffi --baseline` with a thin adapter or `--json` mode following `rust2-release`'s strict exit-0 JSON protocol for detected API breaks so breaks open the gated Release PR while nonzero exit stays reserved for checker/environment failures, per [kixel-ai/rust2#1260](https://github.com/kixel-ai/rust2/pull/1260)). Verify `rust2-release` compares packaged/published crate contents and ignores stripped path-only dev-dependencies such as `workspace-hack` (which caused `release-plz` to propose spurious `kio` / `kio-macros` minor bumps in closed [moq-dev/moq#10892](https://github.com/moq-dev/moq/issues/10892)).
3. Switch Rust crate publishing to native crates.io OIDC trusted publishing (superseding [release-rs-oidc](/quest/m3/release-rs-oidc.md)'s `release-plz` dependency; ensure `<crate>-v<version>` tags are pushed strictly after crates.io sparse-index visibility so tag-triggered binary/FFI workflows never publish for an unshipped crate version), verify an OIDC publish of every crate, then delete the `CARGO_REGISTRY_TOKEN` secret and revoke the token on crates.io, only once [crates.io trusts the workflow](/quest/m3/crates-trusted-publisher.md) is done (first-publish crates such as `kuic` need the token until their trusted publisher is registered), and delete per-crate `CHANGELOG.md` files in favor of GitHub Releases + `MIGRATE.md` on breaking cuts.
4. Adopt auto-published patches directly on `stable` (no Release PR) and a single gated Release PR only for minor/major cuts, aligned with `kixel-ai/quest`'s `stable` rollout. Gate the auto-publish job on `release-checks.yml` passing for the exact shipped SHA and on an empty `0` (see [release-checks](/quest/m3/ci/release-checks.md)), so no crate version ships without its release checks.

This quest replaces [release-rs-oidc](/quest/m3/release-rs-oidc.md): if that quest lands first, step 3 keeps its OIDC setup and only moves it to `rust2-release`; if this one lands first, delete that quest in the same PR.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rust2: `m1/release` (`rust2-release`) lands and is pinned in `flake.lock`. Check `kixel-ai/rust2`'s `quest/m1/release/` epic.

## Closes

- [#10400](https://github.com/moq-dev/moq/issues/10400)

## Required

- [Every release candidate runs release checks](/quest/m3/ci/release-checks.md) - creates the `release-checks.yml` gate step 4's auto-publish waits on
- [crates.io trusts the workflow](/quest/m3/crates-trusted-publisher.md) - every published crate has a trusted publisher before the token is removed

## Related

- [Rust releases publish through OIDC](/quest/m3/release-rs-oidc.md) - superseded once `rust2-release` ships native crates.io OIDC publishing
