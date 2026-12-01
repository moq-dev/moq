# [M] No SRT caller can crash moq-srt's listener

## Goal

Every handshake srt-protocol 0.4.4 panics on is refused instead, with the
caller told why, and the listener keeps serving every other connection.
Today each of these panics srt-tokio's listener task, which stops every
connection on that listener, not just the caller's:

- Key material sent to a listener that accepts the caller without a
  passphrase (`hsv5.rs`, "expected no secrets"). libsrt sends it when a
  caller sets a passphrase without `pbkeylen`, advertising no key size, so
  `moq-srt` cannot tell that caller from a plaintext one before the panic.
  Reachable on `main` by any caller, whatever the embedder decides.
- A key material response in place of a request ("Expected kmreq"), or with
  no passphrase ("expected no secrets" again).
- A key size other than the advertised one ("Key size mismatch"), once a
  listener keys with a passphrase.
- A handshake config extension other than a stream id
  (`packet/control/mod.rs`, "Implement other kinds"): types 0, 6 (congestion
  control), 7 (packet filter), and 8 (group). Found by reading.

`moq-srt` gets the fixes from `kodecs-srt`, which starts here as a fork of
srt-protocol published from moq-dev/kodecs, and from a private copy of
srt-tokio's driver, so it depends on neither `srt-protocol` nor `srt-tokio`.
Its public API is unchanged.

## Plan

Decided 2026-12-01 (maintainer, /quest-run): ✅ fix these handshake panics
before the [SRT fork](/quest/m3/srt-fork.md) trims the stack, in their own
quest in an earlier milestone, since any caller can reach them and each takes
a whole listener down (rejected: leaving them in `srt-fork.md` in m3). This
quest is m1's second exception to the pre-cut rule, beside
[liveness knobs](/quest/m1/liveness-knobs.md).

Guidance:

- `moq-srt` can't refuse these callers itself: srt-tokio's
  `ConnectionRequest` exposes the advertised key size but not whether the
  caller sent key material, and the extension parse panics before any hook
  runs. The fix needs owned code, so this quest takes the fork's first step:
  copy srt-rs unchanged apart from the fixes (and what the new crate and
  workspace lints need), keeping the Apache-2.0 notice. The trim, the
  smallest driver, and the negotiated latency stay in
  [SRT fork](/quest/m3/srt-fork.md).
- Per the fork's 2026-11-30 decision, `kodecs-srt` holds srt-protocol's
  sans-io state machines, and srt-tokio's `tokio` driver stays in `moq-srt`
  as a private module pointed at it.
- Follow the [kodecs](/quest/m2/kodecs/README.md) move pattern: `kodecs-srt`
  keeps its own version line from `0.1.0`, and its kodecs PR lands first,
  developed against `moq-srt` locally with a `[patch.crates-io]` override that
  never lands. Since kodecs publishes nothing until the maintainer lifts its
  publish hold, the moq PR that switches `moq-srt` to the crates.io version
  stays a draft with a `Maintainer:` wait to re-enable kodecs's `Release`;
  once `kodecs-srt` is published, this quest adds its crates.io trusted
  publisher.
- Each panic becomes a handshake rejection with the reason libsrt sends in
  the same case (for example `Unsecure` for key material the listener can't
  use, `Congestion` or `Filter` for an extension it doesn't support). Check
  each against libsrt rather than guessing.
- If [moq-dev/moq#10127](https://github.com/moq-dev/moq/pull/10127) has
  landed, `moq-srt` already keys at the caller's advertised size and refuses
  an encrypted caller that advertises a size but gets no passphrase
  (`Error::Encrypted`). Delete whichever of those guards the fork makes
  redundant.
- Validation: a test per panic in `kodecs-srt`'s handshake tests; a `moq-srt`
  test where one caller sends key material to a listener without a
  passphrase and a second caller still connects; and interop against
  `srt-live-transmit` or `ffmpeg` (libsrt), where a caller with a passphrase
  and no `pbkeylen` against a listener without one, and a caller with a
  `packetfilter` or `transtype=file`, are each refused while the listener
  keeps serving.

Public API: a new crate, `kodecs-srt`; `moq-srt`'s API is unchanged. Wire:
none.

## Related

- [SRT fork](/quest/m3/srt-fork.md) - trims the stack this forks
