# [S] Fix rattle/moq_wire_ietf subgroup FIN to honor header.has_end without masking resets

## Goal

Fix `rattle/moq_wire_ietf` and the permanent `rattle/moq_wire_lite{,06,07}` compatibility adapters (and carry the clean-unproven-FIN vs reset distinction cleanly through `rattle/live_track`, `rattle/track_bridge`, `rattle/track_reader`, and `rattle/moq_lite08`) so:
1. **Ingress (`moq_wire_ietf/src/lanes.rt`, `moq_lite08/src/session.rt`):** A `moq-transport` subgroup stream closing with plain FIN emits `Finish::Whole { end_ts }` **only** when the subgroup header set `has_end` (`0x08` `CONTAINS_END_OF_GROUP`) or an explicit `EndOfGroup` object status was received; a clean FIN with `has_end == false` and no `EndOfGroup` (and a received `moq-lite-08` bare FIN) emits `Finish::Closed`, while a stream reset or dropped session emits `Finish::Cut`.
2. **Cache & late-reader soundness (`track_bridge`, `track_reader` -> `group_cache`):** Both `Finish::Closed` (`Cause::Closed`) and `Finish::Cut` (`Cause::Truncated`) from any upstream peer store as `group_cache::group::Cut::Truncated` and count as cut in `track_reader::reader::is_cut` (never a proven `GROUP_END` boundary and never a direct cache hit when upstream is reachable), eliminating the cache-soundness violation introduced in [#14931](https://github.com/moq-dev/moq/pull/14931).
3. **Single-hop and multi-hop egress (`moq_wire_ietf/src/serve.rt`, `moq_lite08/src/serve.rt`):** Outbound `moq-transport` and `moq-lite-08` streams forward `End::Incomplete(Cause::Declared | Cause::Closed)` with a plain non-claiming FIN (matching `rs/moq-net/src/ietf/publisher/payload.rs:418-422` and `drafts/draft-lcurley-moq-lite.md:140`), while resetting the stream for `End::Incomplete(Cause::Truncated)` (and `Step::Evicted`) so upstream resets between frames or dropped sessions propagate as resets even across multi-relay `moq-lite-08` hops.

Non-goals: adding `DYNAMIC_GROUPS` / `NEW_GROUP_REQUEST`, expanding Draft-18 features, or adding full `.antt` wire-codec proofs across `moq_wire_ietf*`.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Fix `rattle/moq_wire_ietf`'s unproven-FIN group-completion bug ahead of `cutover-rs.md` (and gate `cutover-rs.md` on it) to preserve `AGENTS.md`'s proven-boundary cache rule and Settled Decision #9 in [moq-net-redesign/README.md](/quest/0.23/moq-net-redesign/README.md), while preserving clean bare-FIN forwarding and propagating upstream resets end-to-end across `moq-lite-08` and `moq-transport` hops.

### Evidence

- `rattle/moq_wire_ietf_data/src/subgroup.rt:18,41,170` decodes `has_end: bool` from bit `0x08` (`HAS_END` / `CONTAINS_END_OF_GROUP`) of the MOQT subgroup header.
- `rattle/moq_wire_ietf/src/lanes.rt:623-633` (`conclude_lane`) ignores `header.has_end` completely and unconditionally calls `self.end_group(&mut lane, source, engine)` (`lanes.rt:355-363`), which always emits `Finish::Whole { end_ts: current.assembly.end_ts }`. Any upstream subgroup closed with bare FIN and `has_end == false` (no `EndOfGroup`) is falsely cached as a proven `GROUP_END` boundary.
- `rattle/track_bridge/src/line.rt:82-87,710-716,937-941` (`Finish::{Whole, Cut}`, `Part::No`, `end_dead`), `rattle/live_track/src/ring.rt:16-21` (`Cause::{Declared, Truncated}`), and `rattle/track_reader/src/reader.rt:473-474` (`is_cut`) currently collapse a clean unproven FIN and an upstream reset/lost session (`lanes.rt:699`, `line.rt:464`) into the same `End::Incomplete(Cause::Truncated)`.
- `rattle/moq_wire_ietf/src/serve.rt:459,517-520` resets on every `End::Incomplete(_)` (which can drop tail frames of a clean bare-FIN publisher, unlike `rs/moq-net/src/ietf/publisher/payload.rs:418-422`), whereas `rattle/moq_lite08/src/serve.rt:743-744` writes a bare FIN for every `End::Incomplete(_)` (which would turn an upstream `Cause::Truncated` reset into a clean FIN on the next relay hop if `moq_lite08/src/session.rt:648` maps bare FIN to `Finish::Closed`).

### Steps

1. **Carry the clean-unproven-FIN vs reset distinction through core Rattle crates (`rattle/live_track`, `rattle/track_bridge`, `rattle/track_reader`):**
   - Add `Cause::Closed` (clean stream FIN without completion proof) to `live_track::ring::Cause` alongside `Declared` and `Truncated`, and add `Finish::Closed` to `track_bridge::line::Finish` alongside `Whole { end_ts }` and `Cut` (reset/lost session).
   - **Seam handover preservation (`rattle/track_bridge/src/line.rt:710-716,937-941`):** For a peer source reporting `Finish::Closed`, do **not** terminate the group immediately (which would stop a second handover source from finishing it); instead remember `Closed` in the seam (e.g., `Part::Closed` distinct from `Part::No`) so `end_dead` (`line.rt:937-941`) emits `End::Incomplete(Cause::Closed)` if no source completed it and the surviving/most-progressed source ended via `Part::Closed`, or `End::Incomplete(Cause::Truncated)` if cut by reset/session loss (`Part::No`). Local sources (`cause(from.via) == Cause::Declared`) still end immediately with `End::Incomplete(Cause::Declared)`.
   - **Cache & late-reader soundness (`rattle/track_bridge`, `rattle/track_reader/src/reader.rt:473-474`):** Keep `group_cache::group::Cut` unchanged (`Declared | Truncated`), mapping BOTH `Cause::Closed` and `Cause::Truncated` from any peer source to `group_cache::group::Cut::Truncated`. Explicitly update `is_cut` at `rattle/track_reader/src/reader.rt:473-474` to match `matches!(track.end_of(key), Some(ring::End::Incomplete(ring::Cause::Truncated | ring::Cause::Closed)))` so a late reader reaching a `Closed` group in `LiveTrack` still asks upstream (`reader.rt:375`) rather than treating it as whole.
   - Update `rattle/live_track`, `rattle/track_bridge`, and `rattle/track_reader` specs and proofs.
2. **Preserve reset vs clean-FIN across `moq-lite-07` and `moq-lite-08` hops (`rattle/moq_wire_lite{,06,07}`, `rattle/moq_lite08`):**
   - In `rattle/moq_wire_lite/src/feed.rt`, map `Over::Closed` from a bare `moq-lite-07` FIN to `Finish::Closed`, while retaining the key in `self.cut`, and reserve `Finish::Cut` for reset/lost-session paths. Leave `rattle/moq_wire_lite06/src/peer.rt:1129` as is because pre-lite-07 versions use a bare FIN as the proven group end, while `rattle/moq_wire_lite07/src/peer.rt:890` already reports `Over::Closed` for the unproven case.
   - In `rattle/moq_wire_lite/src/serve.rt`, send a plain FIN for `Cause::Declared | Cause::Closed` and reset only for `Cause::Truncated`, so a 0.22 `moq-lite-07` publisher's bare FIN survives the compatibility hop without becoming a reset or a falsely proven end.
   - In `rattle/moq_lite08/src/serve.rt:740-750`, send a bare FIN (`None` -> `frame::End::Incomplete`) **only** for `End::Incomplete(Cause::Declared | Cause::Closed)` (when `self.at.next > 0`), and reset the stream (`Going::Lost(StreamError::Cancel)`, matching `drafts/draft-lcurley-moq-lite.md:140` and shipped `rs/moq-net/src/lite/publisher/serve_group_test.rs:551-572`) for `End::Incomplete(Cause::Truncated)`.
   - In `rattle/moq_lite08/src/session.rt:646-650`, map a received bare FIN (`Got::Last(ring::End::Incomplete(_))`) to `Finish::Closed`, while stream reset / session drop continues to emit `Finish::Cut`.
3. **Enforce `has_end` / `EndOfGroup` proof on inbound `moq-transport` FIN (`rattle/moq_wire_ietf/src/lanes.rt`):**
   - In `conclude_lane`, inspect `What::Group { header, .. }` (and whether an explicit `EndOfGroup` / `EndOfTrack` already ended the group):
     - If `header.has_end` is `true`, emit `Finish::Whole { end_ts }`.
     - If `header.has_end` is `false` and no `EndOfGroup` status object arrived, emit `Finish::Closed` (never `Finish::Whole`).
   - Keep `lose()` (`lanes.rt:699`) and session drop emitting `Finish::Cut` (`Cause::Truncated`).
   - Audit `rattle/moq_wire_ietf/src/pull.rt:931-933` (`joint` group completion when `PUBLISH_DONE` arrives) and `read_fetch` (`lanes.rt`) to confirm no other unproven FIN path promotes an unproved group to `Finish::Whole`.
4. **Distinguish clean unproven FIN from reset on outbound `moq-transport` subgroup streams (`rattle/moq_wire_ietf/src/serve.rt`):**
   - In `serve.rt:518`:
     - On `Step::End(End::Incomplete(Cause::Declared | Cause::Closed))`, because the stream header was written with `has_end: false` and no `EndOfGroup` status object is sent, close the stream cleanly with `out.finish(*stream)` (preserving tail delivery without claiming group completion, matching `rs/moq-net/src/ietf/publisher/payload.rs:418-422`).
     - On `Step::End(End::Incomplete(Cause::Truncated)) | Step::Evicted { .. }`, keep `out.reset(*stream, stream::TOO_FAR_BEHIND)` so upstream stream resets (including resets cleanly between frames) and lost sessions reach downstream `moq-transport` viewers as resets.
   - Confirm outbound `Step::End(End::Complete { .. })` continues to send an explicit `EndOfGroup` status object (or `has_end: true`) across drafts 18/20/22/23.
5. **Add single-hop and multi-hop regression coverage (`rattle/ietf_cases`, `rattle/lite08_cases`, `rattle/bridge_cases`):**
   - Single-relay (`ietf_cases`, drafts 18/20/22/23):
     - Subgroup stream with `has_end = true` + FIN becomes `Complete` (cacheable as proven boundary).
     - Subgroup stream with `has_end = false` + explicit `EndOfGroup` status + FIN becomes `Complete`.
     - Subgroup stream with `has_end = false` + plain FIN (no `EndOfGroup`) becomes `Cut::Truncated` in the cache (late readers still ask upstream when reachable) AND forwards cleanly to a downstream `moq-transport` viewer via plain FIN without resetting the stream.
     - Upstream `moq-transport` stream reset **between frames** (e.g., after frame 5 of 30) or dropped upstream session reaches a downstream `moq-transport` viewer as a stream reset (never a clean FIN).
   - Two-relay mesh (`ietf_cases` / `lite07_cases` / `lite08_cases`):
     - Upstream resets between frames -> Relay A -> `moq-lite-08` hop -> Relay B -> `moq-transport` viewer observes a stream reset (never a clean FIN).
     - Upstream sends bare FIN (`has_end = false`, no `EndOfGroup`) -> Relay A -> `moq-lite-08` hop -> Relay B -> `moq-transport` viewer receives every frame via plain FIN while both relay caches store `Cut::Truncated` and late readers still ask upstream.
   - A `moq-lite-07` bare FIN -> `moq_wire_lite07` -> `moq-lite-08` or `moq-transport` viewer receives every frame via plain FIN, while the relay cache stores `Cut::Truncated` and late readers still ask upstream. The reverse `Cause::Closed` path must also stay a plain FIN through `moq_wire_lite`.
   - Handover (`bridge_cases`): a peer source ending with `Finish::Closed` during a route handover still lets the second source finish the group with `Finish::Whole` (or more frames).
6. **Refresh MIR and verify:**
   - Run `snek prove --write` and `snek upload` (`SNEK_R2_*` from `bws`) for every affected harness (`live_cases`, `bridge_cases`, `ietf_cases`, `lite08_cases`, and any downstream crate whose `sources.sha256` changes).
   - Verify `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust` (debug, release, ASan, Miri), and `just ci`.

Public API: none. Wire: none (aligns adapter receipt and multi-hop forwarding semantics with MOQT `CONTAINS_END_OF_GROUP`, `EndOfGroup`, `draft-lcurley-moq-lite.md:140`, and shipped `rs/moq-net`).

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - ships `moq_wire_ietf`
- [#14931](https://github.com/moq-dev/moq/pull/14931) - PR that introduced `rattle/moq_wire_ietf`

## Hosts

- linux - `snek prove --check` and MIR upload run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
