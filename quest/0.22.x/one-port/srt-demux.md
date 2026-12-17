# [S] Abort an SRT ingest whose peer goes silent

## Goal

An SRT ingest whose peer goes silent aborts its broadcast instead of finishing
it as if the peer had shut down, in both the server and the `Client` pull
(`serve_publish`): a close without a valid peer Shutdown control packet aborts
the broadcast, and a clean shutdown finishes it.

## Plan

The SRT on the shared socket landed in
[moq-dev/moq#12269](https://github.com/moq-dev/moq/pull/12269); this is what
it left. Decided 2026-11-28 (maintainer): record the close cause in
`kodecs-srt`'s state machine where it's known, rather than inferring it from
packets in the driver, so it lands in `kodecs-srt` first
([moq-dev/kodecs#354](https://github.com/moq-dev/kodecs/issues/354)). Then
`moq-srt`'s `Connection` task (`rs/moq-srt/src/srt.rs`) reports the cause
with the end of its stream, and `serve_publish` finishes the broadcast only on
a peer Shutdown.

Test both with a mocked clock, which the sans-io driver allows by taking
`now` as input: a peer Shutdown finishes the broadcast, and silence past the
peer idle timeout aborts it.

## Waiting

- moq-dev/kodecs: `kodecs-srt` reports why a connection closed
  ([moq-dev/kodecs#354](https://github.com/moq-dev/kodecs/issues/354)), in a
  published release. Check: crates.io lists a `kodecs-srt` whose `Connection`
  exposes the close cause.

## Required

- [kodecs-srt 0.5](/quest/0.22.0/kodecs-srt-0-5.md) - moq-srt moves to the 0.5 line the close cause lands on
