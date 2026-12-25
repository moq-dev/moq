# [S] Disable default-features on macOS objc2-* crates in moq-video, moq-audio, and moq-mux

## Goal

Set `default-features = false` and list only the used Apple framework class features on every remaining `objc2-*` dependency in root `Cargo.toml`, `rs/moq-video/Cargo.toml`, `rs/moq-audio/Cargo.toml`, and `rs/moq-mux/Cargo.toml`, matching the already-trimmed `objc2-replay-kit`, `objc2-ui-kit`, `objc2-app-kit`, and `objc2-audio-toolbox` entries and eliminating hundreds of unused Objective-C framework bindings from macOS and iOS builds.

Non-goals: changing runtime behavior, macOS/iOS public APIs, or `objc2` crate major versions.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ trim `objc2-*` default features as a patch-safe `0.22.0/dep-trim` quest without changing any public APIs or runtime behavior.

Verified state on `main`:
- Root `Cargo.toml:189-192` leaves default features enabled on `objc2-av-foundation`, `objc2-core-media`, `objc2-foundation`, and `objc2-screen-capture-kit`.
- `rs/moq-video/Cargo.toml:180-187,296-299` leaves default features enabled on `objc2-core-foundation`, `objc2-core-media`, `objc2-core-video`, `objc2-metal`, `objc2-video-toolbox`, `objc2-core-graphics`, `objc2-av-foundation`, `objc2-foundation`, and `objc2-screen-capture-kit`.
- `rs/moq-audio/Cargo.toml:147,158-169` leaves default features enabled on `objc2-core-audio-types`, `objc2-av-foundation`, `objc2-core-media`, `objc2-foundation`, and `objc2-screen-capture-kit`.
- `rs/moq-mux/Cargo.toml:84-86` uses workspace `objc2-av-foundation` and `objc2-foundation` in macOS `[dev-dependencies]`.

Steps:

1. In root `Cargo.toml:189-192`, add `default-features = false` to `objc2-av-foundation`, `objc2-core-media`, `objc2-foundation`, and `objc2-screen-capture-kit`.
2. In `rs/moq-video/Cargo.toml`, `rs/moq-audio/Cargo.toml`, and `rs/moq-mux/Cargo.toml` (macOS dev-deps), set `default-features = false` on every remaining `objc2-*` crate (`objc2-core-foundation`, `objc2-core-media`, `objc2-core-video`, `objc2-metal`, `objc2-video-toolbox`, `objc2-core-graphics`, `objc2-core-audio-types`, `objc2-av-foundation`, `objc2-foundation`, `objc2-screen-capture-kit`) and enumerate only the framework class/type features actually referenced by each crate's macOS and iOS targets (including `render`, `capture`, and test targets).
3. Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml` (`cargo hakari generate`), and `rs/Cargo.nix` (`just rs cargo-nix`), confirming `rs/workspace-hack/Cargo.toml` no longer turns all default features back on for those `objc2-*` crates, and report the before/after enabled feature count in the PR body.
4. Verify on macOS across default features, `--all-features`, `--no-default-features`, `--all-targets` (`moq-video`, `moq-audio`, `moq-mux`, `moq-cli`, `moq-ffi`), iOS cross-check if installed, `just rs macos`, `just api-diff --deny --changed=origin/main`, and `just ci`.

Public API: none. Wire: none.

## Hosts

- macos - needs Apple targets to verify every explicit `objc2-*` framework feature list compiles across default, `capture`, `render`, and test targets

## Closes

- [#14049](https://github.com/moq-dev/moq/issues/14049)

## Related

- [Split moq-video capture into capture-camera and capture-screen features](/quest/0.22.x/video-split-capture-features.md) - pairs with macOS/iOS capture feature hygiene
