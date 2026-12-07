# [M] Specify compose.json in draft-lcurley-moq-compose and hang::compose

## Goal

`drafts/draft-lcurley-moq-compose.md`, `rs/hang` (`hang::compose`), and
`js/hang` (`@moq/hang/compose`) specify and implement version 1 of the opt-in
timed `compose.json` track format referencing independent broadcasts, leaving
`drafts/draft-lcurley-moq-hang.md` and `Catalog` untouched.

## Plan

Follow the 2026-12-02 replan decisions in
[the epic](/quest/m3/layers/README.md) (replacing the closed inline-catalog
draft in [moq-dev/moq#10430](https://github.com/moq-dev/moq/pull/10430)):

- **Draft (`drafts/draft-lcurley-moq-compose.md`):** standalone `-wip` draft
  (like `moq-mpegts`, `moq-e2ee`, and `moq-flate`) specifying the `compose.json`
  track and its discovery convention (opt-in by caller or `.compose` broadcast
  suffix on the final path segment; optional fallback `catalog.json` on the
  same broadcast for non-compositing players, always in hang format since the
  `.compose` suffix replaces the `.hang`/`.msf` format suffix, with no pointer
  in `catalog.json`).
- **Framing & timing:** timed `moq-json` snapshot track (`compose.json`,
  compressed via transport DEFLATE), where frame 0 of each group is a full JSON
  snapshot and every later frame in the group is an RFC 7396 merge patch (a
  new full snapshot always opens a new group).
  Each frame takes effect at its timestamp on the composition broadcast's clock.
  An untimed `compose.json` track or an unsupported `version` fails loudly with
  a typed error.
- **Schema (version 1):**
  - `version`: required `1` (unsigned safe integer).
  - `start`: required nonnegative JSON-safe integer in microseconds on the
    composition clock (anchor for keyframe `at` times so mid-animation updates
    such as drift patches do not restart animations).
  - `canvas`: optional `{ width, height }` (positive unsigned 32-bit integers).
  - `sources`: optional map of source ID to `{ broadcast, offset?, priority?,
    toggle?, sound? }`:
    - `broadcast`: required relative broadcast path contained under the
      consumer's root (`Path::try_resolve`), never escaping above root. The
      empty path `""` names the composition broadcast itself (`"."` names its
      parent, per relative resolution). No `instance` or `identity` field.
    - `offset`: optional signed JSON-safe integer microseconds (default `0`)
      added to the source's PTS (after timescale conversion) to obtain
      composition time.
    - `priority`: optional signed 8-bit integer (default `0`) adjusting normal
      track subscription priority, saturating at limits.
    - `toggle`: optional boolean (default `false`) permitting viewers to turn
      the source off and release its subscriptions.
    - `sound`: optional `{ gain, muted?, pan?, delay? }` (`gain >= 0`,
      `muted` default `false`, `pan` in `-1..=1` default `0` with constant-power
      mono and near-unity stereo panning rules, `delay` nonnegative JSON-safe
      integer microseconds default `0`).
    - Listing a source never subscribes to it; each source keeps its own catalog
      and PTS timeline; multiple pictures referencing a source share one
      subscription.
  - `pictures`: optional back-to-front array of `{ source, rect, visible?,
    crop?, opacity?, keyframes? }` (uniform for all drawn sources, including
    the broadcast's own media through an ordinary source whose `broadcast` is
    `""`; omitting `canvas` and
    `pictures` represents an audio-only mix; specifying non-empty `pictures`
    without `canvas` is malformed):
    - `source`: must name a key in `sources`.
    - `rect`: `{ x, y, width, height }` in canvas pixels (positive `width` and
      `height`).
    - `visible`: optional boolean (default `true`).
    - `crop`: optional `{ left?, right?, top?, bottom? }` fractions in `0..=1`
      with opposing edges summing to `< 1`.
    - `opacity`: optional number in `0..=1` (default `1`).
    - `keyframes`: optional array ordered by nondecreasing `at` (nonnegative
      JSON-safe integer microseconds since `start`), each carrying optional
      `ease` (`linear`, `in`, `out`, `in_out` default), delta `x`/`y`/`width`/
      `height`, `crop`, and `opacity` (multiplying picture opacity, interpolated
      cleanly between poses).
- **Libraries & parity:** add `hang::compose` in `rs/hang` and
  `@moq/hang/compose` in `js/hang` with typed producer/consumer helpers over
  `moq-json` timed snapshots and shared cross-language parity fixtures covering
  PiP, split-screen/multiview, repeated source placement, a self source
  (`broadcast: ""`), audio-only mix,
  RFC 7396 merge-patch updates, and every malformed/refused case (escaping
  paths, missing source, pictures without canvas, untimed track, unknown
  version, duration strings, out-of-range fields). Keep `hang::catalog` and
  `drafts/draft-lcurley-moq-hang.md` unchanged.

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10930](https://github.com/moq-dev/moq/issues/10930)): ✅ support per-orientation picture placements (landscape/portrait) matched to the video rendition's aspect (rejected: keying placements by explicit rendition name or arbitrary aspect shape). Specify how a composition declares each orientation's canvas and picture placements, how a player selects the matching placement set for the rendition it picked, and that when a placement set for that orientation is absent, picture rendering falls back to the main rendition (the composition broadcast's optional fallback `catalog.json` video) alone while unmuted source audio remains subscribed and mixed.

## Waiting

- Maintainer (action): delete the stale upstream branch `quest/m3/layers/spec`
  (tip `b97b4d8b8a`, the head of the closed inline-catalog
  [moq-dev/moq#10430](https://github.com/moq-dev/moq/pull/10430)), which still
  holds this quest's claim so `quest start` refuses it; verify with
  `git ls-remote origin refs/heads/quest/m3/layers/spec` printing nothing.
