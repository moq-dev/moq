# [S] Complete external FFI publisher cutover and archive UniFFI forks

## Goal

Configure the GitHub environments and trusted publishers (`swift-mirror`, `pub`, PyPI) required by the `rust2` FFI release workflow, update remaining quest references to the UniFFI forks, and archive all four `kixelated/uniffi-*` repositories (`uniffi-rs`, `uniffi-bindgen-go`, `uniffi-bindgen-cpp`, `uniffi-dart`).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ separate manual/external repository and publisher cutover steps from in-repo code and workflow PRs.

Steps:
- Create the `swift-mirror` GitHub environment (holding `moq-bot` App credentials, deployable only from `moq-ffi-v*` tags) and the `pub` GitHub environment (deployable only from `moq-ffi-v*` tags).
- Update `moq-ffi`'s PyPI trusted publisher to the new `release.yml` workflow (replacing `release-py-ffi.yml`).
- Point `moq_ffi`'s pub.dev automated publishing at the `pub` environment (tag pattern `moq-ffi-v{{version}}`).
- Update [Generated C bindings](/quest/m3/c/README.md) (and any remaining docs/quests naming `kixelated/uniffi-*`) to point at `kixel-ai/rust2`.
- Archive all four `kixelated/uniffi-*` forks (`uniffi-rs`, `uniffi-bindgen-go`, `uniffi-bindgen-cpp`, `uniffi-dart`) once the first `rust2-ffi` release succeeds (`uniffi-bindgen-cpp` generated both C and C++ bindings and is no longer needed once `rust2-ffi` takes over).

Public API: none. Wire: none.

## Waiting

- Maintainer (action): configure `swift-mirror` and `pub` GitHub environments, switch PyPI and pub.dev trusted publishers (an agent can drive signed-in Chrome for pub.dev/PyPI if offered), and archive all four `kixelated/uniffi-*` forks (`uniffi-rs`, `uniffi-bindgen-go`, `uniffi-bindgen-cpp`, `uniffi-dart`) once [switch-bindings](/quest/m3/ffi-exporter/switch-bindings.md) ships (verify: environments exist, publishers point to `release.yml`, and all four forks are archived).

## Required

- [Switch bindings and release workflows to rust2-ffi](/quest/m3/ffi-exporter/switch-bindings.md) - lands the `rust2-ffi` switch and `package.py init` `release.yml` workflow these external publishers point to
