# [XS] Keep stream keys out of moq-rtmp's trace-level ignored-event logs

## Goal

Stop `moq-rtmp` from logging whole ignored RTMP events at trace level, since events such as `ReleaseStreamRequested` carry the client's stream key (and any token in it) verbatim. Log only which kind of event was ignored, and add a test that fails if the key reaches the logs.

## Plan

- Replace `?other` in the `"ignoring RTMP event"` trace events in `rs/moq-rtmp/src/server.rs` (before publish/play, during publish, during play, and the `Published` loop) with a short event-kind name, never the event's fields.
- Test with a client whose stream key carries a token, run at trace level, as `connect_logs_leak_no_credentials` does for the connect event.

Found by review of [#11375](https://github.com/moq-dev/moq/pull/11375).
