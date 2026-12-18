# [S] Enforce listener minimum AES key length in moq-srt and moq-cli

## Goal

An encrypted `moq-srt` listener can require a minimum AES key length (AES-128, AES-192, or AES-256) and refuse weaker callers during the SRT handshake with `Refused`, exposed through `Encryption` in `moq-srt` and `--pbkeylen` / `MOQ_SRT_PBKEYLEN` on `--listen` in `moq-cli`.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12395](https://github.com/moq-dev/moq/issues/12395)): ✅ enforce listener minimum key length alongside caller key-size selection using `Encryption` and `--pbkeylen` / `MOQ_SRT_PBKEYLEN`, coordinated with upstream `kodecs-srt` handshake rejection ([moq-dev/kodecs#359](https://github.com/moq-dev/kodecs/issues/359)).

Guidance:

1. Bump `kodecs-srt` in `Cargo.toml` / `Cargo.lock` once [moq-dev/kodecs#359](https://github.com/moq-dev/kodecs/issues/359) publishes listener minimum key-size enforcement, and run `just rs cargo-nix`.
2. Wire `Encryption::key_size` as the listener minimum key length in `rs/moq-srt/src/server.rs` (`Publish::handshake` / `Play::handshake` additive counterpart or `Encryption` parameter matching `phase = "additive"`, plus `Import::encryption` / `Export::encryption` in `accept`):
   - Default `KeySize::Aes128` continues accepting AES-128/192/256 callers; `Aes192` refuses AES-128; `Aes256` refuses AES-128 and AES-192 during the handshake.
   - Map `kodecs-srt`'s rejection reason cleanly to `moq_srt::Refused`.
3. Enable `--pbkeylen` / `MOQ_SRT_PBKEYLEN` in `moq-cli`'s `--listen` mode (`rs/moq-cli/src/srt.rs`) as the listener's minimum AES key length (still refusing it without a passphrase).
4. Add unit and `libsrt` interop tests (`rs/moq-srt/src/server/test.rs`, `rs/moq-srt/src/dial/libsrt.rs`) confirming an AES-256 listener accepts AES-256 callers and rejects AES-128 and AES-192 callers during handshake without admitting the session.

Public API: additive listener enforcement on `Encryption` and `moq-cli --listen --pbkeylen`. Wire: standard SRT handshake rejection.

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#359](https://github.com/moq-dev/kodecs/issues/359) lands and publishes a `kodecs-srt` release enforcing a listener minimum AES key length during the handshake.

## Required

- [Caller-selectable AES-128/192/256 key length](/quest/0.22.x/srt-encryption-key-size/caller-key-size.md) - introduces `Encryption`, `KeySize`, and `--pbkeylen` / `MOQ_SRT_PBKEYLEN`

## Closes

- [#12395](https://github.com/moq-dev/moq/issues/12395)
