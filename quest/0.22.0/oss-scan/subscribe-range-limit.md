# [S] Limit the ranges a client's subscriptions may list

## Goal

A client session may hold at most 1,000 moq-lite-07 ranges beyond the first of each subscription. A SUBSCRIBE or update past that is refused on its own stream with `NOT_SUPPORTED`; the session and its other subscriptions continue.

Non-goal: a limit on cluster peers, which carry many viewers' ranges.

## Plan

From the 2026-12-15 security scan (ANT-2026-1KUUIEK0, 0S75QUS6, RXAOK6UO). The fix plan is in private advisory [GHSA-fvgp-679m-m6g8](https://github.com/moq-dev/moq/security/advisories/GHSA-fvgp-679m-m6g8). Keep its details out of the PR, commits, and test comments until it publishes.

Decided 2026-12-22 (maintainer): ✅ a limit of 1,000 extra ranges per client session (rejected: reworking each layer that walks ranges, which leaves the next layer to repeat the problem; doing both). Our own clients send one or two ranges.

- Add `ranges` to `moq_net::session::Limits` and `limits.client.ranges` beside `announces` and `tracks` (`rs/moq-relay/src/limits.rs`), documented in `doc/bin/relay/config.md`.
- Count the ranges a subscription holds after each update, and return them when it ends.
- `TOO_MANY_REQUESTS` is a session code only: a stream refused with it today is reset with `SESSION_CLOSED`, though the session stays open. A new stream code is a wire change, so use `NOT_SUPPORTED` (`0x30`, a request the publisher cannot serve).
- Say in `drafts/draft-lcurley-moq-lite.md` that a publisher MAY refuse a SUBSCRIBE for its range count with that code.
- Sweep a whole-relay benchmark over ranges per subscription, up to the limit.

Public API: additive (`session::Limits::ranges`, `limits.client.ranges`). Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-1KUUIEK0.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-0S75QUS6.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-RXAOK6UO.
```
