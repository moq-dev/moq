# [S] moq-srt encrypts a connection with a per-connection passphrase

## Goal

An embedder can encrypt each `moq-srt` connection with a passphrase it picks
for that connection, from the stream id, before the handshake completes, so
a relay can admit an SRT stream by an opaque id plus a secret passphrase. A
caller with the wrong passphrase, or none, is refused during the handshake,
and plaintext connections are unchanged. Non-goal: one listener-wide
passphrase on `Config`, which can't vary per stream.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10148](https://github.com/moq-dev/moq/issues/10148)): ✅ keep the goal, and
keep encryption in the [SRT fork](https://github.com/moq-dev/moq/pull/10185) (rejected: dropping
the passphrase; the fork's earlier trim, which deleted encryption).

Resume from branch `feat/srt-passphrase` (closed draft
[moq-dev/moq#10127](https://github.com/moq-dev/moq/pull/10127)): the code
and tests are written and only `/quest-review` is missing. Merge `main` into
it, drop its `quest/m3/srt-fork.md` edit (this import made it), and review.
If [SRT handshake panics](/quest/m1/srt-handshake-panics.md) or the
[SRT fork](https://github.com/moq-dev/moq/pull/10185) landed first, port the keying onto `kodecs-srt` and its
private driver instead, add no `srt-protocol` dependency, and drop the
listener guards the fork makes redundant: `kodecs-srt` refuses every key
material mismatch itself, keys at the caller's size, and takes a connection's
passphrase in `AccessControlResponse::Accepted`, which the driver's
`Incoming::accept` passes as `None` today. Its shape:

- `moq_srt::Passphrase`, validated to SRT's 10 to 79 bytes, whose `Debug`
  hides the text.
- `Import::passphrase` and `Export::passphrase` (default `None`) key the
  connection; `Publish::accept` and `Play::accept` hand them to srt-tokio's
  per-connection `KeySettings`, and `Client::pull` and `Client::publish`
  encrypt their call with the same fields.
- The listener keys at the size the caller advertised, since srt-protocol
  panics on a mismatch. A caller advertising none (libsrt without
  `pbkeylen`) wraps AES-128 keys, which `KeySize::Unspecified` unwraps.
- An encrypted caller that advertises its key size but is accepted without a
  passphrase is refused with `Unsecure` and `Error::Encrypted`, since
  srt-protocol would otherwise panic and take the listener down. One that
  advertises no size still reaches that panic;
  [SRT handshake panics](/quest/m1/srt-handshake-panics.md) owns it.
- `srt-protocol` moves from a dev-dependency to a dependency, for
  `KeySettings`, which srt-tokio does not re-export.

Audit note for the review: `Passphrase::key_settings` re-validates text the
type already bounds and so returns an `InvalidPassphrase` that can't happen.
srt-protocol's own `Passphrase` checks the same 10 to 79 bytes, so holding
it, converted once at construction, makes `key_settings` infallible.

Public API: additive. New `moq_srt::Passphrase`, `Import::passphrase`,
`Export::passphrase`, and `Error::{InvalidPassphrase, Encrypted}`; both
structs and `Error` are `#[non_exhaustive]`. Wire: none.

## Closes

- [#10148](https://github.com/moq-dev/moq/issues/10148)

## Related

- [SRT handshake panics](/quest/m1/srt-handshake-panics.md) - turns the panic this can't reach into a refusal
- [kodecs-srt](https://github.com/moq-dev/kodecs/tree/main/kodecs-srt) - keeps the encryption this uses
