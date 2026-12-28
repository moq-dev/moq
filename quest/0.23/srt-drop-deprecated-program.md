# [S] Clean up moq-srt deprecated fields, handshake naming, and deprecated conflict errors

## Goal

Finish `moq-srt`'s `0.23.0` public API cleanup in one pass:

1. Remove `#[deprecated]` `moq_srt::Import::program`, `Import::passphrase`, and `Export::passphrase` (superseded by `Import::mode` and `Import::encryption` / `Export::encryption`), along with the deprecated-field conflict checks and error variants that existed only to guard against setting both old and new fields.
2. Rename `handshake_encryption` to `handshake` (replacing the deprecated `handshake(passphrase)` method).
3. Keep `Error::EncryptionOnServe` and its checks in `Published::serve` (`rs/moq-srt/src/server.rs:597`) and `Played::serve` (`rs/moq-srt/src/server.rs:710`) intact (unless `serve` is changed to take a post-handshake type that cannot carry `encryption`), because `Import` and `Export` still have a public `encryption` field and removing `EncryptionOnServe` without removing that field from `serve` would silently allow plaintext sessions when a caller sets `import.encryption` after `handshake(None)`.

## Plan

Decided 2026-12-18 (`0.22.x` audit) and expanded 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ combine removing `Import::{program, passphrase}` and `Export::passphrase` with renaming `handshake_encryption` -> `handshake` and deleting unreachable deprecated-field conflict error variants into one clean `moq-srt` `0.23.0` breaking PR, while preserving the `Error::EncryptionOnServe` safety guard (or making encryption unrepresentable on post-handshake `serve`).

Steps:

- Delete `Import::program`, `Import::passphrase`, `Export::passphrase`, and any conflict checks/error variants that existed solely to guard setting both old and new fields (such as `program` vs `mode` or `passphrase` vs `encryption`).
- Delete deprecated `Publish::handshake` / `Play::handshake` (taking `Option<&Passphrase>`) and rename `handshake_encryption` -> `handshake` (taking `Option<&Encryption>`).
- Keep `Error::EncryptionOnServe` and its abort-and-error checks in `Published::serve` and `Played::serve` (updated to check `import.encryption.is_some()` / `export.encryption.is_some()`, preserving `server/test.rs:1302`), OR split encryption off the `serve` input type so passing encryption to `serve` is a compile error. Never delete the runtime check while `serve` accepts a struct carrying `encryption`.
- Update in-repo callers/tests (`moq-cli`, `moq-srt` tests), mark the PR title with `!`, document every breaking change under `## Impact` for `MIGRATE.md`, and run `just check` and `just api-diff`.

Public API: breaking in `moq-srt` (removes `Import::{program, passphrase}`, `Export::passphrase`, and deprecated-field conflict errors; renames `handshake_encryption` -> `handshake`). Wire: none.

## Related

- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling `0.23` deprecation sweep
