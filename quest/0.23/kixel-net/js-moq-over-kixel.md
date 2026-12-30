# [M] Wire @moq/net Service::Moq onto @kixel/net over kixel-00-wip

## Goal

`@moq/net` (`js/net`) registers MoQ data-plane streams (`0x20..0x2F`) as a `Service::Moq` attachment on `@kixel/net` (`js/kixel-net`) links over `kixel-00-wip` (mirroring `rs/moq-net`'s `kixel-net` < `moq-net` layering), and Rust<->JS interop passes cleanly for simultaneous MoQ multicast fanout and unicast `Service::Stream` over one `kixel-00-wip` session.

Non-goals: building `@kixel/net` link control or `Service::Stream` (owned by [js-kixel-net.md](/quest/0.23/kixel-net/js-kixel-net.md)), browser route forwarding, or `Service::MoqPush` (`0x30..0x3F`, owned by [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md)).

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of [js-kixel-net.md](/quest/0.23/kixel-net/js-kixel-net.md) so standalone `@kixel/net` runs immediately while only the `@moq/net` service attachment waits on [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md).

Steps:
- Wire `@moq/net` (`js/net`) onto `@kixel/net`'s pluggable service dispatch (`0x20..0x2F`) using the Kixel attachment seam exposed by [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md), preserving `publish`/`subscribe` grant enforcement and live narrowing revocation.
- Add Rust<->JS interop tests exercising simultaneous MoQ multicast + unicast `Service::Stream` over a single `kixel-00-wip` link (WebTransport and WebSocket `qmux-02.kixel-00-wip` / `qmux-01.kixel-00-wip`), `AUTH` re-grants, `GOAWAY`, and negative auth refusals.
- Update `js/net/api/index.api.md` and run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `@moq/net` Kixel service registration APIs in `js/net`. Wire: JS `Service::Moq` (`0x20..0x2F`) over `kixel-00-wip` matching `drafts/draft-lcurley-kixel.md`.

## Required

- [Implement @kixel/net edge link and Service::Stream over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - provides the `@kixel/net` link client and pluggable service dispatch
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - establishes the redesigned `@moq/net` Kixel service attachment seam so wiring is not built on deleted legacy `js/net`

## Related

- [Enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - flips `[kixel]` default on once Rust and JS `@moq/net` over `@kixel/net` interop
- [Push and listen from browsers over kixel-00-wip](/quest/0.23/kixel-net/js-kixel-push.md) - parallel `Service::MoqPush` attachment over `@kixel/net` and `@moq/net`
