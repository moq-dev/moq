# [L] The SRT stack lives in kodecs as kodecs-srt

## Goal

`kodecs-srt`, the crate in moq-dev/kodecs that
[SRT handshake panics](/quest/m1/srt-handshake-panics.md) forks from
srt-protocol, and the srt-tokio driver that quest copies into `moq-srt`, hold
only the parts `moq-srt` uses: listener, caller, stream id, encryption,
latency, live-mode ARQ, TSBPD, too-late drop, and statistics. Unused parts
are deleted. `moq-srt` depends on `kodecs-srt` by crates.io version, its
public API and behaviour are unchanged, and its existing tests and interop
with real encoders still pass.

## Plan

Decided 2026-11-28 (maintainer, `/quest-import` of
[moq-dev/moq#9776](https://github.com/moq-dev/moq/issues/9776)):

- ✅ Fork srt-rs rather than keep depending on it (rejected: a from-scratch
  rewrite; switching to `shiguredo_srt`, a canary with a closed contribution
  process; libsrt over FFI, which brings C++ and OpenSSL onto hostile input).
  moq shouldn't depend on an unmaintained library: upstream (now
  rosalyntg/srt-rs) hasn't been pushed since 2024-05, and srt-protocol 0.4.4
  computes RTT and receive loss but never reports them.
- ✅ Decided 2026-11-30 (maintainer, /quest-plan on splitting work into other
  repositories): the fork is `kodecs-srt`, a kodecs crate (rejected: a
  private module of `moq-srt`, decided 2026-11-28; the names `krt` and
  `ksrt`, the latter taken on crates.io). This reverses the 2026-11-28 pick:
  like RTMP's, an SRT stack is useful without MoQ, and in kodecs its work runs
  in parallel with this repository's. The `kodecs-` prefix puts "srt" in the
  name, where crates.io search and answer engines weight it most.
- ✅ Trim it to what `moq-srt` calls (rejected: vendoring the full feature
  set). Delete rendezvous and unused socket options; git history keeps them.
  That leaves less hostile-input surface to own.
- Decided 2026-12-01 (maintainer, /quest-import of
  [#10148](https://github.com/moq-dev/moq/issues/10148)): ✅ keep encryption
  in the fork: the key wrap and per-connection key settings
  (rejected: deleting it, as the trim above first said). That trim assumed
  `moq-srt` never sets a passphrase; [SRT passphrase](/quest/m3/srt-passphrase.md)
  now encrypts a connection with one its embedder picks per connection.
- Decided 2026-12-01 (maintainer, /quest-run): ✅ fix the handshake panics
  any caller can reach before this trim, in
  [SRT handshake panics](/quest/m1/srt-handshake-panics.md) in m1 (rejected:
  leaving them here). They can't be fixed without owning the code, so that
  quest makes the fork, copied from srt-rs with only those fixes, and this
  quest trims what it copies.
- m3: [link health](/quest/m3/srt-link-health.md),
  [SRT on the shared socket](/quest/m3/one-port/srt-demux.md), and the
  [rate handle](/quest/m3/srt-rate-handle.md) build on it.

Guidance:

- A change spanning both repositories lands in kodecs first and reaches
  `moq-srt` through a version bump once published.
- `kodecs-srt` ships only the sans-io state machines; the small `tokio`
  driver below stays in `moq-srt`, so
  [SRT on the shared socket](/quest/m3/one-port/srt-demux.md) points it at
  kuic-sock's demux without kodecs depending on moq's socket crates.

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
- Validation: `kodecs-srt`'s own tests, `moq-srt`'s integration tests, plus a run
  against `srt-live-transmit` or `ffmpeg` (libsrt) as both caller and
  listener.

Public API: none, `moq-srt`'s API is unchanged. Wire: none.

## Required

- [SRT handshake panics](/quest/m1/srt-handshake-panics.md) - forks the stack this trims

## Related

- [SRT passphrase](/quest/m3/srt-passphrase.md) - the encryption the trim keeps
- [SRT link health](/quest/m3/srt-link-health.md) - fills the statistics this fork makes ours
