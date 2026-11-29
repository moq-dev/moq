# [L] moq-srt owns its SRT stack

## Goal

`moq-srt` depends on neither `srt-protocol` nor `srt-tokio`. The parts it
uses are forked into a private module of `moq-srt`, keeping the Apache-2.0
notice: listener, caller, stream id, latency, live-mode ARQ, TSBPD,
too-late drop, and statistics. Unused parts are deleted. `moq-srt`'s public
API and behaviour are unchanged, and its existing tests and interop with
real encoders still pass.

## Plan

Decided 2026-11-28 (maintainer, `/quest-import` of
[moq-dev/moq#9776](https://github.com/moq-dev/moq/issues/9776)):

- ✅ Fork srt-rs rather than keep depending on it (rejected: a from-scratch
  rewrite; switching to `shiguredo_srt`, a canary with a closed contribution
  process; libsrt over FFI, which brings C++ and OpenSSL onto hostile input).
  moq shouldn't depend on an unmaintained library: upstream (now
  rosalyntg/srt-rs) hasn't been pushed since 2024-05, and srt-protocol 0.4.4
  computes RTT and receive loss but never reports them.
- ✅ Put the fork in a module in `moq-srt` (rejected: a separate fork repo
  and published crate). It has one consumer, and AGENTS.md prefers a module
  over a one-off package.
- ✅ Trim it to what `moq-srt` calls (rejected: vendoring the full feature
  set). Delete encryption, rendezvous, and unused socket options; git
  history keeps them. That leaves less hostile-input surface to own.
  `moq-srt` never sets a passphrase today.
- m3: [link health](/quest/m3/srt-link-health.md),
  [SRT on the shared socket](/quest/m3/one-port/srt-demux.md), and the
  [rate handle](/quest/m3/srt-rate-handle.md) build on it.

Guidance:

- Keep the sans-io split. srt-protocol's state machines take `now` as input,
  which lets tests mock time. Replace `srt-tokio`'s socket layer with the
  smallest driver that serves `Server` and `Dial` on a `tokio` UDP socket;
  srt-demux later points it at the shared socket.
- Expose the negotiated latency on the connection, without using it yet.
  `ts.rs` notes that `srt-tokio` hides it, so a play reuses the locally
  configured latency. Switching the export delay to the negotiated value is
  a behaviour change, and stays out of this quest.
- Fix in place, without working around, what the fork turns up as you go.
  Treat every parsed field as hostile and bound every buffer by design.
- Validation: `moq-srt`'s integration tests, plus a run against
  `srt-live-transmit` or `ffmpeg` (libsrt) as both caller and listener.

Public API: none. Wire: none.

## Related

- [SRT link health](/quest/m3/srt-link-health.md) - fills the statistics this fork makes ours
