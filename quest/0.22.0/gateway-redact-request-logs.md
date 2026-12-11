# [XS] Redact credential-bearing request fields from moq-rtmp and moq-srt logs

## Goal

Stop `moq-rtmp` and `moq-srt` from logging raw request fields that encoders use to pass tokens or secrets (`app`/`tcUrl` in `moq-rtmp`, `stream_id` in `moq-srt`) before the embedder parses and redacts them.

## Plan

- `rs/moq-rtmp/src/server.rs` (`"rtmp connect"` at debug): drop raw `app` and `tcUrl` (keep at most the `tcUrl` host).
- `rs/moq-srt/src/server.rs` (`"rejecting SRT: no usable stream id"` at warn): log the stream id's length or keys (`r`, `m`, etc.) without values, never the raw `stream_id`.
- Add unit tests verifying neither log event emits raw secret values.

## Closes

- [#10691](https://github.com/moq-dev/moq/issues/10691)
