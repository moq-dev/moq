# [XS] Add moq auth public subcommand to derive public JWK

## Goal

Add `moq auth public --key <path|->` (with optional `--out <path|->` defaulting to stdout) to `rs/moq-cli`, reusing `read_key` and `moq_auth::Key::public()`, to derive and output the public JWK from an existing private key while failing clearly on symmetric keys, with CLI tests and docs.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12518](https://github.com/moq-dev/moq/issues/12518)):

- ✅ Plan `moq auth public --key <path|->` with optional `--out` defaulting to stdout (rejected: inline stdout-only fix; closing).

Steps:

- In `rs/moq-cli/src/auth.rs`: add `Command::Public { key: PathBuf, out: Option<PathBuf> }` accepting `-` for stdin on `--key` and `-` (or omitted, defaulting to stdout) on `--out`.
- Reuse `read_key` (`rs/moq-cli/src/auth.rs:939`) and `moq_auth::Key::public()` (`rs/moq-auth/src/key.rs:480`), failing loudly with a clear message on symmetric (`HS*`) keys and writing the public JWK via the existing key-output helper while refusing `--out` aliasing `--key` (via `Output::is` / `same_file`, as `Command::Generate` does at `rs/moq-cli/src/auth.rs:79-88`) so the private key cannot be overwritten.
- Add CLI tests in `rs/moq-cli` covering file and stdin (`-`) input, stdout and `--out <path>` output, token verification using the derived public key, refusing `--out` pointing at `--key`, and clear error reporting on symmetric keys.
- Document `moq auth public` alongside `moq auth generate` in `doc/bin/cli.md`.

Public API: additive CLI subcommand `moq auth public`. Wire: none.

## Closes

- [#12518](https://github.com/moq-dev/moq/issues/12518)
