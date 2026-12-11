# [M] Extract OBS plugin into moq-dev/obs

## Goal

Remove the OBS Studio plugin (`cpp/obs/`, or `obs/` after [sdk-directory-and-manifest](/quest/0.22.0/repo-layout/sdk-directory-and-manifest.md)), `sh/obs/`, `.github/workflows/obs.yml`, OBS packaging jobs in `.github/workflows/release-cpp.yml`, and OBS-only Nix dependencies (`obs-headers`, `obs-linked-version`, `simde`, `qt6.qtbase`, `gersemi`, `legacyPackages.obs`) from `moq` once `moq-dev/obs` (unarchived and combining `moq-dev/moq-ingest` as the server side for OBS -> RTMP -> MoQ alongside the OBS plugin) builds and releases the plugin against published `moq-cpp` archives.

Non-goals: removing `@moq/obs` (`js/obs/`, the browser-side OBS WebSocket setup package); changing the `moq-cpp` or `moq-ffi` public API; upstreaming native MoQ output into `obs-studio` (tracked separately in [obs-studio](/quest/m5/obs-studio/README.md)).

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ unarchive `moq-dev/obs` and combine `cpp/obs/` with `moq-dev/moq-ingest` (the server side for OBS -> RTMP -> MoQ) inside `moq-dev/obs` after `cpp-release` publishes `moq-cpp` archives (rejected: creating `moq-dev/ingest`; keeping `moq-ingest` separate from `moq-dev/obs`; keeping the OBS plugin in `moq` permanently).

Steps:

- Confirm `moq-dev/obs` has adopted both `moq-dev/moq-ingest` and the OBS plugin ([moq-dev/moq-ingest#3](https://github.com/moq-dev/moq-ingest/issues/3)), builds against published `cpp-v*` (`moq-cpp`) archives on Linux, macOS, and Windows, and passes unit tests and release dry-runs.
- Update `@moq/obs` (`js/obs/src/obs.ts`, its tests, and docs): repoint the missing-plugin diagnostic from `moq-dev/moq` to `moq-dev/obs`'s install/release page for current downloads and OBS version requirements instead of keeping an unvalidated `PLUGIN_OBS` pin after `sh/obs/check.sh` is deleted.
- Delete `obs/` (or `cpp/obs/`), `sh/obs/`, `.github/workflows/obs.yml`, and the OBS build/release jobs from `.github/workflows/release-cpp.yml` and `.github/workflows/nightly.yml`.
- Remove `obs-headers`, `obs-linked-version`, `obsDeps`, and `legacyPackages.obs` from `flake.nix` (keeping `clang-tools` if `sdk/c` and `sdk/cpp` still format with `clang-format`), and remove `obs` / `obs_compile` modules from `sh/dispatch.sh` / `quest.toml` and `mod obs` from `justfile`.
- Remove `"obs"` from `sh/version.py` / `sdk/manifest.toml` and update `RELEASE.md`, `doc/bin/obs.md`, and `doc/setup/repository.md` to point to `moq-dev/obs`.
- Verify with `just ci` and `nix flake check`.

Public API: none in `moq` (the OBS plugin's release tags move to `moq-dev/obs`). Wire: none.

## Waiting

- Maintainer (action): unarchive `moq-dev/obs` (with release permissions) to host both the OBS plugin and `moq-ingest`; verify with `gh repo view moq-dev/obs --json isArchived --jq .isArchived` returning `false`.
- moq-dev/moq: [First C++ package release](/quest/m3/release/cpp-release.md) publishes `cpp-v*` (`moq-cpp`) release archives for all four targets; verify with `gh release list --repo moq-dev/moq | grep cpp-v`.
- moq-dev/moq-ingest: [moq-dev/moq-ingest#3](https://github.com/moq-dev/moq-ingest/issues/3) adopts `moq-ingest` and the OBS plugin into `moq-dev/obs` building against published `moq-cpp` archives with green CI across Linux, macOS, and Windows; verify once that issue is closed.

## Related

- [First C++ package release](/quest/m3/release/cpp-release.md) - publishes the `moq-cpp` archives the extracted OBS plugin consumes
- [Collapse language bindings under sdk/ with a shared sdk/manifest.toml](/quest/0.22.0/repo-layout/sdk-directory-and-manifest.md) - decouples `cpp/obs/` from `sdk/cpp/` ahead of extraction
- [OBS native codecs](/quest/m3/obs-moq-video/README.md) - active OBS codec work to coordinate or migrate with the extraction
- [MoQ in obs-studio](/quest/m5/obs-studio/README.md) - longer-term upstreaming of MoQ output into obs-studio
