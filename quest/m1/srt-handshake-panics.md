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
a whole listener down (rejected: leaving them in `srt-fork.md` in m3).

Decided 2026-12-01 (maintainer, /quest-import of
[#10149](https://github.com/moq-dev/moq/issues/10149)): ✅ m1, as its second
exception to the pre-cut rule after liveness knobs
([moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130)), forking
into `kodecs-srt` per `srt-fork.md`'s 2026-11-30 decision (rejected: m0,
which holds the cut's operational blockers; m2, which holds breaking changes
and work the cut requires; vendoring srt-protocol into `moq-srt` as a private
module, which that decision rejected). The plan comes from closed draft
[moq-dev/moq#10132](https://github.com/moq-dev/moq/pull/10132), branch
`quest-plan/srt-handshake-panics` (quest files only).

Guidance:

- `moq-srt` can't refuse these callers itself: srt-tokio's
  `ConnectionRequest` exposes the advertised key size but not whether the
  caller sent key material, and the extension parse panics before any hook
  runs. The fix needs owned code, so this quest takes the fork's first step:
  copy srt-rs unchanged apart from the fixes (and what the new crate and
  kodecs's lints need), keeping the Apache-2.0 notice. The trim, the
  smallest driver, and the negotiated latency stay in
  [SRT fork](/quest/m3/srt-fork.md).
- Per the fork's 2026-11-30 decision, `kodecs-srt` holds srt-protocol's
  sans-io state machines, and srt-tokio's `tokio` driver moves into `moq-srt`
  as a private module pointed at it.
- Follow the [kodecs](https://github.com/moq-dev/moq/blob/326b407b560d8cbdfafae1b7416aadc0ddf24f41/quest/m2/kodecs/README.md) new-crate pattern (also summarized in kodecs's `.release-plz.toml` comment):
  `kodecs-srt` keeps its own version line from `0.1.0`, its kodecs PR lands
  first with `release = false` in kodecs's `.release-plz.toml`, and the
  maintainer publishes the first version by hand. The moq PR that switches
  `moq-srt` to it carries `moq-dev/kodecs: kodecs-srt is published on
  crates.io (cargo info kodecs-srt)` under `## Waiting` until then.
- Each panic becomes a handshake rejection with the reason libsrt sends in
  the same case (for example `Unsecure` for key material the listener can't
  use, `Congestion` or `Filter` for an extension it doesn't support). Check
  each against libsrt rather than guessing.
- If [SRT passphrase](/quest/m1/srt-passphrase.md) has landed, `moq-srt`
  already keys at the caller's advertised size and refuses an encrypted
  caller that advertises a size but gets no passphrase (`Error::Encrypted`).
  Delete whichever of those guards the fork makes redundant.
- Validation: a test per panic in `kodecs-srt`'s handshake tests; a `moq-srt`
  test where one caller sends key material to a listener without a
  passphrase and a second caller still connects; and interop against
  `srt-live-transmit` or `ffmpeg` (libsrt), where a caller with a passphrase
  and no `pbkeylen` against a listener without one, and a caller with a
  `packetfilter` or `transtype=file`, are each refused while the listener
  keeps serving.

Public API: a new crate, `kodecs-srt`; `moq-srt`'s API is unchanged. Wire:
none.

## Closes

- [#10149](https://github.com/moq-dev/moq/issues/10149)

## Related

- [SRT fork](/quest/m3/srt-fork.md) - trims the stack this forks
- [SRT passphrase](/quest/m1/srt-passphrase.md) - its listener guards may become redundant here
