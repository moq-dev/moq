# [L] The SRT stack lives in kodecs as kodecs-srt

## Goal

`moq-srt` depends on neither `srt-protocol` nor `srt-tokio`. The parts it
uses are forked into `kodecs-srt`, a crate in moq-dev/kodecs published on crates.io,
keeping the Apache-2.0 notice: listener, caller, stream id, latency,
live-mode ARQ, TSBPD, too-late drop, and statistics. Unused parts are
deleted. `moq-srt` depends on `kodecs-srt` by crates.io version, its public API and
behaviour are unchanged, and its existing tests and interop with real
encoders still pass.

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
  set). Delete rendezvous and unused socket options; git history keeps
  them. That leaves less hostile-input surface to own.
- Keep encryption: `moq-srt` now encrypts a connection with a passphrase
  its embedder picks per connection (`Import::passphrase`,
  `Export::passphrase`), so a relay can authenticate an SRT stream by its
  passphrase, and the fork keeps the key wrap and its per-connection key
  settings. Deleting encryption, above, assumed `moq-srt` never set a
  passphrase; the maintainer's 2026-12-01 decision to encrypt per
  connection is the newer one.
- Panics to fix, each reachable by any caller and each taking the whole
  listener down (every connection on it, not just the caller's), found
  adding encryption: accepting an encrypted caller without a passphrase
  (`hsv5.rs`, "expected no secrets") when it advertises no key size, as
  libsrt does without `pbkeylen`, which `moq-srt` cannot tell from a
  plaintext caller; a key size other than the advertised one ("Key size
  mismatch", which `moq-srt` avoids by keying at the caller's size); and,
  by reading, a handshake config extension other than a stream id, such as
  a congestion or packet filter one ("Implement other kinds"). Each becomes
  a refusal.
- m3: [link health](/quest/m3/srt-link-health.md),
  [SRT on the shared socket](/quest/m3/one-port/srt-demux.md), and the
  [rate handle](/quest/m3/srt-rate-handle.md) build on it.

Guidance:

- Follow the [kodecs](/quest/m2/kodecs/README.md) move pattern: `kodecs-srt`
  publishes by token first, then adds its crates.io trusted publisher; it
  keeps its own version line from `0.1.0`; and a change spanning both
  repositories lands in kodecs first, developed locally with a
  `[patch.crates-io]` override that never lands. Since the fork starts from
  srt-rs rather than from code here, there is no history to carry.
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

Public API: a new crate, `kodecs-srt`; `moq-srt`'s API is unchanged. Wire: none.

## Related

- [SRT link health](/quest/m3/srt-link-health.md) - fills the statistics this fork makes ours
