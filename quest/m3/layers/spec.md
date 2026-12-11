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
  - `layouts`: optional non-empty ordered array of `Layout`
    (`Vec<Layout>` / `Layout[]`); omitting it represents an audio-only mix,
    and an empty array is malformed (one representation per state). Each
    `Layout` is `{ canvas, pictures? }`:
    - `canvas`: required `{ width, height }` (positive unsigned 32-bit
      integers), so pictures without a canvas are unrepresentable.
    - `pictures`: optional back-to-front array (default empty) of `{ source,
      rect, visible?, crop?, opacity?, keyframes? }`, uniform for all drawn
      sources, including the broadcast's own media through an ordinary source
      whose `broadcast` is `""`. A main-only portrait view is a one-picture
      portrait layout.
  - Each picture:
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
- **Layout selection (`select_layout` / `selectLayout`):** a pure helper in
  `hang::compose` and `@moq/hang/compose` taking the layouts and an optional
  viewport `{ width, height }` and returning the chosen layout's index (none
  when `layouts` is omitted). It maximizes the fit
  `min(a_L/a_V, a_V/a_L)` between layout canvas aspect `a_L = W/H` and
  viewport aspect `a_V = w/h`, i.e. `min(W*h, w*H) / max(W*h, w*H)`, comparing
  candidates `i` and `j` by exact integer cross-multiplication
  (`min_i * max_j` vs `min_j * max_i`, each side a product of two `u64`s held
  in `u128` in Rust and `BigInt` in JS, never floats) so both languages agree
  bit for bit. The first entry wins ties and is chosen when no viewport is
  given. Viewport dimensions are positive integers (`NonZeroU32` in Rust; JS
  throws a `RangeError` on anything else), so a caller with a zero-size
  element passes no viewport. Selection never reads the fallback
  `catalog.json`; players letterbox or pillarbox the chosen canvas into the
  viewport.
- **Libraries & parity:** add `hang::compose` in `rs/hang` and
  `@moq/hang/compose` in `js/hang` with typed producer/consumer helpers over
  `moq-json` timed snapshots and shared cross-language parity fixtures covering
  PiP, split-screen/multiview, repeated source placement, a self source
  (`broadcast: ""`), audio-only mix, RFC 7396 merge-patch updates,
  `select_layout`/`selectLayout` cases (landscape and portrait layouts against
  landscape, portrait, square, and absent viewports; exact aspect ties where
  the first entry wins; near-ties that float rounding would misorder; maximal
  `u32` dimensions; a single layout for every viewport), and every
  malformed/refused case (escaping paths, missing source, a layout without
  `canvas`, an empty `layouts` array, top-level `canvas`/`pictures`, untimed
  track, unknown version, duration strings, out-of-range fields). Keep `hang::catalog` and
  `drafts/draft-lcurley-moq-hang.md` unchanged.

Orientation follows the epic's 2026-12-07 decision (revising the 2026-12-06
[moq-dev/moq#10930](https://github.com/moq-dev/moq/issues/10930) import): the
ordered `layouts` array and `select_layout`/`selectLayout` above replace
per-orientation placements matched to the picked video rendition and the
main-rendition fallback (rejected: optional `portrait` beside a default layout;
a keyed `{ landscape?, portrait? }` map; orientation from the fallback
`catalog.json` rendition).

## Waiting

- Maintainer (action): delete the stale upstream branch `quest/m3/layers/spec`
  (tip `b97b4d8b8a`, the head of the closed inline-catalog
  [moq-dev/moq#10430](https://github.com/moq-dev/moq/pull/10430)), which still
  holds this quest's claim so `quest start` refuses it; verify with
  `git ls-remote origin refs/heads/quest/m3/layers/spec` printing nothing.
