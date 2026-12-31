# [S] Separate WHIP simulcast layers by (mid, rid) in moq-webrtc

## Goal

Key `moq-webrtc`'s ingest pipeline by `(Mid, Option<Rid>)` instead of `Mid` alone so each accepted WHIP simulcast video layer publishes as its own MoQ video rendition with independent frame ordering, RTCP sender-report clock sync, and PLI keyframe requests, while opening per-RID bridges lazily for `Rids::Specific`, fixing dormant-layer NTP sync deadlocks, and bounding untrusted peer RID state (unblocking `moq-dev/obs` `@moq/obs` `kind: "whip"` multi-rendition simulcast).

Non-goals: adding SDP renegotiation support (`moq-webrtc` WHIP never renegotiates, `rs/moq-webrtc/src/server/whip.rs:188`), changing `moq-webrtc`'s public API or MoQ/hang wire or catalog formats, adding WebRTC egress simulcast, or editing `moq-dev/obs` in this repository.

## Plan

Decided 2026-12-30 (maintainer, `/quest-import` [#15065](https://github.com/moq-dev/moq/issues/15065)): ✅ plan `[S]` in `quest/0.23.x/webrtc-whip-simulcast-rid.md` to key WHIP ingest by `(mid, rid)`, open per-RID bridges lazily, fix dormant-layer NTP deadlock in `establish_ntp_epoch`, and bound untrusted RID handling across `Rids::Any`/`Rids::Specific` (rejected: planning in `0.22.0` ahead of `0.23.0`; stripping `a=simulcast`/`a=rid` in SDP, which causes OBS `whip_output` to abort; closing `#15065`).

### Traced baseline

- **Session event dispatch drops `rid`**: In `rs/moq-webrtc/src/session.rs:344-364`, `Event::MediaData` reads `(data.mid, data.rid)` (`:347`), builds `Ingested` with `mid` only (`:348-354`), and passes `rid` only to `request_keyframe` (`:356`). `Event::SenderFeedback` (`:360-364`) calls `ingest.observe(feedback.mid, feedback.sender_info)`, dropping `feedback.rid: Option<str0m::media::Rid>`.
- **Ingest state keyed by `Mid` alone**:
  - `handle_media` (`rs/moq-webrtc/src/session.rs:379-443`) opens one `Line` per `mid` on `Event::MediaAdded`, ignoring `media.rids_rx()` (whereas `IngestRate::send_remb` at `:518-529` already inspects `media.rids_rx()` for `Rids::Specific(rids)`).
  - `IngestOrder::lines` (`:630`), `IngestClock::tracks` (`:754`), `Bridges::inner` (`:935`), and `IngestSink::{on_track, on_discontinuity, on_frame}` (`rs/moq-webrtc/src/ingest.rs:47-105`) are all keyed by `str0m::media::Mid`.
  - When a WHIP offer advertises simulcast layers on one video `m=` line (`sdp::Lines::Every`, `rs/moq-webrtc/src/server/whip.rs:211`), all layers collide on the single `(mid)` bridge, `IngestOrder` line, and `IngestClock` entry.
- **Catalog and track naming**: Every video bridge (`rs/moq-webrtc/src/codec/h264.rs:15-21`, `h265.rs:16-23`, `av1.rs:16-23`, `vp8.rs:15-18`, `vp9.rs:15-18`, and `DeferredVideo` in `rs/moq-webrtc/src/codec/mod.rs:125-177`) already mints a unique MoQ track name via `broadcast.unique_track(...)` and registers its own rendition via `catalog.reserve()`, deriving resolution and codec config from that track's own bitstream. Because `h264`, `h265`, and `av1` call `catalog.reserve()` inside `Bridge::new` and `DeferredVideo` still creates the broadcast track immediately, opening bridges eagerly for every advertised RID would publish empty ghost tracks or stall catalog readiness when a simulcast layer stays dormant.
- **NTP epoch deadlock hazard**: `IngestClock::establish_ntp_epoch` (`rs/moq-webrtc/src/session.rs:845-866`) waits until `self.tracks.len() >= 2` and every entry in `self.tracks.values()` has `(Some(sender), Some(media_us), Some(output_us))`. Under simulcast, a paused or dormant RID that either sent an early RTCP SR without media or sent frames without an SR blocks `establish_ntp_epoch` permanently for audio and active video layers.
- **Peer resource bounds and str0m `Rids::Any` behavior**: `rs/moq-webrtc/src/sdp.rs:48` bounds offers to `MAX_SECTIONS = 256` media sections, matching the catalog rendition ceiling. Crucially, `str0m` 0.26.0 (`src/change/sdp.rs:1285-1293`) sets `media.rids_rx()` to `Rids::Any` (not `Rids::None`) for every ordinary non-simulcast received `m=` line without `a=rid`, and sets `Rids::Specific(rids)` whenever `a=rid` is present. Treating `Rids::Any` as lazy multi-RID simulcast would defer normal single-layer audio and video tracks to their first frame (breaking today's joint `catalog.reserve()` gating so an initial catalog could be audio-only) and let a hostile peer on a non-simulcast line spawn extra RID tracks. Conversely, a hostile SDP offer with many `a=rid` lines on `Rids::Specific` is not yet bounded per `mid` or across total active ingest bridges.

### Approach

1. **Key ingest state by `TrackKey = (str0m::media::Mid, Option<str0m::media::Rid>)`**:
   - Define a crate-private key type (or tuple alias `(str0m::media::Mid, Option<str0m::media::Rid>)`) and re-key `IngestOrder::lines`, `IngestClock::tracks`, `Bridges::inner`, and `IngestSink::{on_track, on_discontinuity, on_frame}` (`rs/moq-webrtc/src/session.rs:549-975`, `rs/moq-webrtc/src/ingest.rs:47-105`). Single-layer audio and video tracks keep `(mid, None)`.
   - Thread `data.rid` into `Ingested` (`rs/moq-webrtc/src/session.rs:344-359`) and `feedback.rid` into `Ingest::observe` (`rs/moq-webrtc/src/session.rs:360-364`).
2. **Inspect `media.rids_rx()` and open `Rids::Specific` simulcast layers lazily with hard bounds**:
   - Store per-`mid` negotiated ingest metadata (kind, codec, `audio_params`, `pli`, and the `Rids` policy from `media.rids_rx()`) when `handle_media` runs (`rs/moq-webrtc/src/session.rs:379-443`).
   - For non-simulcast lines (`Rids::Any` and `Rids::None`, since `str0m` reports `Rids::Any` on every received SDP line without `a=rid`): open `(mid, None)` eagerly on `MediaAdded`, preserving today's joint `catalog.reserve()` gating for single-layer audio and video publishes. Drop frames and sender reports carrying `Some(rid)` on these lines so a hostile peer cannot spawn extra RID tracks or allocate unbounded state in `IngestOrder`, `IngestClock`, or `Bridges`.
   - For simulcast lines (`Rids::Specific(allowed)`): defer `sink.on_track((mid, Some(rid)), ...)` and `IngestOrder::open((mid, Some(rid)), ...)` until the first frame arrives for each allowed `rid`, so dormant or unstarted simulcast layers never create ghost tracks or hold unresolved `catalog.reserve()` entries that block audio catalog publication.
   - Enforce untrusted-peer bounds on `Rids::Specific(allowed)` per `AGENTS.md`: drop any frame or sender report whose `rid` is `None` or not in `allowed`, and cap both accepted RIDs per `mid` (at a documented limit well above real simulcast use, e.g. 16) and session-wide active ingest bridges (aligned with `MAX_SECTIONS = 256` in `rs/moq-webrtc/src/sdp.rs:48`), dropping surplus RIDs without panicking or allocating unbounded state. `IngestRate::send_remb` (`rs/moq-webrtc/src/session.rs:518-529`) already matches this `Rids::Specific(rids)` vs `vec![None]` split and needs no `Rids::Any` multi-RID expansion.
3. **Fix `IngestClock::establish_ntp_epoch` for dormant and staggered simulcast layers (`rs/moq-webrtc/src/session.rs:750-867`)**:
   - Ignore `Event::SenderFeedback` for unknown or disallowed `(mid, rid)` keys so an unstarted or rejected RID never inserts a half-initialized `IngestTrackClock` entry.
   - Update `establish_ntp_epoch()` so a paused or dormant simulcast layer without both media and SR cannot deadlock NTP alignment for audio and active video layers, while still avoiding premature lock before other publishing `mid`s have reported:
     - Once at least 2 tracks are ready (have `sender`, `last_media_us`, and `last_output_us`) AND every `mid` that has already published frames has at least one ready `(mid, rid)` track (so two video RIDs on `mid 1` do not lock the epoch ahead of an already-publishing audio `mid 0` that has not sent its first SR yet), compute `ntp_epoch_us` as the minimum `sender.capture_time_us(media_us) - output_us` across all ready tracks.
     - Any simulcast layer that wakes up or receives its first SR after `ntp_epoch_us` is established transitions smoothly on its next keyframe via `normalize`'s existing `mapped.max(last + 1)` and `deferred`/`stepped` discontinuity handling (`rs/moq-webrtc/src/session.rs:825-835`).
4. **Tests and verification (`rs/moq-webrtc/src/session/test.rs`, `rs/moq-webrtc/src/ingest.rs`, `rs/moq-webrtc/src/tests/`)**:
   - Unit tests for `IngestOrder`, `IngestClock`, and `Ingest`:
     - independent keyframe gating, late-frame dropping, and per-`(mid, rid)` PLI throttling across 2-3 RIDs on the same `mid`;
     - single-layer `rid: None` parity;
     - RTCP SR NTP alignment with audio + active video RID + one dormant/paused video RID (verifying audio and active video lock NTP without deadlocking, and verifying a late-waking RID aligns cleanly without rewinding);
     - negative test proving two active video RIDs do not prematurely lock NTP ahead of an already-publishing audio `mid` awaiting its first SR;
     - hostile/unbounded RID tests: unexpected `Some(rid)` on non-simulcast `Rids::Any` and `Rids::None` lines (verifying they are dropped and `(mid, None)` stays eager), unadvertised `rid` or `rid: None` under `Rids::Specific`, and `Rids::Specific` offers exceeding the per-`mid` and session-wide bridge caps (asserting bounded map sizes in `IngestOrder`, `IngestClock`, and `Bridges`).
   - End-to-end str0m WHIP simulcast tests:
     - 2 and 3 RIDs publishing distinct coded video resolutions on one video `m=` line plus audio, arriving interleaved and out of order, asserting each active RID creates its own unique MoQ track and catalog rendition with matching resolution and zero cross-layer frame mixing, while an advertised but dormant RID emits no ghost rendition and does not block audio catalog;
     - per-RID PLI keyframe request targeted to the specific keyless RID;
     - single-layer (`rid: None`) WHIP regression check;
     - clean teardown (`finish()` and linger) finalizing every opened RID bridge.
   - Validate with `cargo test -p moq-webrtc`, `just check`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15065](https://github.com/moq-dev/moq/issues/15065)
