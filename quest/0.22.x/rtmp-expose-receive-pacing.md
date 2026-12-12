# [S] Re-export moq_rtmp::Receive for embedder ingest pacing

## Goal

Re-export `moq_rtmp::Receive` (`pub struct Receive` and `pub fn new(stream: TcpStream, limit: Limit) -> Self`) so embedders that own the RTMP listener can wrap accepted TCP sockets beneath TLS before `Request::handshake` and enforce `moq_relay::auth::Lease::gateway` ingest bitrate caps across admission and revalidation.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11149](https://github.com/moq-dev/moq/issues/11149) (regression from API cut [moq-dev/moq#10687](https://github.com/moq-dev/moq/pull/10687), which hid `Receive` introduced in [moq-dev/moq#10041](https://github.com/moq-dev/moq/pull/10041)). Placed in `0.22.x` as a Wave 1 additive fix unblocking RTMP bitrate-cap enforcement on `Lease::gateway`.

Decided 2026-12-08 (maintainer, `/quest-import` of [#11149](https://github.com/moq-dev/moq/issues/11149)):
- ✅ Re-export `moq_rtmp::Receive` directly so embedders wrap raw `TcpStream` beneath `tokio_rustls` (pacing TLS handshake and framing bytes too, reusing the already-tested `Receive` implementation) (rejected: keeping `Receive` private and folding `Limit` into `Request`/`Server` accept APIs, which cannot pace beneath an embedder's TLS wrapper).

Verified state on `main`:
- `rs/moq-rtmp/src/lib.rs:73-74` hides `mod receive` with `#[cfg_attr(not(test), expect(dead_code, reason = "no ingest path paces its reads with it yet"))]`.
- `rs/moq-rtmp/src/receive.rs:26, 36, 179-292` already implements and unit-tests `Receive` (`AsyncRead + AsyncWrite + Unpin + Send`, fitting `moq_rtmp::Stream` accepted by `Request::handshake<S: Stream>` at `rs/moq-rtmp/src/server.rs:495-497`).
- `rs/moq-relay/src/auth.rs:398-402` (`Lease::gateway`) and `rs/moq-relay/src/auth/caps.rs:85-90` (`auth::Limits`) already accept a `moq_net::bandwidth::Limit`.

Implementation guidance:
- Promote `Receive` and `Receive::new` from `pub(crate)` to `pub`, re-export `pub use receive::Receive;` from `rs/moq-rtmp/src/lib.rs`, and remove the `expect(dead_code)` attribute.
- Document the intended layering (wrap `TcpStream` before TLS and pass the shared `Limit` to `Lease::gateway`) with a concise doc comment on `Receive`.
- Add an integration test verifying an embedder wrapping a `TcpStream` in `Receive`, passing the shared `Limit` to `Lease::gateway` (or updating the `Limit` dynamically to simulate revalidation), and confirming RTMP reads follow the live cap.
- Run `just api-diff --deny` to confirm the change is strictly additive.

Public API: additive re-export of `moq_rtmp::Receive` and `Receive::new`. Wire: none.

## Closes

- [#11149](https://github.com/moq-dev/moq/issues/11149)
