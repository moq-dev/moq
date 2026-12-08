# [S] Complete external FFI publisher cutover and archive UniFFI forks

## Goal

Configure the GitHub environments and trusted publishers (`swift-mirror`, `pub`, PyPI) required by the `rust2` FFI release workflow, update remaining quest references to the UniFFI forks, and archive the three `kixelated/uniffi-*` repositories.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ separate manual/external repository and publisher cutover steps from in-repo code and workflow PRs.

Steps:
- Create the `swift-mirror` GitHub environment (holding `moq-bot` App credentials, deployable only from `moq-ffi-v*` tags) and the `pub` GitHub environment (deployable only from `moq-ffi-v*` tags).
- Update `moq-ffi`'s PyPI trusted publisher to the new `release.yml` workflow (replacing `release-py-ffi.yml`).
- Point `moq_ffi`'s pub.dev automated publishing at the `pub` environment (tag pattern `moq-ffi-v{{version}}`).
- Update [Generated C bindings](/quest/m3/c/README.md) (and any remaining docs/quests naming `kixelated/uniffi-*`) to point at `kixel-ai/rust2`.
- Archive the three `kixelated/uniffi-*` forks (`uniffi-rs`, `uniffi-bindgen-go`, `uniffi-dart`) once the first `rust2-ffi` release succeeds.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): configure `swift-mirror` and `pub` GitHub environments, switch PyPI and pub.dev trusted publishers (an agent can drive signed-in Chrome for pub.dev/PyPI if offered), and archive the three `kixelated/uniffi-*` forks once [release-workflows](/quest/m3/ffi-exporter/release-workflows.md) ships (verify: environments exist, publishers point to `release.yml`, and the three forks are archived).

## Required

- [Replace FFI release workflows](/quest/m3/ffi-exporter/release-workflows.md) - lands the `package.py init` `release.yml` workflow these external publishers point to
