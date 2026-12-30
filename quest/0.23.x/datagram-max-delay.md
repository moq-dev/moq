# [S] Wire moq-lite-08 DATAGRAMS Max Delay to QUIC send deadlines and consumer setters

## Goal

After [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md) ships `DATAGRAMS` and `DATAGRAMS_UPDATE` `Max Delay` (`opt(i)`, milliseconds) on `moq-lite-08-wip` / `kixel-00-wip` and [quic-deadline](/quest/0.23.x/quic-deadline.md) restores per-datagram QUIC send deadlines (`send_datagram_by` / `DatagramSend::deadline`), expose additive `max_delay()` / `set_max_delay(Option<Duration>)` on `datagram::Consumer` (and aggregate `max_delay()` on `Producer` / `Request`) in `rs/moq-net` and `js/net`, wire `moq-lite-08` / `kixel-00` publisher egress into `send_datagram_by`, and verify bufferbloat p99 bounds in `datagram_delivery.rs` (closing [#13580](https://github.com/moq-dev/moq/issues/13580)).

Boundaries and non-goals: `DATAGRAMS` / `DATAGRAMS_UPDATE` `Max Delay` wire framing on `moq-lite-08-wip` and `kixel-00-wip` plus `rattle/live_datagrams` local `max_delay` already land in [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md); leave `moq-lite-07` frozen without `Max Delay`, leave `moq-transport` unchanged, do not add new functions to `rs/libmoq`, and defer `moq-ffi` setters until a binding caller needs them.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` triage of [#13580](https://github.com/moq-dev/moq/issues/13580)):

- ✅ Add **`Max Delay`** (`opt(i)`, milliseconds: `0` = absent/unlimited, `value + 1` = `value` ms) to `DATAGRAMS` and `DATAGRAMS_UPDATE` on `moq-lite-08-wip` (and `kixel-00-wip` MoQ links) in `drafts/draft-lcurley-moq-lite.md`, matching [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md) (rejected: naming the field `Max Age`; modifying frozen `moq-lite-07`).
- ✅ Expose `max_delay()` and `set_max_delay(Option<Duration>)` on `datagram::Consumer` (and aggregate `max_delay()` on `datagram::Producer` and `datagram::Request`) in `rs/moq-net`, mirroring `priority()` / `set_priority(i8)` at `rs/moq-net/src/model/datagram.rs:836-853`, and mirror `maxDelay` / `setMaxDelay` in `js/net` (rejected: changing `broadcast.datagrams(...)` to take an options struct; adding `libmoq` or `moq-ffi` bindings in this quest).
- ✅ Have relays aggregate and propagate the largest `Max Delay` requested by their live active consumers upstream (where `None` / unlimited is larger than any finite duration) and wire `DatagramServe` in `rs/moq-net/src/lite/publisher.rs:3281-3351` into `DatagramTerms` / `DatagramSend` (rejected: forwarding only the narrowest bound; leaving `DatagramServe` hardcoded to `None`).

Note 2026-12-28 (`moq-net` Rattle redesign): [draft-lcurley-moq-lite](/drafts/draft-lcurley-moq-lite.md), [`rattle/live_datagrams`](/rattle/README.md), and [`rattle/moq_lite08`](/rattle/README.md) already define `Max Delay opt(i)` on `moq-lite-08-wip` / `kixel-00-wip` `DATAGRAMS` / `DATAGRAMS_UPDATE` and per-reader `max_delay` in Rattle. Scope this `0.23.x` additive follow-up to the redesigned `rattle/live_datagrams` + `rs/moq-net` + `js/net` API surface:

1. **Public additive setters & relay aggregation (Rust + JS):** Expose `max_delay()` / `set_max_delay(Option<Duration>)` on `datagram::Consumer` (normalizing `Some(Duration::ZERO)` to `None` and preserving across `clone()`) and aggregate `max_delay()` on `datagram::Producer` / `datagram::Request` (largest `max_delay` across active consumers, where `None` dominates any finite `Some(d)`), mirrored on `@moq/net` `Datagram.Consumer` / `Producer` / `Request` with `js/net/api/index.api.md` updated.
2. **Transport send-deadline enforcement (Rust + JS):** Connect the redesigned `moq_lite08` / `kixel_moq` Rust datagram egress to [quic-deadline](/quest/0.23.x/quic-deadline.md)'s `send_datagram_by` / `DatagramSend::deadline`, AND enforce nonzero `maxDelay` on JS WebTransport / `@moq/qmux` publisher egress while a datagram waits on `writer.ready` (dropping datagrams whose queue wait exceeds nonzero `max_delay` without penalizing propagation delay; skipping `max_delay`-only `DATAGRAMS_UPDATE` on `moq-lite-07`).
3. **Verification:** Model/aggregation unit tests in Rust and JS, JS blocked-writer datagram expiry test confirming expired datagrams are not sent, multi-hop relay `Max Delay` aggregation + mixed `lite-07`/`lite-08` tests, bufferbloat delivery test in `rs/moq-tokio/tests/integration/datagram_delivery.rs` (`under_max_delay` / `over_max_delay` using `set_max_delay`), plus `just check` and `just test interop --all`.

Public API: additive `max_delay()` / `set_max_delay(Option<Duration>)` on `moq_net::datagram::Consumer` and `max_delay()` on `Producer` / `Request` (mirrored on `@moq/net`). Wire: none (`DATAGRAMS` / `DATAGRAMS_UPDATE` `Max Delay` already landed in [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md)).

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands `moq-lite-08-wip` / `kixel-00-wip` `DATAGRAMS` `Max Delay` and `rattle/live_datagrams` in Rust
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - lands redesigned `@moq/net` datagram surface for Rust/JS parity
- [Per-stream and per-datagram deadlines](/quest/0.23.x/quic-deadline.md) - brings back `DatagramTerms`, `DatagramSend::deadline` and `send_datagram_by`, which this quest feeds from `DATAGRAMS` `Max Delay`; [#13507](https://github.com/moq-dev/moq/pull/13507) added them and was reverted, and the `publisher.rs` lines cited above are from before the revert

## Closes

- [#13580](https://github.com/moq-dev/moq/issues/13580)

## Related

- [Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - renames subscriber `Max Age` to `Max Delay` on `moq-lite-08-wip` `SUBSCRIBE` and `Anchor::Live`
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - freezes `libmoq` to bug fixes only
