# [S] Caller-selectable AES-128/192/256 key length in moq-srt and moq-cli

## Goal

An encrypted `moq-srt` caller can choose AES-128, AES-192, or AES-256 (default AES-128) via `Encryption` config in `moq-srt` and `--pbkeylen` / `MOQ_SRT_PBKEYLEN` or URL query `pbkeylen=16|24|32` in `moq-cli`, verified against `libsrt` at 24 and 32 bytes in both push and pull directions.

Non-goals: listener minimum key length enforcement (handled in `listener-min-key-size.md` once upstream `kodecs-srt` supports handshake rejection).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12395](https://github.com/moq-dev/moq/issues/12395)):
- ✅ Plan caller-selectable AES-128/192/256 plus listener minimum key size enforcement, split so caller selection lands first without blocking on upstream `kodecs-srt` (rejected: caller-only; URL-only; closing).
- ✅ Nest `key_size` alongside `Passphrase` in an `Encryption` config struct in `moq-srt`, and expose `--pbkeylen` / `MOQ_SRT_PBKEYLEN` in `moq-cli` alongside URL query `pbkeylen=16|24|32` (default AES-128).

Guidance:

1. **Additive `moq-srt` API (`phase = "additive"`, `rs/moq-srt/src/passphrase.rs`, `server.rs`, `dial.rs`, `lib.rs`)**:
   - Define our own `KeySize` enum (`Aes128`, `Aes192`, `Aes256`, `#[non_exhaustive]`, `Default` = `Aes128`; do not re-export `kodecs_srt::options::KeySize` per `rs/AGENTS.md`) and `#[non_exhaustive]` `Encryption` struct holding `pub passphrase: Passphrase` and `pub key_size: KeySize` (with `Encryption::new(passphrase: Passphrase)` defaulting to `KeySize::Aes128`).
   - Add `pub encryption: Option<Encryption>` to `Import` and `Export` alongside existing `pub passphrase: Option<Passphrase>`, deprecating `passphrase` for removal in `0.23` so `0.22.x` stays semver-compatible. Fail loudly if both `encryption` and `passphrase` are set on the same `Import`/`Export`, and reject a non-default `KeySize` (`Aes192`/`Aes256`) on listener `Publish::accept` / `Play::accept` / `handshake` until `listener-min-key-size.md` lands (never silently admit weaker callers when a listener asked for AES-192/256).
   - In `Client::call` (`rs/moq-srt/src/dial.rs`), map `encryption.key_size` onto `options.encryption.key_size` instead of hardcoding `KeySize::AES128`, and log the negotiated key length.
2. **`moq-cli` flags and URL parsing (`rs/moq-cli/src/srt.rs`, `rs/moq-cli/src/srt/test.rs`)**:
   - Add `--pbkeylen` (env `MOQ_SRT_PBKEYLEN`, accepting `16`, `24`, `32`) and parse `pbkeylen=16|24|32` from `--connect` URL queries, defaulting to `16` (AES-128).
   - Mirror `resolve_passphrase`: reject duplicate/conflicting `pbkeylen` sources and invalid values loudly, and refuse `--pbkeylen` / `pbkeylen=` when no passphrase is configured (fail loud instead of silently ignoring).
   - In `--listen` mode, refuse `--pbkeylen` / `MOQ_SRT_PBKEYLEN` cleanly until `listener-min-key-size.md` lands (or note it is caller-only until then; never silently accept and ignore it).
3. **Tests (`rs/moq-srt/src/dial/libsrt.rs`, `rs/moq-cli/src/srt/test.rs`)**:
   - Extend the `libsrt` interop tests in `rs/moq-srt/src/dial/libsrt.rs` to test `pbkeylen=24` and `pbkeylen=32` in both push and pull directions, asserting the negotiated key length matches.
   - Add CLI unit tests for `--pbkeylen`, `MOQ_SRT_PBKEYLEN`, URL `pbkeylen=`, conflicts, invalid values, and missing passphrase.

Public API: additive (`moq_srt::Encryption`, `moq_srt::KeySize`, `Import::encryption`, `Export::encryption`, deprecation of `Import::passphrase`/`Export::passphrase`, additive CLI `--pbkeylen` / `MOQ_SRT_PBKEYLEN` / `pbkeylen=`). Wire: standard SRT KM key length negotiation.

## Related

- [Listener minimum AES key length enforcement](/quest/0.22.x/srt-encryption-key-size/listener-min-key-size.md) - adds listener enforcement once upstream `kodecs-srt` lands
- [#12395](https://github.com/moq-dev/moq/issues/12395) - closed by `listener-min-key-size.md` once both halves land
