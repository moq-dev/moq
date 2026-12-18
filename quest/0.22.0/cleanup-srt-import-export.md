# [S] Clean up moq-srt Import/Export API

## Goal

`moq-srt` replaces the unpublished parallel `Import::passthrough: bool` flag with an explicit TS ingest mode enum (deprecating `Import::program` for `0.23`), introduces `moq_srt::Encryption { passphrase, key_size }` + `moq_srt::KeySize` (deprecating `Import::passphrase` and `Export::passphrase` for `0.23`), and makes `Published::serve` / `Played::serve` fail loudly instead of silently ignoring encryption fields on `Import` / `Export`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ clean up `moq-srt`'s unpublished `Import`/`Export` additions from [moq-dev/moq#11423](https://github.com/moq-dev/moq/pull/11423), [moq-dev/moq#11804](https://github.com/moq-dev/moq/pull/11804), and [moq-dev/moq#11905](https://github.com/moq-dev/moq/pull/11905) before `0.22.1` (rejected: leaving `passthrough: bool` beside `program`, leaving `serve()` silently ignoring encryption, or waiting for `0.22.x` to add `Encryption`).

Note on `0.22.0` compatibility: `Import::program`, `Import::passphrase`, and `Export::passphrase` already shipped in `0.22.0`, so they must remain present (marked `#[deprecated]`) until `0.23` so `just api-diff --deny` passes.

Steps:
- **Mode enum replacing unpublished `Import::passthrough`** (`rs/moq-srt/src/server.rs`, `lib.rs`):
  - Replace unpublished `Import::passthrough: bool` (and `Export::passthrough: bool` if symmetric, or keep `Export::passthrough` if `Export` has no `program`; check `Export` fields carefully) with an explicit `#[non_exhaustive]` enum (for example `ImportMode::{Semantic(Option<Program>), Passthrough}` on `pub mode: Option<ImportMode>` or `pub mode: ImportMode` defaulting to `Semantic(None)`), deprecating `Import::program` for removal in `0.23`.
  - Reject setting both `Import::mode` (non-default) and deprecated `Import::program` loudly, and drop `Error::ProgramWithPassthrough` (unpublished) in favor of a clear conflict error if needed.
- **`Encryption` and `KeySize`** (`rs/moq-srt/src/passphrase.rs`, `server.rs`, `dial.rs`, `lib.rs`):
  - Define our own `#[non_exhaustive]` `KeySize` enum (`Aes128`, `Aes192`, `Aes256`, `Default` = `Aes128`; never re-export `kodecs_srt::options::KeySize`) and `#[non_exhaustive]` `Encryption` struct (`pub passphrase: Passphrase`, `pub key_size: KeySize`, `Encryption::new(passphrase)`).
  - Add `pub encryption: Option<Encryption>` to `Import` and `Export`, deprecate `Import::passphrase` and `Export::passphrase`, and fail loudly if both `encryption` and `passphrase` are set on the same `Import` / `Export`. (Caller AES-192/256 wiring and CLI `--pbkeylen` stay in `/quest/0.22.x/srt-encryption-key-size/caller-key-size.md`; reject non-`Aes128` key sizes cleanly until that quest lands.)
- **Stop `Published::serve` / `Played::serve` from silently ignoring encryption** (`rs/moq-srt/src/server.rs`):
  - Handshake encryption is already settled during `Publish::handshake` / `Play::handshake`. Either reject `Import`/`Export` passed to `Published::serve` / `Played::serve` when `passphrase` or `encryption` is `Some(...)` (fail loud instead of silent ignore) or accept a dedicated serve config without handshake encryption (checking `moq.pro` `rs/edge/src/srt.rs` which calls `Import::new` + `Published::serve` with `passphrase: None`).
- Verify `just api-diff --deny --changed=origin/release rust` passes cleanly.

Public API: additive (`moq_srt::{Encryption, KeySize}`, `Import::mode`, `Import::encryption`, `Export::encryption`, deprecations of `Import::program`, `Import::passphrase`, `Export::passphrase`; removes unpublished `Import::passthrough`). Wire: none.

## Related

- [Caller-selectable AES-128/192/256 key length in moq-srt and moq-cli](/quest/0.22.x/srt-encryption-key-size/caller-key-size.md) - wires `KeySize::Aes192`/`Aes256` in `Client::call` and CLI `--pbkeylen`
- [Drop deprecated moq-srt Import::program and passphrase fields](/quest/0.23/srt-drop-deprecated-program.md) - removes the deprecated `0.22.0` fields in `0.23`
