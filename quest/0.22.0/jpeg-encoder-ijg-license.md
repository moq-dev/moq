# [S] Allow jpeg-encoder's IJG license in deny.toml

## Goal

Allow `jpeg-encoder`'s `IJG` license term via a crate-scoped exception in `deny.toml`, keep `moq-video`'s thumbnail public API unchanged, and pass `just rs audit` (`cargo deny check`).

## Plan

Caused by [moq-dev/moq#11875](https://github.com/moq-dev/moq/pull/11875), which added `jpeg-encoder = "0.7.1"` unconditionally to `rs/moq-video/Cargo.toml`. Its manifest declares `(MIT OR Apache-2.0) AND IJG`, which `just rs bans` does not check but `just rs audit` (`cargo deny check --show-stats`) rejects.

Decision: ✅ Allow `IJG` for `jpeg-encoder` in `deny.toml` and pass `just rs audit` (rejected: replacing `jpeg-encoder` with an Apache-2.0/MIT pure-Rust encoder; dropping JPEG thumbnails and keeping PNG only).

- Add a crate-scoped exception `{ name = "jpeg-encoder", allow = ["IJG"] }` to `[licenses]` `exceptions` in `deny.toml` (beside `epaint_default_fonts`) rather than allowing `IJG` globally.
- Binary distributions already carry jpeg-encoder's `LICENSE-IJG`: each package step generates its `THIRD-PARTY-NOTICES` with cargo-about from the crates it links, and `about.toml` already accepts `IJG` for jpeg-encoder alone, so no hand-kept copy or drift check is needed.
- Keep `moq-video`'s `thumbnail` public API (`rs/moq-video/src/thumbnail.rs`) unchanged (no breaking feature gate).
- Verify with `just rs audit` (full `cargo deny check`) and `just ci`.

Public API: none. Wire: none.

## Closes

- [#11999](https://github.com/moq-dev/moq/issues/11999)
