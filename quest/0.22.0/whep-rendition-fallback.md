# [M] Fall back to reachable catalog renditions in WHEP egress

## Goal

WHEP and WHIP-push egress in `rs/moq-webrtc/src/egress.rs` plays the highest-preference reachable video and audio rendition when a higher-preference rendition's referenced broadcast is refused or unannounced, starting the lower rendition as soon as discovery settles and upgrading on a keyframe if a higher rendition later comes online.

Non-goals: bitrate adaptation (ABR), SDP renegotiation, or widening session grants.

## Plan

Context: `pick` (`rs/moq-webrtc/src/egress.rs:300-310`) and `pick_audio` (`rs/moq-webrtc/src/egress.rs:367-374`) select only the single first enabled rendition with a valid reference, and `Pump::run` (`rs/moq-webrtc/src/egress.rs:568-715`) follows only that one broadcast. When `Source::follow` fails or the follower returns an error or `Event::Unannounced`, the line either clears its selection or stalls instead of trying lower renditions. Open PR [moq-dev/moq#13298](https://github.com/moq-dev/moq/pull/13298) adds `moq_mux::follow::Event::Unannounced` and `Identities::event()` in `rs/moq-mux/src/follow.rs` and updates `Pump::run` to consume `Event`.

Settled decision (maintainer): start the next reachable lower rendition as soon as discovery reports the top rendition unannounced (`Event::Unannounced`) or refused (event-driven, no fixed grace timer), and upgrade via keyframe switch when a higher rendition comes online.

- **Candidate list for both video and audio (`rs/moq-webrtc/src/egress.rs`)**:
  - Replace single-item `pick` / `pick_audio` with ordered candidate enumeration preserving catalog preference order from `catalog.video.enabled()` and `catalog.audio.enabled()`, filtered to negotiated formats and valid references.
  - Follow candidate broadcasts deduplicated by resolved broadcast path so at most one `Identities` follower runs per distinct referenced broadcast (catalogs are bounded to 256 renditions in [moq-dev/moq#13228](https://github.com/moq-dev/moq/pull/13228), and deduplicating by distinct path bounds follower count to unique broadcasts).
  - Track per-broadcast discovery state (discovering, online with its current `moq_net::broadcast::Consumer`, unannounced/offline, or failed/refused).
- **Selection, fallback, upgrade, and anti-flapping**:
  - Subscribe to media tracks ONLY for the chosen active rendition (plus the single pending `next` rendition during an active switch); never pre-subscribe to standby lower renditions.
  - Wait while higher-ranked candidates are still in initial discovery; once every candidate ranked ahead of an online candidate has resolved as unannounced, offline, or refused, pick that highest-ranked online candidate and subscribe.
  - When a higher-ranked candidate later emits `Event::Online`, subscribe it as `next` and upgrade cleanly on a keyframe (or audio frame) past `playhead` using the existing `Held` pacing and `Timeline` cutover logic.
  - When the active rendition's broadcast goes offline, fails, or its track ends, fall back immediately to the next highest-ranked online candidate.
  - Prevent flapping when a rendition repeatedly appears and disappears or fails on subscribe: keep the active serving rendition flowing until `next` yields a joinable frame past `playhead`, and do not re-attempt a failed subscribe for the same broadcast identity until a new identity arrives or a catalog update changes the target.
- **Tests** (`rs/moq-webrtc/src/egress/tests.rs` and `rs/moq-webrtc/src/tests/references.rs`):
  - Cover both video and audio lines for:
    - Top rendition refused (`Source::follow` error or follower `Unauthorized`) falls back immediately to the lower rendition.
    - Top rendition never announced (`Event::Unannounced`) starts the lower rendition as soon as discovery settles, without a fixed timer.
    - Top rendition announced late while the lower rendition plays upgrades on a keyframe past playhead without stepping backwards.
    - Top rendition lost mid-play falls back to the lower rendition, and repeated subscribe failures on the same identity do not flap.
    - Verify media tracks are subscribed only for the chosen rendition, not standby candidates.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13298](https://github.com/moq-dev/moq/pull/13298) to merge (adds `moq_mux::follow::Event::Unannounced` and `Identities::event()`)

## Closes

- [#13307](https://github.com/moq-dev/moq/issues/13307)

## Related

- [moq-dev/moq#13228](https://github.com/moq-dev/moq/pull/13228) - bounds catalog size and renditions at 256
