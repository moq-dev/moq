# [S] Round-trip the GStreamer idle timeout

## Goal

Saving and restoring `quic-idle-timeout` on either `moqsink` or `moqsrc`
preserves the timeout on both QUIC and WebSocket fallback. Today an unset
property reads as 10,000 ms. Writing that value back shortens the WebSocket
default from 30 s to 10 s.

## Plan

Use one nullable duration property in the shared GStreamer connection settings.
Unset selects the transport defaults, `none` disables the local timeout, and an
explicit duration applies to both transports. Exercise all three values through
both elements, including an explicit 10 s and a save/restore into a fresh
element. Document the migration from unsigned milliseconds for pipeline and
GObject callers. [Maintainer decision](https://github.com/moq-dev/moq/pull/10380#issuecomment-7362170249)

The [binding-defaults PR](https://github.com/moq-dev/moq/pull/10367) covers
FFI clients and OBS. GStreamer owns its property independently.
