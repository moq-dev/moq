# [S] Log an HLS export failure once, where it is recorded

## Goal

Neither a catalog update nor a request repeats a log line about a failure already reported, and none quotes unbounded catalog text.

## Plan

From the 2026-12-15 security scan (ANT-2026-CP58Y201, XR0W8U91, QYTJH21E):

- `sync` (`export/renditions.rs`) warns about, and rebuilds, each refused rendition on every update. Remember refusals by key and config.
- Skipped-group and backwards-jump warnings (`export/rendition.rs`) count and warn at powers of two, as `overrun` does.
- `server_error` (`server/routes.rs`) goes to debug, once every failure it reports is logged where it is recorded. Failed segment fetches (`Fetching::Failed` in `export/rendition.rs`) aren't yet, and each request retries one, so count them per rendition and warn at powers of two as well. Test with repeated requests for a segment that always fails.
- `hang::Error::Json` reports the field and expected type without the rejected value (`rs/hang/src/error.rs`).

Public API: none; the error's text changes.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-CP58Y201.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-XR0W8U91.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-QYTJH21E.
```
