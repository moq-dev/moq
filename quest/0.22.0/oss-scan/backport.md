# [M] Port the scan's urgent fixes onto release

## Goal

The next `release` patch carries every urgent fix from the 2026-12-15 security scan, plus the small fixes below.

## Plan

Skip whatever an on-demand [cut](/quest/0.22.0/release/cut.md) from `main` has already carried. If a cut carries all of it, close this quest with the evidence.

- Everything under Required.
- [#13252](https://github.com/moq-dev/moq/pull/13252) (`web-transport-proto` 0.7.1), with its session test (ANT-2026-W2PPZGPW).
- [#13205](https://github.com/moq-dev/moq/pull/13205) (one client certificate chain verdict per connection), with the three lines its description lists.
- [#12830](https://github.com/moq-dev/moq/pull/12830) (bounded handshakes with Retry), which is only on `main` (ANT-2026-73SRRU8C).
- [#13206](https://github.com/moq-dev/moq/pull/13206) (kuic's forward-only connection state) (ANT-2026-61LJBDSQ).
- The equality check in `Routed::reconcile` from [#12410](https://github.com/moq-dev/moq/pull/12410) (ANT-2026-O5RUA5DU).
- [#13208](https://github.com/moq-dev/moq/pull/13208) (a kept `kio::Waiter` registers once per list).
- The lock order in `Demand::drop` from [#12733](https://github.com/moq-dev/moq/pull/12733), without the rest of that PR (ANT-2026-N6WFDVH9).
- [#13210](https://github.com/moq-dev/moq/pull/13210) (GSO and ECN halt only when they caused the failure), whose `rs/kuic-sock` hunks apply as they are (ANT-2026-JKDO3O16).
- [#13209](https://github.com/moq-dev/moq/pull/13209) (one idle deadline for the mux timer, ANT-2026-UU6M60QT).
- [#13203](https://github.com/moq-dev/moq/pull/13203) (bounded WebTransport stream sorting, shared from `moq-net`) (ANT-2026-SHZ9R8LM, ANT-2026-AGBAY75H, ANT-2026-SQ6JZKG5).

Keep the published API (`just api-diff` with `--deny`), and say nothing in the PR about what a peer could do.

Include in the commit message and the PR description, with the same lines from every fix ported:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-61LJBDSQ.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-73SRRU8C.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-O5RUA5DU.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-N6WFDVH9.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-JKDO3O16.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-W2PPZGPW.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-SHZ9R8LM.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-AGBAY75H.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-SQ6JZKG5.
```
