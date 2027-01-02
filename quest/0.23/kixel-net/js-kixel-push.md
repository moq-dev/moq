# [M] Push and listen from browsers over kixel-00-wip

## Goal

A page can push a Track at a path and listen for the Tracks others push, over `kixel-00-wip`, as Rust programs do with [`moq_net::link::push`](/rs/moq-net/src/link/push.rs). A pushed Track reaches the one listener the relays pick, whether either end is a browser or a Rust program.

Non-goals: `moq-lite` and IETF pushes, and one API over all three wires ([moq-publish.md](/quest/0.23/moq-publish.md)); a browser forwarding pushes for others.

## Plan

Decided 2026-12-26 (maintainer): ✅ split from [moq-publish.md](/quest/0.23/moq-publish.md) and kept in `0.23`, so browser push needs only the browser client and waits for neither `moq-lite-08-wip` nor the IETF bridge (rejected: moving the browser client and push to `0.22.x`; one PR for every wire).

The wire and its semantics are settled in `drafts/draft-lcurley-kixel.md` ("MoQ Push"), [push-track-deflate.md](/quest/0.23/kixel-net/push-track-deflate.md), and `moq-publish.md`, and change nothing here.

- Claim and watch `LISTEN` prefixes on the Route Stream and dispatch `0x30..=0x3F` streams in JS, under the `push` and `listen` prefixes `AUTH_OK` carries, matching the updated `PUBLISH` `Flags (8)` (`0x2 = Deflate`) and conditional `Publish Frame` `Inflated Size (i)` wire layout from [push-track-deflate.md](/quest/0.23/kixel-net/push-track-deflate.md). Refuse a push or listen outside them before it reaches the wire.
- Mirror the Rust API: a listener yields offers it accepts or refuses, a publisher waits for `PUBLISH_OK` before it opens a group, and either side sees the other leave. Groups and tracks come from `@moq/net`, so the service likely belongs there over `@kixel/net`, as it does in Rust.
- Expose who publishes, from the `Metadata` that ends each `PUBLISH`.

Tests: Rust to JS and JS to Rust through two relays; a refused Track sends no group bytes; live priority, order, and max delay changes; a listener leaving while a Track is open, and another taking over; and a push outside the grant. Run `just check` and `just test interop --all`.

Public API: push and listen on the kixel link in JS. Wire: none.

## Required

- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - establishes the redesigned `@moq/net` Track and Group APIs that browser push builds on
- [Publish @kixel/net to npm](/quest/0.23/kixel-net/publish-js-kixel-net.md) - publishes `@kixel/net` to npm so `@moq/net` can depend on it cleanly
- [Support per-track Compression::Deflate on Service::MoqPush](/quest/0.23/kixel-net/push-track-deflate.md) - finalizes the `PUBLISH` `Flags (8)` and conditional `Inflated Size` wire layout before JS push implements the codec

## Related

- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip and IETF moq-transport](/quest/0.23/moq-publish.md) - puts one session API over this and the other wires
