# [M] Implement @kixel/net edge link and Service::Stream over kixel-00-wip in JS

## Goal

`js/kixel-net` (`@kixel/net`, edge/claims-only mode in browsers with no browser route forwarding and zero dependency on `@moq/net`) implements the `kixel-00-wip` link client over WebTransport and WebSockets preferring `qmux-02.kixel-00-wip` with `qmux-01.kixel-00-wip` fallback (unified `SETUP` with the opaque credential slot, `AUTH`, `GOAWAY`, `PROBE`, Kixel Route Stream claims, pluggable service dispatch, and unicast `Service::Stream` `0x10` with optimistic first flight, pre-bytes `ACCEPT`/`REFUSE(code)`, and acceptor metadata), with Rust<->JS interop against `rs/kixel-net` and `moq-relay` passing cleanly.

Non-goals: wiring `@moq/net` (`js/net`) `Service::Moq` (`0x20..0x2F`) onto `@kixel/net` (split into [js-moq-over-kixel.md](/quest/0.23/kixel-net/js-moq-over-kixel.md) so standalone `@kixel/net` builds immediately without waiting on [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)), `Service::Datagram` (`0x11`, owned by [kixel-net-unicast-datagram.md](/quest/0.23.x/kixel-net-unicast-datagram.md)), or `Service::MoqPush` (`0x30..0x3F`, owned by [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md)).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- ✅ Ship `@kixel/net` in `js/kixel-net` in `0.23` (edge/claims-only client, never forwarding routes) alongside Rust `rs/kixel-net` for Cross-Package Sync (rejected: Rust-only for `0.23`).

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656)):
- ✅ Keep `@kixel/net` JS and `@moq/net`-over-`@kixel/net` in `0.23` so the additive Rust MVP lands in `0.22.x` while Cross-Package Sync completes before `0.23` cuts (rejected: blocking `0.22.x` Rust MVP on browser `@kixel/net`).

Split 2026-12-28 (`/quest-plan` parallelism audit): because `kixel-net` never depends on `moq-net`, split standalone `js/kixel-net` (`@kixel/net`, zero dependency on `js/net` or [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)) from wiring `@moq/net` onto `@kixel/net` ([js-moq-over-kixel.md](/quest/0.23/kixel-net/js-moq-over-kixel.md)), unblocking `@kixel/net` immediately against the already-shipped Rust `rs/kixel-net` and `moq-relay` `[kixel]` stack.

Steps:
- Create `js/kixel-net` (`@kixel/net`) implementing `kixel-00-wip` edge/claims-only sessions over WebTransport and WebSockets preferring `qmux-02.kixel-00-wip` with `qmux-01.kixel-00-wip` fallback: unified `SETUP` (including the opaque `Credential` slot so browsers avoid `?auth=` URL query parameters, and the Implementation parameter), `AUTH` (independent `publish`/`subscribe`, `dial`/`accept`, and `push`/`listen` prefix grants), `GOAWAY`, `PROBE`, Kixel Route Stream claims, optimistic 0-extra-RTT stream opens, and pluggable service dispatch (`0x10` for Stream, `0x11` for Datagram, `0x20..0x2F` for MoQ and `0x30..0x3F` for MoQ Push). Leave `0x12..0x1F` reserved.
- Implement edge `Service::Stream` (`0x10`) dial and accept APIs in `@kixel/net` (including optimistic first-flight bytes, pre-bytes `ACCEPT` / `REFUSE(code)` verdicts, matched claim prefix, `DIAL.protocol`, and the dialer's metadata).
- Add Rust<->JS interop tests against `rs/kixel-net` and `moq-relay` (`[kixel]` enabled) exercising `kixel-00-wip` link setup, opaque `SETUP` credentials, `AUTH` re-grants, `GOAWAY`, unicast `Service::Stream` dial/accept (both directions), and negative auth refusals. Verify that neither Datagram nor reserved stream types reach Stream. Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: new `@kixel/net` package in `js/kixel-net`. Wire: JS implementation of `kixel-00-wip` link control and `Service::Stream` matching `drafts/draft-lcurley-kixel.md`.

## Related

- [Wire @moq/net Service::Moq onto @kixel/net over kixel-00-wip](/quest/0.23/kixel-net/js-moq-over-kixel.md) - attaches redesigned `@moq/net` (`0x20..0x2F`) onto `@kixel/net` after `cutover-js.md`
- [moq-dev/moq#13471](https://github.com/moq-dev/moq/pull/13471) - the Rust MoQ service and unified link to interop against
- [`kixel_net::link`](/rs/kixel-net/src/link/mod.rs) and [draft-lcurley-kixel](/drafts/draft-lcurley-kixel.md) - Rust link driver and wire specification
- [Enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - promotes `kixel-00-wip` to default once Rust and JS `@moq/net` over `@kixel/net` interop
