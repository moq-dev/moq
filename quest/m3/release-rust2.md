# [M] Replace release-plz with rust2-release

## Goal

MoQ cuts and publishes its Rust crates with `rust2-release` from the pinned `rust2` flake input instead of `release-plz`, using `[workspace.metadata.release]` for shared-minor/independent-patch crate groups, native crates.io OIDC trusted publishing, `just rs cargo-nix` + `just api-diff` hooks, auto-published patches on `stable`, and a single gated Release PR for minor/major cuts with GitHub Releases + `MIGRATE.md` replacing per-crate `CHANGELOG.md` files.

## Plan

Imported 2026-12-02 from [moq-dev/moq#10400](https://github.com/moq-dev/moq/issues/10400) (from the maintainer's 2026-12-02 `/quest-plan` in `kixel-ai/rust2` `m1/release`, solving ~45 to 60 min hosted `release-plz` runs, the `version_group` ping-pong bug in [moq-dev/moq#10377](https://github.com/moq-dev/moq/pull/10377), `dependencies_update = true` `Cargo.lock` follow-up PRs, doc-only patch cascades, and `nix/Cargo.nix` workarounds).

Placed at `quest/m3/release-rust2.md` (outside `quest/m3/release/` so it does not gate the `0.22.0` cut).

Scope once `kixel-ai/rust2` `m1/release` lands:

1. Replace `.release-plz.toml`, `.github/workflows/release-rs.yml`, and `just rs release` with `rust2-release` from the pinned `rust2` flake input.
2. Declare MoQ's shared-minor/independent-patch crate groups (`moq` shared minor, `kuic`/`kuic-sock`/`kongest`, `kio`/`kio-macros`), `post-bump` hook (`just rs cargo-nix`), and `[workspace.metadata.release].check` hook (`just api-diff` or `rust2-ffi --baseline` with a thin adapter or `--json` mode following `rust2-release`'s strict exit-0 JSON protocol for detected API breaks so breaks open the gated Release PR while nonzero exit stays reserved for checker/environment failures, per [kixel-ai/rust2#1260](https://github.com/kixel-ai/rust2/pull/1260)).
3. Switch Rust crate publishing to native crates.io OIDC trusted publishing (superseding [release-rs-oidc](/quest/m3/release-rs-oidc.md)'s `release-plz` dependency; ensure `<crate>-v<version>` tags are pushed strictly after crates.io sparse-index visibility so tag-triggered binary/FFI workflows never publish for an unshipped crate version), remove `CARGO_REGISTRY_TOKEN`, and delete per-crate `CHANGELOG.md` files in favor of GitHub Releases + `MIGRATE.md` on breaking cuts.
4. Adopt auto-published patches directly on `stable` (no Release PR) and a single gated Release PR only for minor/major cuts, aligned with `kixel-ai/quest`'s `stable` rollout.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rust2: `m1/release` (`rust2-release`) lands and is pinned in `flake.lock`. Check `kixel-ai/rust2`'s `quest/m1/release/` epic.

## Closes

- [#10400](https://github.com/moq-dev/moq/issues/10400)

## Related

- [Rust releases publish through OIDC](/quest/m3/release-rs-oidc.md) - superseded once `rust2-release` ships native crates.io OIDC publishing
- [crates.io trusts the workflow](/quest/m3/crates-trusted-publisher.md) - trusted publisher setup on crates.io
