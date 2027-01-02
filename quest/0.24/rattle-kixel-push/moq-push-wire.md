# [M] Implement Service::MoqPush wire codecs and bounded Counted group accounting in Rattle

## Goal

Implement modular `#![never_panics]`, `#![total]`, memory-bounded Rattle crates (`<= ~1,000` LOC each, e.g. `rattle/moq_push_wire` and `rattle/moq_push_account`) directly in `moq-dev/moq` for `Service::MoqPush` wire codecs (`0x30` Publish Group stream header, `0x32` `PUBLISH` with relay-verified `Metadata`, `PUBLISH_OK`, `PUBLISH_UPDATE`, `PUBLISH_REFUSE`, `PUBLISH_END`, and `PUBLISH_DROP`) and the bounded `Counted` group-accounting state machine (`RECENT = 1024`), proven in 64-bit Rattle MIR with bidirectional Rust parity tests against `rs/moq-net/src/lite/push.rs`, `rs/moq-net/src/lite/group.rs`, `rs/moq-net/src/link/push/account.rs`, and `drafts/draft-lcurley-kixel.md`.

Non-goals:
- Implementing the stateful `Service::MoqPush` publisher/listener/switch driver (handled by [moq-push-session.md](/quest/0.24/rattle-kixel-push/moq-push-session.md)).
- Porting standalone `moq-lite-08-wip` edge `PUBLISH` or IETF `SUBSCRIBE_TRACKS(FORWARD = 1)` bridges ([moq-publish.md](/quest/0.23/moq-publish.md)).
- Cutting `rs/moq-net` or `js/net` over to the Rattle codecs or changing any public API or wire format (`Public API: none. Wire: none.`).

## Plan

Runs in parallel with [kixel-link-driver.md](/quest/0.24/rattle-kixel-push/kixel-link-driver.md) as soon as [kixel-link-wire.md](/quest/0.24/rattle-kixel-push/kixel-link-wire.md) lands. Re-verify the preserved `Service::MoqPush` codecs in `rs/moq-wire-lite` (moved from `rs/moq-net/src/lite/` by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)), `rs/moq-net/src/link/push/account.rs`, and `drafts/draft-lcurley-kixel.md` on `main` when starting (including any `Version::Kixel` Group Stream timing-only metadata changes from [timing-only-metadata.md](/quest/0.23/kixel-net/timing-only-metadata.md)).

- **`Service::MoqPush` wire codecs (`rattle/moq_push_wire`, matching `rs/moq-net/src/lite/push.rs` and `drafts/draft-lcurley-kixel.md` `#push-messages`):**
  - Stream type constants: `GROUP = 0x30` (unidirectional Publish Group stream carrying `Publish ID`, `Group Start`, and `Frame Start`, plus conditional `[Inflated Size (i)]` on each `Publish Frame` when `Deflate` is set, matching `lite::Group` under `Version::Kixel` and [push-track-deflate.md](/quest/0.23/kixel-net/push-track-deflate.md)) and `PUBLISH = 0x32` (bidirectional Publish stream).
  - **`PUBLISH` message:** `Broadcast Path`, `Track Name`, `Publisher Identity` (`1..=256` bytes) + `Minted` (`0`/`1`), `Publisher Epoch`, optional `Listener Identity` (empty = any) + `Listener Minted` (`0` when absent), optional `Listener Node ID` (`Relay = 0` = any), `Publisher Priority` (wire byte `priority ^ 0x80`), `Publisher Max Age` (`0` = none, else `ms + 1`), `Timescale` (`0` = none, else non-zero), `Flags (8)` (`0x2 = Deflate`, rejecting any unknown/reserved bits with `PROTOCOL_VIOLATION`), `Publish ID`, and trailing `Metadata` decoded via `rattle/kixel_link_wire` as `Result<Option<Metadata>, InvalidMetadata>` so invalid metadata spoils only that `PUBLISH` (`RefuseCode::INVALID_METADATA = 0x6`) and never closes the link.
  - **`Answer` (first response on a Publish Stream):** typed `PUBLISH_OK` (`0x0`, carrying `Tune`: `Subscriber Priority`, `Group Order`, `Max Delay` where `0` = none else `ms + 1`) and `PUBLISH_REFUSE` (`0x1`, 32-bit `RefuseCode`: `0x0` `REFUSED`, `0x1` `UNAUTHORIZED`, `0x2` `UNROUTABLE`, `0x3` `NO_CAPACITY`, `0x4` `NOT_SUPPORTED`, `0x5` `UNINTERESTED`, `0x6` `INVALID_METADATA`, and `0x40+` application codes preserved unchanged).
  - **Subsequent Publish Stream messages:** untyped listener `PUBLISH_UPDATE` (`Tune`), and typed publisher `Report` (`PUBLISH_END = 0x0` carrying `Group Stream Count`; `PUBLISH_DROP = 0x1` carrying `Group Start`).
  - Enforce exact length checks on every message except the isolated trailing `Metadata` slice of `PUBLISH`, and reject invalid `Minted` flags (e.g. `Listener Minted = 1` with empty `Listener Identity`), unknown/reserved `PUBLISH` `Flags` bits, invalid `Group Order`, `Timescale = 0` vs invalid non-zero bounds, oversized compressed frame declarations (`inflated > 32 MiB` or `wire_len > deflateBound(inflated)`), and `RefuseCode > u32::MAX`.
- **Bounded `Counted` group accounting (`rattle/moq_push_account`, matching `rs/moq-net/src/link/push/account.rs`):**
  - Implement `Counted` with `RECENT = 1024` and `limit = groups.max(RECENT)`: `known` map (`start -> Option<pass>`, where `None` means a live stream currently carries `start` and `Some(pass)` means the latest closed/dropped pass), bounded `past` FIFO queue (`(start, pass)`), monotonic `passes`, and `total` count.
  - Operations: `new(groups)`, `total()`, `dropped(start)`, `arrived(start) -> bool` (returns `only`, whether this stream owns the active slot for `start`), and `closed(start)` (called only when `only == true`).
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across all codec and accounting functions.
  - Prove encode-decode round-trip and length/bounds invariants for `PUBLISH`, `Answer`, `Tune`, `Report`, and `0x30` `Group` headers.
  - Prove `Counted` invariants:
    - Each owning (`only`) stream's `start` stays in `known` with `None` while that owning stream is open, so any `PUBLISH_DROP(start)` arriving within `limit` past events before the owning stream arrives, while the owning stream is open, or within `limit` past events after it closes never double-counts that group.
    - A duplicate `arrived(start)` while an owning stream is already open returns `only = false`, leaves `total` unchanged, and does not clear the owning stream's tracking on close.
    - FIFO eviction strictly bounds `past.len() <= limit` and `known.len() <= active_streams + limit` without ever evicting an entry whose `known` pass was superseded by a newer stream or report.
    - `total` is monotonically non-decreasing and increments at most once per `dropped`/`arrived` call.
- **Parity tests, docs, and MIR upload:**
  - Add permanent bidirectional Rust parity tests against the preserved `Service::MoqPush` codecs in `rs/moq-wire-lite` and `rs/moq-net/src/link/push/account.rs` (round-trips, malformed `Metadata` isolation vs link-fatal framing errors, unknown `RefuseCode` pass-through, and `Counted` interleavings across `arrived`/`dropped`/`closed`, duplicates, and `> 1024` evictions).
  - Document the explicit trust boundary (Rattle proves 64-bit MIR only; `mir2rs`, ASan/Miri, and `rs/moq-net` parity tests remain tested only).
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and confirm `snek upload --check` and `just ci` pass.

Public API: none. Wire: none.

## Required

- [Implement kixel-00-wip link control and Metadata codecs in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-wire.md) - provides `Metadata` wire encoding/validation and shared `kixel-00-wip` varint/target helpers

## Related

- [Port kixel-00-wip link control and Service::MoqPush (PUBLISH) to native Rattle](https://github.com/moq-dev/moq/issues/14679) - parent tracking issue (closed by this epic's `README.md`)
- [Implement sans-IO Service::MoqPush publisher and listener state machines in Rattle](/quest/0.24/rattle-kixel-push/moq-push-session.md) - builds publisher and listener state machines on top of these codecs and `Counted` proofs
- [Remove metadata frame sizes and serve timing-only metadata from moq-transcode](/quest/0.23/kixel-net/timing-only-metadata.md) - `0.23` `Version::Kixel` timing-only metadata framing context to verify on `main`
- [Support per-track Compression::Deflate on Service::MoqPush](/quest/0.23/kixel-net/push-track-deflate.md) - `0.23` `PUBLISH` `Flags` (`0x2 = Deflate`) and conditional `Publish Frame` `Inflated Size` wire spec

## Hosts

- linux - proving Rattle/AnTT contracts and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
