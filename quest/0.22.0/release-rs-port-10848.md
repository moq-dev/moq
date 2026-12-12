# [XS] Backport #10848 (moq-audio path-only moq-hls dev-dep) onto release

## Goal

Backport [moq-dev/moq#10848](https://github.com/moq-dev/moq/pull/10848) (`b783f7dde9`, making `moq-hls` a path-only dev-dependency in `rs/moq-audio/Cargo.toml` so `cargo publish` strips it, plus the npm metadata propagation wait) onto `release` so future `0.22.x` patch releases bumping both `moq-audio` and `moq-hls` publish cleanly on the first `Release RS` run.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11147](https://github.com/moq-dev/moq/issues/11147). Placed in `0.22.x` as a Wave 1 `release` backport port (per `quest/README.md`, a failure only `release` carries whose fix is already on `main` is tracked as a port).

Verified state:
- `Release RS` run `48004900834` on `release` (`1d937225e5`) failed publishing `moq-audio`: `failed to select a version for the requirement moq-hls = "^0.22.2"`.
- On `release` (`1d937225e5`), `rs/moq-audio/Cargo.toml:132` still declares `moq-hls = { workspace = true, features = ["async"] }` as a versioned dev-dependency, so `cargo publish` requires the newly bumped `moq-hls` version to already exist on crates.io before `moq-audio` can publish.
- `main` already fixed this in [moq-dev/moq#10848](https://github.com/moq-dev/moq/pull/10848) (`b783f7dde9`, `rs/moq-audio/Cargo.toml:160-162`: `moq-hls = { path = "../moq-hls", default-features = false, features = ["async"] }`).
- Rerun `48007164984` on `1d937225e5` succeeded 16 minutes later once `moq-hls 0.22.2` finished publishing, so `0.22.2` itself shipped cleanly, but any future `0.22.x` patch bumping both crates will hit the same first-run failure until `#10848` is backported.

Implementation guidance:
- Cherry-pick/backport [moq-dev/moq#10848](https://github.com/moq-dev/moq/pull/10848) onto `release` in a PR targeting `release` (preserving `release`'s Cargo.lock and `nix/Cargo.nix` hygiene).
- Once the `release` backport PR merges, remove this quest file in a deletion-only PR into `main` so [#11147](https://github.com/moq-dev/moq/issues/11147) closes cleanly.

Public API: none. Wire: none.

## Related

- [Sync standalone Cargo.lock files in Release RS](/quest/0.22.0/release-rs-standalone-locks.md) - sibling `0.22.x` Release RS tooling fix
- [Disable release-plz third-party dependency updates](/quest/0.22.0/release-plz-no-deps-update.md) - sibling `0.22.x` Release RS tooling fix

## Closes

- [#11147](https://github.com/moq-dev/moq/issues/11147)
