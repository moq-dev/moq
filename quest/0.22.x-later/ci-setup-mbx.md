# [S] Adopt kixel-ai/quest shared setup-mbx action with OIDC

## Goal

Adopt `kixel-ai/quest`'s pinned shared `setup-mbx` action (`auth: oidc`) for hosted GitHub Actions workflows, retiring per-repo `MBX_B2_*` secrets and dropping `environment: cache-write` from jobs that only needed mbx write keys (while keeping the `cache-write` Environment and its Nix signing/B2 secrets attached to Nix publishers like `.github/workflows/cache.yml` and `.github/workflows/release-nix.yml`), preserving `.github/actions/rust-cache` for self-hosted `queue-build.yml`, and keeping `moq`'s shallow-writer and `MBX_HTTP_RETRIES=6` guards intact without changing the self-hosted local-store workflow.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11088](https://github.com/moq-dev/moq/issues/11088). `kixel-ai/quest#1578` merged on 2026-12-08, so this is unblocked. Placed in `0.22.x-later` as Wave 2 CI maintenance.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11088](https://github.com/moq-dev/moq/issues/11088)):
- ✅ Use `auth: oidc` (shared Kixel Quest public bucket, adding `id-token: write` to hosted jobs, retiring `MBX_B2_*` secrets and removing `cache-write` from mbx-only jobs while keeping `cache-write` for Nix publishers `cache.yml` and `release-nix.yml`, and updating [mbx-b2-verify](/quest/m3/ci/mbx-b2-verify.md)) (rejected: `auth: static` keeping the dedicated `s3://mbx-moq-dev` bucket and per-repo `MBX_B2_*` secrets).

Verified constraints on `main`:
- `.github/actions/rust-cache/action.yml` (216 lines) currently owns both hosted `jdx/mr-boxington-action` setup and self-hosted `queue-build.yml` local-store setup.
- `setup-mbx` refuses self-hosted runners, and `.github/workflows/queue-build.yml:10-14` explicitly warns that deleting or moving `.github/actions/rust-cache` in the same PR fails its own merge group.
- `.github/workflows/cache.yml:18,44` and `.github/workflows/release-nix.yml:24` use `environment: cache-write` for `NIX_SIGNING_KEY`, `NIX_B2_CI_ACCESS_KEY_ID`, and `NIX_B2_CI_SECRET_ACCESS_KEY` (independent of `MBX_B2_*`), so the `cache-write` Environment itself must stay for Nix publishers.
- Keep `moq`-specific guards verified on hosted runners: shallow-writer refusal (for `Cargo.lock` manifest inheritance) and `MBX_HTTP_RETRIES=6` (for Nightly B2 `503 SlowDown` bursts).

Implementation guidance:
- Pin `kixel-ai/quest`'s `setup-mbx` action by full commit SHA (matching `flake.lock` / latest `kixel-ai/quest` `main`) with `auth: oidc` for hosted workflows (either delegated from the hosted branch of `.github/actions/rust-cache/action.yml` or called directly from hosted workflows while keeping `.github/actions/rust-cache` intact for self-hosted `queue-build.yml`).
- Add `id-token: write` to hosted jobs that invoke `setup-mbx`, remove `MBX_B2_*` secret plumbing and `environment: cache-write` from jobs that only needed mbx credentials, and keep `environment: cache-write` intact on `.github/workflows/cache.yml` and `.github/workflows/release-nix.yml` (and any other job using `NIX_SIGNING_KEY` / `NIX_B2_*`).
- Update [mbx-b2-verify](/quest/m3/ci/mbx-b2-verify.md) to reflect the shared OIDC bucket if it still references `mbx-moq-dev`.

Public API: none. Wire: none.

## Closes

- [#11088](https://github.com/moq-dev/moq/issues/11088)

## Related

- [Verify mbx B2 cache metrics](/quest/m3/ci/mbx-b2-verify.md) - updates bucket target once switched to OIDC
