# [S] Warm moq-shaper Nix cache roots on x86_64 and aarch64 Linux

## Goal

`moq-shaper` and its dependency root substitute cleanly from `nix-ci-moq-dev` alongside `moq` and `moq-relay` on both `x86_64-linux` and `aarch64-linux`.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12634](https://github.com/moq-dev/moq/issues/12634)): ✅ warm `moq-shaper` and its dependency root on both `x86_64-linux` and `aarch64-linux` (rejected: `x86_64-linux` only; closing to warm in `moq-dev/bench`).

- Add `.#moq-shaper.deps` and `.#moq-shaper` to `sh/gh/cache-runtime.sh` alongside `moq-relay`, `moq`, and `moq-boy`.
- Parameterize the cache root name in `sh/gh/cache-runtime.sh` by `system=$(nix eval --impure --raw --expr builtins.currentSystem)` as `runtime-$system` (matching `sh/gh/cache.sh`'s `dev-$system`) instead of hardcoding `runtime-x86_64-linux`, and scope `just infra nix refresh` (`infra/nix/justfile:83-116`) to the runner's own root so a missing object in one runner's root cannot fail the other runner's refresh.
- Add `ubuntu-24.04-arm` to `.github/workflows/cache.yml`'s `runtime` job via a runner matrix (`ubuntu-24.04`, `ubuntu-24.04-arm`) with `strategy.fail-fast: false` and a per-runner concurrency group (`cache-runtime-${{ matrix.runner }}-${{ github.ref }}`) so the two architectures publish independently while keeping write credentials scoped to the `cache-write` environment on `refs/heads/main`.
- Update `just gh cache-rev` (`.github/justfile:12-21`) and `sh/gh/cache.test.ts` so Smoke (`.github/workflows/smoke.yml:218`) pins to the newest `main` push run whose `ubuntu-24.04` job succeeded rather than whole-workflow `--status success`, ensuring an `ubuntu-24.04-arm` cold-build failure, timeout, or pending-run replacement never cancels or invalidates x86_64's Smoke pin.
- Verify `nix build .#moq-shaper.deps .#moq-shaper` succeeds and confirm a fresh consumer with the flake cache configuration enabled can substitute `moq-shaper` once cached.

Public API: none. Wire: none.

## Closes

- [#12634](https://github.com/moq-dev/moq/issues/12634)

## Related

- [moq-dev/moq#12631](https://github.com/moq-dev/moq/pull/12631) - added the `moq-shaper` Nix package output
- [moq-dev/bench#18](https://github.com/moq-dev/bench/pull/18) - benchmark dev-shell consumer hitting cold `moq-shaper` builds
