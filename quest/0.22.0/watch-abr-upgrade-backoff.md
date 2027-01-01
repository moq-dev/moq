# [M] Add exponential backoff for aborted ABR upgrades and rapid down-switches

## Goal

Add deterministic exponential backoff / cooldown after aborted bandwidth upgrades
or rapid post-upgrade down-switches in both `rs/moq-watch` and `@moq/watch`
(keeping down-switches immediate and clearing backoff after sustained headroom),
verified by manual-clock Rust and JS unit tests proving oscillating estimates
cannot thrash a higher rendition.

Non-goals: keeping `moq-video`'s `Producer` encoder warm across `--demand` gaps
(violates `VISION.md`'s zero-cost unwatched principle); bounding `kodecs-h264`
cold-start IDR size (tracked in
[moq-dev/kodecs#1004](https://github.com/moq-dev/kodecs/issues/1004)); fixing
0 ms RTT token-bucket probe burst inflation (tracked in
[bbr3-probe-burst-estimate.md](/quest/0.24/bbr3-probe-burst-estimate.md));
investigating 0.5%–5% random-loss probe suppression (tracked in
[moq-dev/moq#15153](https://github.com/moq-dev/moq/issues/15153)); or changing
public APIs or wire formats.

## Plan

Imported 2027-01-01 from
[moq-dev/moq#15156](https://github.com/moq-dev/moq/issues/15156).

Decided 2027-01-01 (orchestrator, `/quest-import` of `#15156`): ✅ plan `[M]` in
`0.22.0` to add paired ABR upgrade-abort and rapid-downswitch backoff in
`rs/moq-watch` and `@moq/watch`, leaving `kodecs-h264` IDR sizing in
[moq-dev/kodecs#1004](https://github.com/moq-dev/kodecs/issues/1004) and 0 ms
TBF burst inflation in
[bbr3-probe-burst-estimate.md](/quest/0.24/bbr3-probe-burst-estimate.md)
(rejected: keeping `moq-video`'s `Producer` encoder warm across `--demand` gaps;
bundling `bbr3-probe-burst-estimate.md` into this quest).

### Verified root causes on `origin/main`

- **Rust (`rs/moq-watch`)**:
  - `rs/moq-watch/src/media.rs:236, 855-886`: `steered: Option<Track>` prevents
    retrying the same failed target only until a rendition starts (`:460`) or
    the budget falls back to `running` during an in-flight `Switch::Bandwidth`
    (`:872-875`), where `video.give_up(); steered = None;` clears `steered`
    immediately with zero cooldown. On an oscillating bandwidth estimate (such
    as `bench.moq.dev`'s `livetok-parity/bw-drop`), every ~300 ms spike
    triggers `video.outbid()` (`:881-884`), thrashing 720p 130 times (47 MB
    encoded, 0–1 frames decoded). Similarly, `:876-878` (`video.repick()`)
    abandons an in-flight `Switch::Bandwidth` upgrade whenever the budget drops
    to a different intermediate rendition (e.g. abandoning 1080p for 720p while
    360p is running) without recording a failure for the abandoned higher rung.
  - `rs/moq-watch/src/select.rs:15, 36-57, 223-229`: `MARGIN = 0.8`,
    `Budget::fits` (giving the playing rendition full `rate` and replacements
    `rate * MARGIN`), and `ceiling` (`bitrate / MARGIN`).
  - `rs/moq-watch/src/playback.rs:306, 358-365`: `Half::give_up` and
    `Half::outbid`.
- **JavaScript (`@moq/watch`)**:
  - `js/watch/src/video/source.ts:281-348` and
    `js/watch/src/video/selection.ts:5-6, 204-233`: `MARGIN = 0.8`, `choose`,
    and `#runSelected` enforce only the static `[bitrate, bitrate / MARGIN]`
    deadband against `this.#track`. Neither `Source` nor `Decoder`
    (`js/watch/src/video/decoder.ts:507-655`) applies cooldown when an
    in-flight upgrade is replaced before promotion or when a freshly promoted
    upgrade down-switches rapidly, causing 39x flapping between 360p and 720p
    on `bw-drop`. Note that `#runSelected` (`source.ts:281`) reruns for rate,
    target, catalog, and failure changes alike (including `<moq-watch>`
    viewport/fullscreen target updates at `js/watch/src/element.ts:373-378`).
- **Allocator ceiling cap**:
  - Both bandwidth allocators cap each viewer's grant at its claimed ceiling
    (`rs/moq-net/src/model/bandwidth.rs:1516`, `js/net/src/bandwidth.ts:81`),
    which is `ceil(bitrate / MARGIN) + audio` for the top rendition. Any
    headroom check must therefore use `>=` (the existing
    `Budget::fits(bitrate, false)` / `bitrate <= Math.round(rate * MARGIN)`
    predicate), never strict `>`.
- **On-demand encoder boundary (do not change here)**:
  `rs/moq-video/src/encode/producer.rs:428-460` closes the encoder to
  `Encoding::Idle` when unwatched; keep that zero-cost unwatched invariant
  intact.

### Design and required invariants

1. **Paired Rust and JS backoff contract** (`AGENTS.md` cross-language sync):
   - Keep `rs/moq-watch` (using `kio::clock::Instant` / `kio::clock::now()`)
     and `@moq/watch` (using `@moq/clock` `Instant` / `now()`) on the same
     backoff policy and constants (initial cooldown, exponential multiplier,
     maximum cap, rapid-downswitch stability window, and exponent reset
     window). Choose initial cooldown and stability constants that preserve
     `rs/moq-watch/src/player/test/shaped.rs:36`'s `UP` (`6 s`) recovery
     budget after a normal bottleneck widening.
   - Bound tracked backoff state to the currently offered catalog renditions
     (pruning entries no longer in the catalog) so a peer-controlled catalog
     cannot grow memory unboundedly.
2. **Triggers and exponential backoff**:
   - **Aborted bandwidth upgrade**:
     - In Rust (`rs/moq-watch/src/media.rs:872-878`), handle **both**
       `video.give_up()` (`best == running`) and `video.repick()` (budget drops
       from an in-flight `Switch::Bandwidth` target to another lower
       rendition), recording an upgrade failure **only** when the abandoned
       target's bitrate is strictly higher than the currently running
       rendition's (so cancelling an in-flight down-switch via `give_up()` does
       not record an upgrade failure).
     - In JS (`js/watch/src/video/source.ts:281-348` + `decoder.ts:507-655`),
       record an aborted upgrade failure when `Source` switches away from a
       higher rendition before `Decoder` promotes its pending `Rendition`,
       **only** when a lower `rate` alone would have changed the selection
       (not when a target/viewport/fullscreen change from `element.ts:373-378`
       or a catalog change caused the switch).
     - On each upgrade failure, advance that rendition's failure count and
       double its cooldown up to the cap (for example starting at `2 s` and
       capping at `30 s`–`60 s`).
   - **Rapid post-upgrade down-switch**: when a bandwidth-driven upgrade
     promotes and a lower budget forces a switch back down within the
     stability window, engage/advance the same exponential backoff for
     retrying that higher rendition.
   - Keep viewer bandwidth ceiling claims (`rs/moq-watch/src/select.rs:223-229`
     and `js/watch/src/video/source.ts:335-348`) funding the best desired
     rendition so transport probing can still verify sustained headroom while
     backoff suppresses premature subscriptions.
3. **Never delay down-switches or non-ABR switches**:
   - Backoff gates **only** automatic upward bandwidth retries to a
     higher-bitrate rendition.
   - Congestion down-switches remain immediate.
   - Viewport orientation turns (`Switch::Turn`), explicit user pins
     (`target.name` / `target.bitrate`), catalog moves (`Switch::Move`), and
     decode-failure fallbacks bypass upgrade backoff and do not record upgrade
     failures.
4. **Sustained-headroom recovery, exponent reset, and explicit terminal paths**:
   - Define headroom using the existing inclusive fit check
     (`Budget::fits(bitrate, false)` in Rust; `bitrate <= Math.round(rate * MARGIN)`
     in JS) so a top rendition whose grant caps at `ceil(bitrate / MARGIN)`
     still satisfies headroom.
   - **Separate retry permission from exponent reset**: holding headroom at or
     above threshold continuously through the current cooldown window permits
     **one retry** while **keeping the failure count / exponent** (a brief
     spike that drops below threshold before the cooldown elapses resets the
     headroom timer without permitting a retry). If that retry aborts or
     rapidly down-switches again, the exponent advances (`2 s -> 4 s -> 8 s`
     up to the cap) rather than repeating the initial cooldown forever.
   - Reset the failure count / exponent **only** when either: (a) the higher
     rendition stays promoted past the stability window, or (b) headroom holds
     continuously for an explicit reset window longer than the current
     cooldown (or on a state-clearing reset below).
   - Wake selection when an active backoff deadline expires while headroom
     holds, using a single bounded deadline/timer armed only while backoff is
     active and disarmed when cleared or torn down (no idle polling loop).
   - Reset backoff state and cancel any armed timer cleanly on broadcast or
     identity change, catalog/track reset, explicit retry, and player/source
     close.
   - In `@moq/watch`, pass promotion/abort notifications internally between
     `Decoder` and `Source` without changing any public TypeScript types or
     exports.

### Verification

- **Rust (`rs/moq-watch`)**: add deterministic manual-clock (`kio::clock` /
  paused tokio clock) unit tests in `rs/moq-watch/src/select.rs` (or a sibling
  backoff module) and driver tests in `rs/moq-watch/src/media/tests.rs`
  verifying:
  - Oscillating budget spikes that abort `Switch::Bandwidth` upgrades (via both
    `give_up()` back to `running` and `repick()` to an intermediate rung)
    engage exponential backoff instead of re-subscribing every ~300 ms
    (negative control: fails without the fix), and spikes slightly longer than
    the initial cooldown that still abort advance the exponent instead of
    resetting it.
  - Cancelling an in-flight down-switch via `give_up()` records no upgrade
    failure.
  - Rapid promote -> down-switch cycles engage backoff.
  - Down-switches under congestion stay immediate even while backoff is active.
  - Sustained headroom at the exact claimed ceiling (`Budget::fits(bitrate, false)`)
    permits retry after cooldown, and stable promotion past the stability
    window resets the exponent.
  - Broadcast switch, catalog reset, and close reset state and leave no
    stranded timers or waiters.
- **JS (`@moq/watch`)**: add mirrored deterministic `@moq/clock/test` `Manual`
  clock tests in `js/watch/src/video/source.test.ts` (and `selection.test.ts` /
  `decoder.test.ts` where relevant) covering the same invariants, including
  that a target/viewport/fullscreen change aborting an in-flight upgrade
  records no backoff and that exact-ceiling headroom permits retry.
- Run `just rs fast moq-watch`, `just rs watch-shaped` (confirming recovery
  stays within `rs/moq-watch/src/player/test/shaped.rs:36`'s `UP` budget),
  `just js fast watch`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15156](https://github.com/moq-dev/moq/issues/15156)

## Related

- [Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.24/bbr3-probe-burst-estimate.md) - sibling root cause for 0 ms RTT token-bucket probe burst overshoot
- [Spike: unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - longer-term shared playout and selection architecture
- [moq-dev/kodecs#1004](https://github.com/moq-dev/kodecs/issues/1004) - sibling cross-repo tracker for `kodecs-h264` cold-start IDR overshoot
- [moq-dev/moq#15153](https://github.com/moq-dev/moq/issues/15153) - sibling tracker for 0.5%–5% random loss suppressing probing
