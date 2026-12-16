# [S] Account for jpeg-encoder's IJG license in deny.toml and binary distributions

## Goal

Allow `jpeg-encoder`'s `IJG` license term via a crate-scoped exception in `deny.toml`, ship `LICENSE-IJG` alongside `LICENSE-OPUS` in every binary and package distribution that links `moq-video` (guarded by a drift check wired into `just ci`), keep `moq-video`'s thumbnail public API unchanged, and pass `just rs audit` (`cargo deny check`).

## Plan

Caused by [moq-dev/moq#11875](https://github.com/moq-dev/moq/pull/11875), which added `jpeg-encoder = "0.7.1"` unconditionally to `rs/moq-video/Cargo.toml:135`. Its manifest declares `(MIT OR Apache-2.0) AND IJG`, which `just rs bans` does not check but `just rs audit` (`cargo deny check --show-stats`, `rs/justfile:251-252`) rejects.

Decision: ✅ Allow `IJG` for `jpeg-encoder` in `deny.toml`, ship `LICENSE-IJG` alongside `LICENSE-OPUS` in binary distributions (with a drift check), and pass `just rs audit` (rejected: replacing `jpeg-encoder` with an Apache-2.0/MIT pure-Rust encoder; dropping JPEG thumbnails and keeping PNG only).

- Add a crate-scoped exception `{ name = "jpeg-encoder", allow = ["IJG"] }` to `[licenses]` `exceptions` in `deny.toml` (beside `epaint_default_fonts` at `deny.toml:73`) rather than allowing `IJG` globally.
- Add `LICENSE-IJG` at the repository root copied from the resolved `jpeg-encoder` crate's `LICENSE-IJG`, and generalize `sh/opus-license.sh` to check both `kodecs-opus` (`LICENSE` -> `LICENSE-OPUS`) and `jpeg-encoder` (`LICENSE-IJG` -> `LICENSE-IJG`) in one `cargo metadata` call (or add a sibling script). Include `LICENSE-IJG` in the `sh/dispatch.sh:309` trigger pattern (and stub any new script in `sh/dispatch-query.test.py:77`) so `just ci` catches drift when either `LICENSE-IJG` or `Cargo.lock` changes (`quest.toml` does not cache `opus_license`, so no `quest.toml` change is needed unless a separate tooling test is added).
- Ship `LICENSE-IJG` alongside `LICENSE-OPUS` in every binary/package distribution that links `moq-video` (`libmoq`, `moq-ffi`, and `moq-boy`; `moq-gst` does not depend on `moq-video`, and released `moq-cli` builds do not enable `capture`, `transcode`, or `play`):
  - `pyproject.toml:15` (`license-files`)
  - `nix/overlay.nix:87-95` (`moq-boy`, exported at `flake.nix:585` and published by `sh/gh/cache-runtime.sh:17-18`, installing `LICENSE-IJG` via `rootAttrs.postInstall`)
  - `nix/overlay.nix:116` (`libmoq`)
  - `rs/libmoq/build.sh:136`
  - `sh/kt/package.sh:88` (and fixture in `sh/kt/gradle.test.py:39`)
  - `sh/swift/package-ffi.sh:164-165,181` (`MoqFFI.xcframework.zip` and Swift package staging)
  - `sh/go/package-ffi.sh:117`
  - `c/moq/build.sh:74`
  - `cpp/moq/build.sh:73` and `sh/cpp/ffi.py:50`
- Keep `moq-video`'s `thumbnail` public API (`rs/moq-video/src/thumbnail.rs`) unchanged (no breaking feature gate).
- Verify with `just rs audit` (full `cargo deny check`), confirm the drift check fails when `LICENSE-IJG` diverges from the resolved crate's `LICENSE-IJG`, and run `just ci`.

Public API: none. Wire: none.

## Closes

- [#11999](https://github.com/moq-dev/moq/issues/11999)

## Related

- [Native artifacts ship every linked dependency's license notice](/quest/0.22.0/third-party-notices.md) - supersedes hand-kept per-crate license copies once generated notices land
