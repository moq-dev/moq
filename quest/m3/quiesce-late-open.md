# [S] A stream opened during a WebTransport close's quiesce goes out reset

## Goal

A stream the application opens after a WebTransport close's quiesce has begun
never reaches the browser unended: it goes out only as a reset with the
quiesce's code, so the close's capsule never arrives while the page holds an
open stream (the Chromium crash in issue 589817008). Opening still succeeds,
so moq-net's end-of-track checks keep working.

## Plan

The quiesce (`quiesce_poll` in `rs/moq-quic/src/connection/mod.rs`) polls the
streams once more before the capsule. A stream opened after that last poll,
while the capsule write waits on the CONNECT stream's flow credit, escapes it
and reaches the browser unended.

Decision ([maintainer, 2026-11-29](https://github.com/moq-dev/moq/pull/9586#issuecomment-7263290522)): ✅ option 1,
moq-quic opens a stream already ended once a quiesce has begun: the writer
sees `Stopped(code)` at once and the stream goes out only as a reset with the
quiesce's code (rejected: option 2, making moq-net fail a track whose group
could not open and then refusing opens once the close begins; option 3,
accepting the race until Chromium 589817008 ships).

- Record in `StreamsState` that a quiesce has begun, with its code, and have
  the open paths create the send half already stopped and queue its reset.
  No later poll of the wait sees such a stream: what keeps it from the browser
  is that only its RESET_STREAM goes out, never the WebTransport stream header,
  which moq-tokio writes lazily with the first data
  (`rs/moq-tokio/src/quic/web/session.rs`). Check moq-uring does the same.
- Refusing opens instead was tried and breaks moq-net: the publisher's open of
  a final group fails, yet the track still ends clean, so the subscriber
  silently loses the group
  (`subscription_end_integrity::a_subscription_cut_by_the_publisher_disconnecting_does_not_end_clean`).
  That test must keep passing.
- Test in `rs/moq-quic/src/tests/quiesce.rs`: open a stream after the quiesce
  began; the writer sees `Stopped` with the quiesce's code and the peer sees
  only a reset with it.
- This goes away with the rest of the quiesce in
  [chromium-close-quiesce](/quest/m5/chromium-close-quiesce.md); add the new
  state to that quest's deletion list.

## Related

- [Send a WebTransport close's capsule without waiting](/quest/m5/chromium-close-quiesce.md) - deletes the quiesce this patches once Chrome ships the fix
