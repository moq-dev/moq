# [S] Test moq-srt passphrase encryption against libsrt and expose it in moq-cli

## Goal

Add `ffmpeg`/`libsrt` interop tests verifying `moq-srt` passphrase encryption end-to-end against real `libsrt` (right and wrong passphrase, with and without explicit `pbkeylen`, in both caller and listener roles), and expose SRT passphrase configuration in `moq-cli` via `--passphrase` (backed by `MOQ_SRT_PASSPHRASE`) plus `?passphrase=` on `--connect` SRT URLs.

Non-goals: adding per-stream-id passphrase lookup tables to `moq-cli` (that remains an embedder `moq-srt` library feature), or changing `moq-srt`'s wire/library API.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10761](https://github.com/moq-dev/moq/issues/10761)):

- ✅ Add `ffmpeg`/`libsrt` passphrase interop tests and expose SRT passphrases in `moq-cli` via `--passphrase` with `env = "MOQ_SRT_PASSPHRASE"` plus `?passphrase=` in `--connect` SRT URLs (redacted via `RedactedUrl`) (rejected: env/file-only with no CLI flag or URL query; dropping the CLI flag and keeping only libsrt tests).
- Require [SRT handshake panics](/quest/m1/srt-handshake-panics.md) first so the `pbkeylen`-less libsrt caller panic is fixed on `kodecs-srt` before adding full encrypted interop tests against `libsrt`.

Guidance:

- **libsrt interop tests:** [moq-dev/moq#10729](https://github.com/moq-dev/moq/pull/10729) tested `moq-srt` passphrases only `srt-tokio` vs `srt-tokio`. Add tests exercising real `libsrt` (via `ffmpeg` or `srt-live-transmit` already available in the dev shell) against `moq-srt` covering:
  - matching passphrase with explicit `pbkeylen` and without `pbkeylen` (libsrt's default AES-128 wrap),
  - wrong passphrase rejected cleanly,
  - missing passphrase on either side rejected cleanly while the listener keeps serving.
- **`moq-cli` (`rs/moq-cli/src/srt.rs`):**
  - Add `--passphrase` on SRT `Args` with `env = "MOQ_SRT_PASSPHRASE"`, parsed into `moq_srt::Passphrase` (enforcing SRT's 10 to 79 byte rule upfront at CLI validation).
  - For `--connect srt://...`, also accept `?passphrase=...` from the URL query (conflict loudly if both `--passphrase` and `?passphrase=` are passed with conflicting values, or fail loud if both are set). Confirm `RedactedUrl` redacts `passphrase` in logs so secrets never print.
  - Wire the passphrase into `Import::passphrase` and `Export::passphrase` in `listen_import`, `listen_export`, `connect_import`, and `connect_export`.
  - Document the flag and env var in `doc/bin/srt.md` and `rs/moq-srt/README.md`, and add CLI arg/redaction tests in `rs/moq-cli`.

Public API: additive (`moq-cli` `--passphrase` flag, `MOQ_SRT_PASSPHRASE` env var, and `srt://...?passphrase=` support; `moq-srt` library API unchanged). Wire: none.

## Required

- [No SRT caller can crash moq-srt's listener](/quest/m1/srt-handshake-panics.md) - fixes the libsrt `pbkeylen`-less handshake panic in `kodecs-srt`

## Closes

- [#10761](https://github.com/moq-dev/moq/issues/10761)

## Related

- [The SRT stack lives in kodecs as kodecs-srt](/quest/m3/srt-fork.md) - trims the forked SRT stack
