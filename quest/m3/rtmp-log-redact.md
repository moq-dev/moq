# [XS] moq-rtmp's connect log omits the app and tcUrl query

## Goal

`moq-rtmp`'s server debug log of the connect exchange (`rs/moq-rtmp/src/server.rs`, the `tracing::debug!` with `%app_name` and `tc_url`) logs the RTMP app name and `tcUrl` only up to any `?`, so a credential in the server URL's query (`rtmps://host/app?token=...`, which OBS-style encoders send in both) never reaches logs. The stream key already stays out of logs.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3 (rejected: close, since it only logs at debug level).

Strip the query from both fields before logging, and add a unit test on the helper that strips it.

Public API: none. Wire: none.

## Closes

- [#10460](https://github.com/moq-dev/moq/issues/10460)
