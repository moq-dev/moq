# [S] Keep retina from acting on or logging server-supplied URLs

## Goal

`moq import rtsp` retries TEARDOWN only against the host it dialed, and no log line shows a camera URL's query.

## Plan

From the 2026-12-15 security scan (ANT-2026-RINCTB71, 5IK6BJG3), in `rs/moq-rtsp/src/{client,error}.rs`:

- Set `TeardownPolicy::Never` when not on demand. On-demand mode awaits TEARDOWN to free single-session cameras, so it keeps today's policy.
- Redact the dialed URL where retina errors are mapped, and cap the retina targets that print URLs in `rs/moq-tokio/src/log.rs`.

A policy bounded to the dialed host belongs in retina upstream; ask the maintainer before filing it. [#12886](https://github.com/moq-dev/moq/pull/12886) edits this crate. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-RINCTB71.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-5IK6BJG3.
```
