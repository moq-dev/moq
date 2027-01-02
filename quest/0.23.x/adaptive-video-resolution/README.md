# Adapt video resolution under sustained bandwidth squeeze

## Goal

When a publisher's lowest or sole active video rendition receives a sustained bandwidth grant far below its native resolution's viable bits-per-pixel (BPP) budget, adaptively step down its encoded resolution (and recover with hysteresis when capacity returns) in `@moq/publish` and `moq-video` in-place on the same MoQ track, without track churn, keyframe oscillation, catalog ceiling drift, container corruption, or audio starvation.

Non-goals:

- Replacing discrete simulcast ladders for multi-viewer fan-out (upper simulcast rungs continue shedding via `Options::lower` / `lower` chaining rather than competing with resolution scaling).
- Mid-track resolution changes on out-of-band parameter-set tracks (`avc1`, `hvc1`, or CMAF init-segment tracks), which cannot change picture dimensions without reinitializing the decoder/demuxer.
- Adding public APIs, CLI knobs, or wire protocol changes (`Public API: none. Wire: none.`; any future opt-out or minimum-size knob for text/screen shares remains strictly additive on `#[non_exhaustive]` config structs).
- Modifying audio priority, reservation, or rate-control behavior.

## Plan

Decided 2027-01-01 (maintainer, `/quest-import` on [#15159](https://github.com/moq-dev/moq/issues/15159)):

- ✅ Plan in `quest/0.23.x/` as an unsized epic split into two parallel `[M]` quests: [JS (`@moq/publish`)](/quest/0.23.x/adaptive-video-resolution/js.md) and [Rust (`moq-video`)](/quest/0.23.x/adaptive-video-resolution/rs.md) (rejected: deferring to `0.24`; bundling JS and Rust into one `[L]` quest).
- ✅ **Lowest or sole active rendition only**: adaptive resolution runs only when a rendition has no live lower simulcast rung (`lower` absent or lower rung ended/manually disabled, i.e. its `Rung` ceiling is absent). Upper rungs stay at native resolution so they shed cleanly via `Options::lower` / `lower` chaining rather than downscaling into and competing with the rung below.
- ✅ **In-place on the same track under ceiling catalog metadata**: encoded dimensions scale strictly at or below the rendition's probed ceiling on the same MoQ track without minting replacement tracks, gated to in-band parameter-set codecs (`avc3`, `hev1`, `av01`; never `avc1`/`hvc1` or CMAF init tracks) and preserving track identity (`VideoConfig::same_identity` in `rs/hang/src/catalog/video/mod.rs:512-520` and `drafts/draft-lcurley-moq-hang.md:155`).

### Shared architecture and policy

Both [js.md](/quest/0.23.x/adaptive-video-resolution/js.md) and [rs.md](/quest/0.23.x/adaptive-video-resolution/rs.md) implement the same pure resolution-scaling policy so browser and native publishers behave predictably across identical uplink conditions:

1. **Discrete aspect-preserving aligned scale ladder:**
   - Derive candidate dimensions from the rendition's native ceiling `(W, H)` using scale factors `[1/1, 3/4, 1/2, 3/8, 1/4]`. For each factor below `1/1`, round the shorter side down to a multiple of the encoder's required pixel alignment `align` (`2`, `16`, or backend block alignment), then compute the longer side to match `W / H` rounded to the nearest multiple of `align` (clamped `<= ceiling`), enforcing a minimum floor (at least `160×90` and whatever minimum the backend accepts), filtering out any rung whose aspect-ratio error exceeds `2%` (`|w * H - h * W| * 50 > h * W`), and deduplicating collapsed rungs.
   - For `1280×720` with `align = 2`, this yields `1280×720`, `960×540`, `640×360`, `480×270`, `320×180` (all `0.0%` aspect error). With `align = 16`, this yields `1280×720`, `944×528` (`0.57%`), `624×352` (`0.28%`), `448×256` (`1.56%`), dropping `320×176` (`2.27%`) so pictures never noticeably stretch on 16-pixel-aligned encoders.
   - Never exceed the probed ceiling dimensions; never mutate the catalog's advertised ceiling `codedWidth`/`codedHeight`/`bitrate` or lower the `Bandwidth.Reservation` ceiling (lowering the reservation ceiling would starve the allocator and prevent recovery).

2. **Ceiling-bounded codec-normalized BPP thresholds (integer arithmetic):**
   - Measure thresholds for each rung `(w, h)` (`pixels = w * h`, native rung 0 pixels `P_0 = W * H`, native reservation ceiling `ceiling_bps`) at delta-frame-adjusted effective frame rate `fps_eff = fps <= 30 ? fps : 15 + fps / 2` and codec efficiency factor `c` (from `typical_bitrate` / `typicalBitrate` in `rs/hang/src/catalog/video/mod.rs:536-548` and `js/hang/src/catalog/video.ts:506-518`: H.264 `1.0`, H.265 `0.7`, AV1 `0.6`).
   - Because `Bandwidth.Allocator` caps grants at `ceiling_bps` (`js/net/src/bandwidth.ts:81`, `rs/moq-net/src/model/bandwidth.rs:1516`) while `typical_bitrate` flattens at 1440p/4K (and callers may configure a low `maxBitrate` / `Config::bitrate`), bound each rung's BPP threshold against the rendition's own ceiling so an uncongested publisher never scales down and a full-ceiling grant always permits full recovery:
     - **Step-down threshold:** `down_bps(i) = min(raw_bpp_bps(i, 0.045), ceiling_bps * pixels(i) / P_0 * 0.50)`
     - **Landing threshold (margin on step-down):** `land_bps(i) = min(raw_bpp_bps(i, 0.060), ceiling_bps * pixels(i) / P_0 * 0.68)`
     - **Step-up threshold:** `up_bps(i) = min(raw_bpp_bps(i, 0.075), ceiling_bps * pixels(i) / P_0 * 0.85)`
     - Where `raw_bpp_bps(i, bpp) = pixels(i) * fps_eff * c * bpp`, evaluated via exact integer arithmetic so Rust and JS agree identically without floating-point drift. In every regime, `up_bps(i) / down_bps(i)` stays in `[1.67, 1.70]`, `down_bps(i) < land_bps(i) < up_bps(i)`, and `up_bps(0) <= 0.85 * ceiling_bps < ceiling_bps`. A grant `>= ceiling_bps` is never treated as a squeeze.
   - **Step sizing and exact worked examples (`1280×720@30fps` H.264, `ceiling = 3.98 Mbps`, `align = 2`):**
     - Rung thresholds `(down / land / up)`: `1280×720` (`1,244 / 1,659 / 2,074 kbps`), `960×540` (`700 / 933 / 1,166 kbps`), `640×360` (`311 / 415 / 518 kbps`), `480×270` (`175 / 233 / 292 kbps`), `320×180` (`78 / 104 / 130 kbps`).
     - When `grant < down_bps(current)` for the step-down hold, jump directly to the highest rung `k > current` with `grant >= land_bps(k)` (or the lowest rung if none clears `land_bps`). This guarantees at least 33% drop headroom on the landing rung and `grant < land_bps(k - 1) < up_bps(k - 1)` (no immediate bounce-back):
       - `700 kbps` (`livetok-parity/low-bw`): `< 933 kbps` (`land(540p)`), `>= 415 kbps` (`land(360p)`) -> lands directly on **`640×360`** (`0.101 bpp`) in one IDR.
       - `300 kbps` (`bufferbloat/cellular-deep`): `< 415 kbps` (`land(360p)`), `>= 233 kbps` (`land(270p)`) -> lands directly on **`480×270`** (`0.077 bpp`) in one IDR.
       - `200 kbps`: `< 233 kbps` (`land(270p)`), `>= 104 kbps` (`land(180p)`) -> lands directly on **`320×180`** (`0.116 bpp`) in one IDR.
     - On recovery (`grant >= up_bps(current - 1)` for the step-up hold), step up **one rung at a time** so a rising grant never leaps straight from 180p to 720p with an oversized IDR.
     - Uncongested ceiling-clamped cases: `4K30` (`ceiling = 8.52 Mbps`) stays native at `8.52 Mbps`, steps down only below `4.26 Mbps`, and recovers to `4K` above `7.24 Mbps`; `1440p30` (`ceiling = 7.23 Mbps`) steps down below `3.61 Mbps` and recovers above `6.15 Mbps`; `720p30` with `maxBitrate = 1 Mbps` stays native at `1 Mbps`, steps down below `500 kbps`, and recovers above `850 kbps`.

3. **Hold-time hysteresis, IDR cooldown, and demand/estimate lifecycle:**
   - **Step-down hold (`2 s`):** bitrate already drops immediately via `rate::Control` / `#live`; require `grant < down_bps(current)` continuously for `2 s` before stepping down so short congestion blips do not emit unnecessary keyframes.
   - **Step-up hold (`6 s`):** asymmetric recovery window; require `grant >= up_bps(current - 1)` continuously for `6 s` before stepping up one rung.
   - **Transition / IDR cooldown (`4 s` minimum between any two resolution transitions):** bounds the worst-case rate of resolution-induced keyframes so an IDR burst can never amplify uplink congestion.
   - **Live reservation without estimate vs no demand:** while a rendition has an active reservation with a missing/unknown estimate (`None` / `undefined`, e.g. `Allocator.unlimited()` or WebSocket fallback), hold the current scale (starting at native `1x`) and never scale down. When subscriber demand drops and the reservation closes (`!demanded`, e.g. unwatched cache encoding in JS or idle/unwatched reopen in Rust), reset the adaptive scaler back to native `1x` so cached backlog and future viewers on a healthy link start at full native resolution rather than climbing back from 180p.

4. **Downstream container exporter safety:**
   - In-place same-track resolution changes on `avc3`/`hev1`/`av01` tracks must never silently corrupt container recordings. `fmp4` already checks keyframe parameter sets (`rs/moq-mux/src/container/fmp4/export.rs:1600-1615`), `ts` carries Annex-B parameter sets inline, and `flv` re-emits sequence headers on config-record changes (`rs/moq-mux/src/container/flv/export.rs:905`); [rs.md](/quest/0.23.x/adaptive-video-resolution/rs.md) fixes `mkv::Export` (`rs/moq-mux/src/container/mkv/export.rs:716-733`) for H.264/H.265 tracks to compare the refreshed codec record (`source.description()`) against the declared `CodecPrivate` on every video keyframe and fail cleanly with `Error::TrackChanged` rather than stripping the new SPS behind a stale `CodecPrivate` (leaving VP8/VP9 in-place resize and HDR colour updates intact).

5. **Single-source Rattle assessment (`AGENTS.md`):**
   - The resolution step-selector is a small (~100 LOC), pure arithmetic state machine (scale index, hold-window start timestamp, last-transition timestamp) with zero protocol, routing, auth, or wire state. Neither `@moq/publish` nor `rs/moq-mux::rate` links a Rattle `snek js` (`wasm32`) runtime today (`rattle/README.md`, matching [publish-abr-rendition-chaining.md](/quest/0.23.x/publish-abr-rendition-chaining.md) and [encoder-target-latency.md](/quest/0.23.x/encoder-target-latency.md)).
   - Keep this tiny pure state machine isolated in `js/publish/src/video/scale.ts` and `rs/moq-video/src/encode/scale.rs` with an identical deterministic test-vector table (covering 720p, 1440p, 4K, low-`maxBitrate`, `align = 16` aspect check, 700/300/200 kbps direct jumps, hold timers, cooldowns, oscillation rejection, and recovery) so [js.md](/quest/0.23.x/adaptive-video-resolution/js.md) and [rs.md](/quest/0.23.x/adaptive-video-resolution/rs.md) land in parallel without over-engineering a `snek js` packaging layer into `@moq/publish`. When publisher rate control graduates to a shared Rattle crate in `0.24`, both isolated modules port cleanly in one cutover.

6. **Audio isolation and verification bar:**
   - Audio tracks keep their higher track priority and independent reservations; adaptive video resolution never touches audio allocation or encoding.
   - Both child quests require deterministic manual-clock unit tests (including negative controls proving oscillation without hysteresis / track rotation without ceiling pinning / MKV silent corruption without keyframe record check) and verification against the low-bandwidth / cellular-deep congestion profiles from [#15159](https://github.com/moq-dev/moq/issues/15159).

## Related

- [Chain browser video renditions for ABR step-down and recovery](/quest/0.23.x/publish-abr-rendition-chaining.md) - upper browser simulcast rungs shed via `lower` chaining while this epic adapts only the lowest/sole active rung
- [Adapt publisher encoder bitrate over a configured target latency](/quest/0.23.x/encoder-target-latency.md) - coordinates grant cuts over `targetLatency` so short dips inside the latency window do not prematurely downscale resolution
- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23.x/feedback-bitrate-adaptation.md) - sole-viewer feedback caps flow through the same bandwidth `Allocator` grant and naturally drive adaptive resolution on the lowest/sole rendition
- [#15155](https://github.com/moq-dev/moq/issues/15155) - `moq-mux::rate::Policy` headroom and lower bitrate floor (planned separately; complements downscaled bitrates on sub-400 kbps links)
- [#15156](https://github.com/moq-dev/moq/issues/15156) - watch-side ABR upgrade backoff and IDR burst control (implemented in [PR #15191](https://github.com/moq-dev/moq/pull/15191))
- [#15159](https://github.com/moq-dev/moq/issues/15159) - source issue (closed by [rs.md](/quest/0.23.x/adaptive-video-resolution/rs.md))
