# Adopt snek release to replace release-plz

## Goal

Replace `release-plz` in `moq-dev/moq` with `snek release` (`snek release {plan, bump, publish}` and `snek rs verify-package`) in two gated stages: first validating `[release]` planning, Rattle `.rpkg.zst` interface semver checks, and materialized crate verification in non-publishing shadow mode against `release-plz`, then cutting `.github/workflows/release-rs.yml`, `sh/rs/release.sh`, `sh/version.py`, `sh/version.test.py`, `RELEASE.md`, and `flake.nix` over and deleting `release-plz`.

Non-goals: public API or wire changes; renaming `.github/workflows/release-rs.yml` or changing its `publish` Environment (which would break crates.io OIDC trusted publishing); replacing `just api-diff` for JS or UniFFI bindings (`moq-ffi` and wrappers) before `snek ffi` ships; skipping shadow-mode validation with a single-PR cutover.

## Plan

Decided 2026-12-30 (maintainer, `/quest-import` of [#15066](https://github.com/moq-dev/moq/issues/15066)): ✅ plan `[L]` epic in `0.23.x` (`snek-release/{README,pilot,cutover}.md`, `2x[M]`): run a non-publishing shadow-mode pilot first, then cut over `release-rs.yml` (preserving filename and `environment: publish` for crates.io OIDC trusted publishing) and delete `release-plz`, gated on [bump-snek-v0-3-0.md](/quest/0.23/bump-snek-v0-3-0.md) plus a published `kixel-ai/snek` release carrying [#685](https://github.com/kixel-ai/snek/pull/685), [#781](https://github.com/kixel-ai/snek/pull/781), and [#805](https://github.com/kixel-ai/snek/pull/805) (rejected: deferring to `0.24`; keeping `release-plz`; single-PR swap).

Shared invariants across both stages:

- **crates.io OIDC trusted publishing:** Every published workspace crate's trusted publisher registration names `moq-dev/moq`, workflow `release-rs.yml`, and Environment `publish` (`.github/workflows/release-rs.yml:87,136-138`, `RELEASE.md:28`). Neither stage may rename `.github/workflows/release-rs.yml` or move publishing out of `environment: publish`.
- **Version policy consistency:** `version.json` owns the cross-ecosystem shared minor, `phase` (`additive` or `breaking`), `groups.rust` (`kio`, `kuic`), and `exemptions` (`kixel-net`, `qmux`, `@moq/qmux`). Version groups share only `MAJOR.MINOR` with independent patch versions per crate (`RELEASE.md:41-44`), never lockstep patch republishes. Root `snek.toml`'s `[release]` (`groups`, `policy`, `post-bump`, `check`) must mirror the Rust side without diverging; `sh/version.py` enforces agreement mechanically.
- **Bindings boundary:** `just api-diff` stays responsible for JS and UniFFI bindings (`moq-ffi` plus `py/`, `cpp/`, `c/`, `go/`, `swift/`, `kt/`) until `snek ffi` replaces UniFFI.
- **Proven vs tested boundary:** Rattle proves 64-bit MIR only. `snek release` semver classification, `.rpkg.zst` interface diffing, materialization verification, tagging, and publishing are tested only.

Stages:

1. [Shadow-mode snek release pilot and config validation](/quest/0.23.x/snek-release/pilot.md) (`[M]`): add `[release]` config in root `snek.toml`, wire non-publishing `snek release plan` + `snek rs verify-package` shadow checks into `just release-audit` and dry-run CI, diff versions/order/tarballs against `release-plz`, settle the replacement design for `release-plz release-pr`, `release-plz set-version`, and tag/release reconciliation, and file any verified upstream gaps in `kixel-ai/snek`.
2. [Cut release-rs.yml and tooling over to snek release and delete release-plz](/quest/0.23.x/snek-release/cutover.md) (`[M]`, sole `## Closes` owner for [#15066](https://github.com/moq-dev/moq/issues/15066)): switch `.github/workflows/release-rs.yml`, `sh/rs/release.sh`, `sh/version.py`, `sh/version.test.py`, `RELEASE.md`, and `flake.nix` to `snek release`, test all release and failure/rerun/rollback scenarios offline, and delete `.release-plz.toml`, `sh/release-audit.py`, `sh/rs/verify-packages.py`, and the Nix `release-plz` dependency.

Public API: none. Wire: none.

## Related

- [#15066](https://github.com/moq-dev/moq/issues/15066) - tracking issue (closed by [cutover.md](/quest/0.23.x/snek-release/cutover.md))
- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - prerequisite `snek` pin upgrade
- [Revoke the crates.io token once a release publishes without it](/quest/0.23.x/revoke-crates-token.md) - shares the `release-rs.yml` + `environment: publish` OIDC trusted publishing registration
- [Land release through Kixel Quest's guarded candidate instead of GitHub's merge queue](/quest/0.23.x/ci-release-guarded-candidate.md) - `release`-branch landing gate that release PRs must satisfy
