# [M] Return ErrClosed from a Go handle used after Close

## Goal

In Go, a call that follows or races `Close` on a publishing handle returns `moq.ErrClosed` instead of panicking and killing the process. `Close` still releases the track, codec, or claim on the calling goroutine, and closing twice does nothing.

Non-goals: making a decoded video frame usable after `Close`, beyond the same error; adding `Close` to handles that have none.

## Plan

Decided 2026-12-22 (maintainer): ✅ add native `close()` across the `moq-ffi` producers lacking it so Go calls after or racing `Close` return `ErrClosed` instead of panicking (rejected: a Go-wrapper-only lock around `Destroy()`).

`Close` calls the generated `Destroy()`, and any later call through that handle panics with "object has already been destroyed". The guide tells apps to close a track once nobody wants it, so a writer goroutine racing `Close` is normal.

- **Rust.** Export an idempotent `close()` on each object that lacks one: the JSON snapshot, stream, and window producers; the audio and video producers and encoders; `MoqMediaTrackProducer`, `MoqMediaTrackStreamProducer`, and `MoqMediaTimebase`. The producers already implement the crate's internal `Child::close`, so export that. After it, fallible calls fail with `MoqError::Closed`. A call already inside the codec finishes, then the codec is released, as a broadcast close does today. `MoqTrackProducer`, `MoqDatagramProducer` (`rs/moq-ffi/src/datagram.rs:222`), and `MoqVideoDecodedFrame` already have a native `close()`.
- **Go.** Every `Close` in `go/wrapper` calls the native `close()` and leaves freeing the small remaining shell to the generated finalizer. That covers the handles above plus `TrackProducer`, `DatagramProducer` (which calls `p.inner.Close()` and then `p.inner.Destroy()` at `go/wrapper/datagram.go:74`, so it panics too), and `video.DecodedFrame`. `Viewer.Close` calls the native `cancel()`, so `Rate` reads nil and `Update` returns `ErrCancelled`, as after `Cancel`. `Destroy` stays only in `internal/bridge`, for a result no caller received. Update each doc comment that says the handle is unusable afterwards.
- **Other bindings.** Kotlin objects already have an `AutoCloseable` `close()`, so rename each new native one to `end` in `rs/moq-ffi/uniffi-kotlin.toml`, as `MoqTrackProducer.close` is. Python and Swift wrappers gain `close()` beside `finish()`. C++ gets it from the generator.

Check with a table test over every Go handle with a `Close`: each method after `Close`, `Close` twice, and a writer racing `Close` under `-race`, seeing it panic without the fix. Keep a check that `Close` releases without a garbage collection, since that is why it called `Destroy`. Run `just go check`, `just api-diff --deny`, and the other bindings' checks.

Public API: additive `close()` on the `moq-ffi` objects above, `end()` in Kotlin. Behavior: Go returns an error where it panicked. Wire: none.

## Closes

- [#12938](https://github.com/moq-dev/moq/issues/12938)

## Related

- [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) - its Go bindings must keep this behavior
