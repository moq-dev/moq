# [M] Cap catalog-driven MPEG-TS export padding to a host ceiling

## Goal

A catalog's declared `mpegts.muxRate` never makes an MPEG-TS export send more than its host allows, and a constant-rate source under the limit is padded as today.

Boundaries and non-goals:

- Keep `moq-mux` and `moq-srt` public API changes strictly additive (`phase = "additive"`, `just api-diff --deny` passes).
- Do not change wire formats, catalog schemas, passthrough (`ts::Release`) behavior, or explicit `Export::with_mux_rate` override semantics (which still pad to the host-chosen rate up to `MAX_MUX_RATE`).
- Do not add a CLI flag for `moq-cli` SRT egress caps (uncapped CLI pulls inherit the exporter's finite default ceiling).

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13465](https://github.com/moq-dev/moq/issues/13465)):

- ✅ Add a public `ts::Export` API for a host padding ceiling with a finite default ceiling grounded in a broadcast standard, logging a warning and exporting unpadded when the catalog asks for more; pass `moq_srt::Export::rate`'s cap where set, charge and cap null filler in `moq-srt` so filler never pushes a capped pull past its cap, and update `moq_srt::Export::rate` docs (rejected: disabling catalog-driven padding on SRT exports by default unless opted in, which breaks constant-rate SRT sources under the limit; limiting padding to an arbitrary multiple of measured media rate, which breaks legitimate mostly-null CBR multiplexes).

Today `rs/moq-mux/src/container/ts/export.rs:103,3143-3171` accepts any catalog `mpegts.muxRate` up to `MAX_MUX_RATE - schedule::PACKET` (nearly 1 Gb/s), `rs/moq-srt/src/ts.rs:346` constructs `ts::Export` with no rate ceiling, `rs/moq-srt/src/rate/egress.rs:275-278` passes `NULL_PID` packets at zero cost on remuxed pulls, and `rs/moq-cli/src/srt.rs` sets no `Export::rate`.

### 1. Host padding ceiling on `ts::Export` (`rs/moq-mux/src/container/ts/export.rs`)

- Define a finite default catalog padding ceiling `DEFAULT_MAX_MUX_RATE: u64 = 270_000_000 * 8 / 10 * 188 / 190` (`213_726_315` b/s, ~213.7 Mb/s), grounded in DVB-ASI's maximum MPEG-TS payload rate (CENELEC EN 50083-9 Annex B / ETSI TR 101 891: 270 Mb/s serial line rate with 8b/10b encoding gives 216 Mb/s, and the mandatory minimum two `/K28.5/` sync characters per 188-byte packet cap the transport stream at `216_000_000 * 188 / 190`). Because this is a transport-stream multiplex ceiling rather than an elementary-stream video level, it preserves padding by default for 1080p60, 4K60, 4:2:2, and HEVC High Tier contribution multiplexes (with audio, tables, and TS header overhead included) while cutting uncapped catalog amplification from 1 Gb/s to 213.7 Mb/s.
- Add an additive builder method on `Export<S>` beside `with_mux_rate` (`rs/moq-mux/src/container/ts/export.rs:2264`):
  - `pub fn with_max_mux_rate(mut self, rate: u64) -> Self` storing `self.program.max_mux_rate = rate.min(MAX_MUX_RATE)` (`Program::new` defaults `max_mux_rate` to `DEFAULT_MAX_MUX_RATE`).
  - `0` disables catalog-driven padding; any `rate` above `MAX_MUX_RATE` (1 Gb/s) clamps to the exporter's internal slot-allocation cap `MAX_MUX_RATE`; an explicit `with_mux_rate` override still wins over both the catalog and `with_max_mux_rate`.
  - Copy `next.max_mux_rate = self.program.max_mux_rate` in `Export::replacement` (`rs/moq-mux/src/container/ts/export.rs:4039-4051`) so stitched replacements keep the host ceiling.
- Enforce `self.program.max_mux_rate` in `Export::update_catalog` (`rs/moq-mux/src/container/ts/export.rs:3143-3182`):
  - Replace the hard `ensure_supported!` error on `catalog_rate <= MAX_MUX_RATE - schedule::PACKET` (lines 3144-3148) with a ceiling check against `self.program.max_mux_rate` when `self.program.mux_rate_override.is_none()` and `catalog_rate != 0`.
  - Compute the candidate padded rate (`padded(catalog_rate)`, or `AudioFloor::rate` when `self.program.delay < 2 * PCR_INTERVAL`). If that candidate exceeds `self.program.max_mux_rate`, emit a `tracing::warn!` (avoiding repeat spam on unchanged catalog updates) and leave `mux_rate = None` and `audio_floor = None` so the export runs unpadded (including clean handoff to unpadded if a mid-stream catalog update raises `muxRate` past the ceiling).
- Enforce the same ceiling in `Export::raise_audio_floor` (`rs/moq-mux/src/container/ts/export.rs:3046-3063`): if an observed AAC frame would raise `AudioFloor::rate` above `self.program.max_mux_rate`, log a warning and drop `mux_rate` / `audio_floor` to unpadded via the existing rate-handoff path instead of padding past the ceiling.
- Update rustdoc on `Export::with_mux_rate` and document `Export::with_max_mux_rate` (including the DVB-ASI ~213.7 Mb/s default ceiling and standard citation). Update `--mux-rate` CLI help (`rs/moq-cli/src/args.rs:1545-1552`) and `doc/bin/ts.md:51` to note the default catalog padding ceiling.

### 2. Pass SRT's rate cap and bill null filler in `moq-srt` (`rs/moq-srt/src/`)

- **Wire the ceiling (`rs/moq-srt/src/server.rs:953-975`, `rs/moq-srt/src/ts.rs:290-349`)**:
  - Add `pub max_mux_rate: Option<u64>` to `crate::ts::Options`.
  - In `forward()`, when `export.rate` is `Some(mut limit)`, read its initial `limit.get().filter(|cap| cap.rate != Rate::ZERO).map(|cap| cap.rate.as_bps())` into `options.max_mux_rate` before passing `limit` to `credit.cap(limit, Instant::now())`. Leaving `options.max_mux_rate` as `None` when `export.rate` is `None` (such as `rs/moq-cli/src/srt.rs`), holds `None`, or starts paused at `Rate::ZERO` enforces `ts::Export`'s DVB-ASI default ceiling (and lets a pull that starts paused at zero pad once unpaused under a raised cap, since `Filter::apply` drops all nulls while paused).
  - In `Subscriber::new` (`rs/moq-srt/src/ts.rs:346`), apply `.with_max_mux_rate(max_mux_rate)` when `options.max_mux_rate` is `Some(max_mux_rate)`.
- **Count and cap null packets (`rs/moq-srt/src/rate/egress.rs`)**:
  - Add a `filler: u64` field to `Cost` (`rs/moq-srt/src/rate/egress.rs:53-63`) included in `Cost::total()` so null packets count against `Credit` without distorting `waiting_other` (audio headroom) or `behind_video`.
  - In `Filter::apply` (`rs/moq-srt/src/rate/egress.rs:275-278`), for remuxed pulls (`self.group.is_none()`), let filler spend only surplus credit: keep a `NULL_PID` packet only when `idle`, every tracked PID is currently sending (`self.pids.values().all(|pid| pid.sending)`), and at least half of `credit.burst(now)` remains after charging `cost.total() + PACKET as u64` (i.e., a nonzero cap where `credit.affords(cost.total() + PACKET as u64 + burst / 2, now)` holds). Charge every kept null packet `PACKET as u64` (188 bytes) to `cost.filler`. Because `Slot::layout` interleaves nulls with media and `Credit::repair` draws on the same bucket, reserving half the burst keeps filler from draining the bucket to near zero and starving affordable keyframes or SRT repairs after a live `Limit::set` drop, while a constant-rate source padded under its cap keeps its bucket near full and emits every null unchanged.
  - Keep passthrough (`self.group.is_some()`) behavior unchanged (already bills whole 188-byte packets including nulls).
- **Update docs (`rs/moq-srt/src/server.rs:804-821`)**:
  - Update `Export::rate` rustdoc (which currently says remuxed pulls count elementary stream bytes only) to state that remuxed pulls count elementary stream bytes plus null padding packets (188 bytes each), that a nonzero initial cap on `rate` also sets the remuxer's catalog padding ceiling for the session (raising a nonzero cap later does not raise that ceiling, while starting paused at zero leaves the default ceiling intact), and that uncapped pulls still enforce the remuxer's default ceiling.

### 3. Tests and verification

- **`rs/moq-mux/src/container/ts/export_test.rs`**:
  - Update `export_refuses_an_absurd_catalog_mux_rate` (lines 9374-9393) to verify that a catalog declaring `u64::MAX` (or 900 Mb/s over a 1 Mb/s broadcast) exports unpadded rather than failing or padding to 900 Mb/s, while `export_mux_rate_override_is_bounded` continues checking explicit `with_mux_rate` bounds.
  - Add tests covering: default DVB-ASI (~213.7 Mb/s) ceiling exporting unpadded above it and padding normally below it; `with_max_mux_rate` lowering and raising the ceiling (including `0`, a custom ceiling carrying across `follow`/replacement, and `AudioFloor` refusing to exceed the ceiling at `< 50 ms` delay); and mid-stream catalog update raising `muxRate` past the ceiling transitioning back to unpadded.
- **`rs/moq-srt/src/rate/egress/test.rs` and `rs/moq-srt/src/server/pull_test.rs`**:
  - Unit tests in `egress/test.rs` proving remuxed `NULL_PID` packets spend 188 bytes of `Credit`, drop cleanly once credit falls below the half-burst surplus reserve (including under a zero cap or while skipping a video group), never starve an interleaved video keyframe or `Credit::repair` when media alone fits the cap, and pass unchanged when under the cap.
  - Simulation tests in `pull_test.rs`:
    - A 1 Mb/s broadcast declaring `muxRate: 900_000_000` over an uncapped SRT pull exports unpadded (never exceeding the host default ceiling).
    - A capped, remuxed SRT pull (both when catalog `muxRate` exceeds the initial cap and when a live `Limit` drops mid-stream below an active padded `muxRate`, e.g., 1 Mb/s media padded to 10 Mb/s with the cap lowered to 2 Mb/s) stays within `cap + burst` counting elementary stream bytes plus null packets (update `within` or add a total-bytes check alongside it), and in the live-cap-drop case skips zero video groups because the media alone fits the new 2 Mb/s cap (preserve coverage for skipping groups with PCRs on video packets in `a_capped_pull_skips_whole_groups` at lines 395-417 by testing a live cap lowered after padding starts or keeping its clock invariant verified).
    - A constant-rate source whose padded rate is under the cap is padded identically to today.
- Run `just check` and `just api-diff --deny` (confirming `with_max_mux_rate` is strictly additive).

Public API: additive `moq_mux::container::ts::Export::with_max_mux_rate(self, rate: u64) -> Self`; `moq_srt::Export::rate` doc update only. Wire: none.

## Closes

- [#13465](https://github.com/moq-dev/moq/issues/13465)

## Related

- [Schedule MPEG-TS slots as they are read](/quest/0.24/ts-schedule.md) - bounds slot memory in `schedule.rs`, not export padding bandwidth
- [Adopt kodecs-mpegts in moq-mux](/quest/0.24/kodecs-mpegts.md) - moves `schedule.rs` to `kodecs-mpegts` while leaving `Export` and its host padding ceiling in `moq-mux`; this `0.22.x` quest lands before it
- [Bill only sent media on capped SRT pulls](/quest/0.24/srt-capped-pull-billing.md) - tracks `Traffic` stats billing on capped SRT pulls
