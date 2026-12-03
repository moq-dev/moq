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
and tests are written against srt-tokio. Merge `main` into it, drop its
`quest/m3/srt-fork.md` edit, and port the keying onto `kodecs-srt` and
moq-srt's driver (`rs/moq-srt/src/srt.rs`), which
[moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) introduced.
Add no `srt-protocol` dependency, and drop the branch's listener guards:
`kodecs-srt` refuses every key material mismatch itself (`Unsecure`), keys
at the caller's size, and takes a connection's passphrase in
`AccessControlResponse::Accepted`, which `Incoming::accept` passes as `None`
today. Its shape:

- `moq_srt::Passphrase`, validated to SRT's 10 to 79 bytes, whose `Debug`
  hides the text. Hold `kodecs-srt`'s own passphrase type, converted once at
  construction, so handing it to the driver is infallible.
- `Import::passphrase` and `Export::passphrase` (default `None`) key the
  connection; `Publish::accept` and `Play::accept` pass them to
  `Incoming::accept`, and `Client::pull` and `Client::publish` encrypt their
  call with the same fields.

Public API: additive. New `moq_srt::Passphrase`, `Import::passphrase`,
`Export::passphrase`, and `Error::InvalidPassphrase`; both
structs and `Error` are `#[non_exhaustive]`. Wire: none.

## Closes

- [#10148](https://github.com/moq-dev/moq/issues/10148)

## Related

- [kodecs-srt](https://github.com/moq-dev/kodecs/tree/main/kodecs-srt) - keeps the encryption this uses
