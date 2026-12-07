# [S] Provide an opt-in Android NDK Nix dev shell for local cross-compile and clippy

## Goal

An opt-in Linux Nix dev shell (`nix develop .#android`) provides the pinned Android NDK, `rust-std` for `aarch64-linux-android`, and `cargo-ndk` (with `android_sdk.accept_license = true` isolated to that shell) so Linux agents can run `just rs android` (cross-compile and clippy) locally without waiting on Nightly.

Non-goals: adding Android SDK blobs to the default dev shell, supporting macOS, or packaging an Android emulator system image in Nix (emulator testing stays in `.github/workflows/android.yml`).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10896](https://github.com/moq-dev/moq/issues/10896).

Decided 2026-12-06 (maintainer, `/quest-import` of [#10896](https://github.com/moq-dev/moq/issues/10896)): ✅ accept `android_sdk.accept_license = true` inside an opt-in `.#android` dev shell with NDK and `cargo-ndk` only, keeping emulator runs in CI (rejected: packaging the x86_64 emulator system image in Nix; dropping `#10896`).

Verified on `main`: `flake.nix:615-685` has no Android shell and `rs/justfile:246-274` documents that `just rs android` needs an NDK the dev shell lacks. Note that `.github/workflows/android.yml` relies on the runner's preinstalled NDK and separately installs the `aarch64-linux-android` Rust target, so the Nix shell must provide both.

Steps:
- Add an opt-in `devShells.android` in `flake.nix` (Linux-only, instantiating nixpkgs with `android_sdk.accept_license = true` isolated to that shell so default `flake.nix` eval stays clean) supplying an explicitly pinned NDK version, `rust-std` for `aarch64-linux-android`, `cargo-ndk`, and `ANDROID_NDK_HOME`.
- Verify an agent on a Linux host runs `nix develop .#android -c just rs android` end-to-end and document it in `rs/justfile` / `doc/setup/`.

Public API: none. Wire: none.

## Closes

- [#10896](https://github.com/moq-dev/moq/issues/10896)

## Related

- [Clippy runs on the Android target](/quest/m3/ci/android-clippy.md) - adds Android clippy to `just rs android`
