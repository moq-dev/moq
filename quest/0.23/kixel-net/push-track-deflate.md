# [M] Support per-track Compression::Deflate on Service::MoqPush

## Goal

Support per-track `Compression::Deflate` on `Service::MoqPush` (`Flags (8)` `0x2 = Deflate` on `PUBLISH`, `[Inflated Size (i)]` on `Publish Frame`, `WRONG_SIZE` mismatch resets, and zero-reencode relay passthrough) across `drafts/draft-lcurley-kixel.md`, `drafts/draft-lcurley-moq-flate.md`, `rs/moq-wire-lite`, and `rs/moq-net::link::push` before `kixel-00` and `moq-lite-08` freeze in `0.23.0`.

Non-goals: porting `Service::MoqPush` to native Rattle (handled in [rattle-kixel-push](/quest/0.24/rattle-kixel-push/README.md)), or implementing JS browser push / standalone `moq-lite-08` push (handled in [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md) and [moq-publish.md](/quest/0.23/moq-publish.md), which align with this wire framing).

## Plan

Decided 2027-01-02 (afk, /quest-afk): plan PUBLISH Deflate wire support in 0.23 ahead of kixel-00 and moq-lite-08 wire freeze (alternatives: defer to 0.23.x if wire stays -wip, or close and compress inside app payloads).

### 1. Wire specification (`drafts/draft-lcurley-kixel.md`, `drafts/draft-lcurley-moq-flate.md`)

- **`drafts/draft-lcurley-kixel.md:839-855, 894, 899-915`:**
  - Add `Flags (8)` (`0x2 = Deflate`, matching `moq-lite-08` `Track Info`; any unknown or reserved flag bit is a `PROTOCOL_VIOLATION` closing the link) to `PUBLISH`, removing `"A Track whose frames are compressed cannot be pushed."`
  - Add `[Inflated Size (i)]` to `Publish Frame` when `Deflate` is set (absent on uncompressed tracks; zero-length payloads carry `0` and do not touch the DEFLATE window).
  - Specify that each `Publish Group` stream is an independent raw DEFLATE stream (`Z_SYNC_FLUSH` with stripped `0x00 0x00 0xff 0xff` tail), that transit relays forward compressed frames and `Inflated Size` verbatim with zero re-encoding, and that an inflated length mismatch resets the `Publish Group` stream with `WRONG_SIZE` (`0x37`) while a malformed DEFLATE stream or final block resets with `MALFORMED_TRACK`.
- **`drafts/draft-lcurley-moq-flate.md:57-75, 110-120`:**
  - Document `Service::MoqPush` `PUBLISH` `Flags` `0x2 = Deflate` and `Publish Frame` `Inflated Size` alongside `moq-lite-08` `Track Info`.

### 2. Wire codec and `rs/moq-net::link::push`

- **`rs/moq-wire-lite` (post-[cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)):**
  - Encode/decode `Flags (8)` (`0x2 = Deflate`, rejecting unknown/reserved bits with `PROTOCOL_VIOLATION`) on `PUBLISH` and conditional `[Inflated Size (i)]` on `Publish Frame`, keeping uncompressed (`Flags = 0x0`) as the default.
- **`rs/moq-net/src/link/push/{switch.rs:375-380, egress.rs:496-507, ingress.rs:432-445}`:**
  - Remove the compression refusal in `switch.rs:375-380` (`check()`).
  - In `egress.rs:496-507`, forward compressed slices and their declared `Inflated Size` verbatim across transit relays without inflating or re-encoding, preserving per-group independent DEFLATE streams.
  - In `ingress.rs:432-445`, enforce `acceptable(wire_len, inflated)` checks (`inflated <= 32 MiB` and `wire_len <= deflateBound(inflated)`, per `rs/moq-net/src/model/flate.rs:93` `bound` and `rs/moq-net/src/model/group.rs:93`) before admitting compressed slices or allocating buffers, and reset the `Publish Group` stream with `WRONG_SIZE` on inflated-size mismatch without closing the link.
  - Coordinate with [moq-publish.md](/quest/0.23/moq-publish.md) and [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md) so `moq-lite-08-wip` `PUBLISH` and JS `Service::MoqPush` use the exact same `Flags` and `Inflated Size` layout.

### 3. Verification

- Add unit and multi-hop integration tests in `rs/moq-wire-lite` and `rs/moq-net/tests/integration/push` covering:
  - mixed compressed and uncompressed pushed tracks on the same link,
  - zero-reencode relay passthrough across 2 relays (asserting the transit relay forwards compressed slices without inflating),
  - raw DEFLATE window reset across consecutive `Publish Group` streams and zero-length frames,
  - unknown/reserved `PUBLISH` `Flags` bits closing the link with `PROTOCOL_VIOLATION`,
  - oversized `Inflated Size` (> 32 MiB) and `wire_len > deflateBound(inflated)` rejected before allocation,
  - declared-vs-actual inflated length mismatch resetting only the affected `Publish Group` with `WRONG_SIZE`, and malformed/final DEFLATE block resetting with `MALFORMED_TRACK`.
- Run `just check`, `just drafts check`, and `just test interop --changed origin/main`.

Public API: none (enables existing `Compression::Deflate` tracks on `Service::MoqPush`). Wire: breaking within unpublished `kixel-00-wip` (`PUBLISH` adds `Flags (8)` with `0x2 = Deflate`; `Publish Frame` adds conditional `[Inflated Size (i)]`).

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - moves push wire codecs into `rs/moq-wire-lite` and adapts `link::push` onto the Rattle track core

## Closes

- [#15271](https://github.com/moq-dev/moq/issues/15271)

## Related

- [Push and listen from browsers over kixel-00-wip](/quest/0.23/kixel-net/js-kixel-push.md) - JS `Service::MoqPush` counterpart matching this `PUBLISH` `Deflate` wire framing
- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip and unified Rust/JS session APIs](/quest/0.23/moq-publish.md) - aligns `moq-lite-08-wip` `PUBLISH` framing with `kixel-00` `PUBLISH` `Flags`
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - ports `Service::MoqPush` (including `Deflate` framing) to native Rattle in `0.24`
