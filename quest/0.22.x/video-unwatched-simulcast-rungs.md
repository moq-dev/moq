# [M] Stop encoding unwatched simulcast rungs in moq-video Producer::write

## Goal

`moq_video::encode::Producer::write` stops encoding unwatched simulcast rungs (`Options::lower: Some(_)`) to match `capture`'s existing demand-gating behavior: when no subscriber wants a rung, `write` drains and closes its encoder while leaving the rendition advertised, follows its bandwidth grant without opening an encoder so a congestion-disabled rung can re-enable once funded, and reopens on a keyframe at the funded rate when demand returns. Update Rust, `moq-ffi`, `libmoq`, and user-facing docs for the unified contract, and cover the full lifecycle with `moq-video`, `moq-ffi`, `libmoq`, and `moq-cli` regression tests.

Non-goals: changing public method signatures or wire format, altering `capture`'s retained base-rendition behavior when `on_demand` is false, or blocking on [moq-dev/moq#12736](https://github.com/moq-dev/moq/pull/12736).

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12782](https://github.com/moq-dev/moq/issues/12782)): ✅ unify `Producer::write` with `capture` by draining and closing unwatched simulcast rungs (`lower: Some`) while keeping them advertised, following the grant unwritten, and reopening on a keyframe when demand returns across CLI, `moq-ffi`, and `libmoq`, reversing [moq-dev/moq#8964](https://github.com/moq-dev/moq/pull/8964)'s choice to keep unwatched lower-linked rungs encoding (rejected: keeping the #8964 contract where `Producer::write` keeps encoding unwatched simulcast rungs).

Background:

- `Producer::write` (`rs/moq-video/src/encode/producer.rs:397-409`) currently gates unwatched writes only when `self.lower.is_none()`. Simulcast rungs (`self.lower.is_some()`) keep encoding every written frame while funded.
- Camera capture (`rs/moq-video/src/encode/capture.rs:851-887,917-929`, added in [moq-dev/moq#9182](https://github.com/moq-dev/moq/pull/9182)) avoids this by gating each scaled rung on `demand().wanted()` and running `Work::Unwatched` via the `#[cfg(feature = "capture")]` `pub(crate)` helpers `Producer::stop` and `Producer::follow_unwritten` (`rs/moq-video/src/encode/producer.rs:564-569,619-626`).
- External bring-your-own-frame callers (`rs/moq-ffi/src/video.rs:785`, `rs/libmoq/src/video.rs:408`, and `moq-cli`'s file capture in open [moq-dev/moq#12736](https://github.com/moq-dev/moq/pull/12736)) call `Producer::write` directly and cannot reach those crate-private helpers. Downstream check: `moq-dev/obs` uses pre-encoded `moq_publish_media` and `moq-dev/studio` publishes single-rendition `Producer`s without `lower`, so the direct impact is on `moq-video`, `moq-ffi`, `libmoq`, and `moq-cli`.

Approach:

1. **Unify unwatched-rung handling in `rs/moq-video/src/encode/producer.rs` and `capture.rs`**:
   - Move `follow_unwritten` out of `#[cfg(feature = "capture")]` into the unconditional `impl Producer` (removing `#[cfg(feature = "capture")]` from its tests in `rs/moq-video/src/encode/producer/test.rs:231,318`).
   - Update `Producer::write` (`producer.rs:397-409`) so any unwatched write (`!self.demand.wanted()`) drains and closes the encoder (`self.close().await`), preserving `Encoding::Disabled` when already disabled:
     - For a base rendition (`self.lower.is_none()`): keep the existing `if self.watched { self.rest().await; self.mark()?; }` behavior (note: if [moq-dev/moq#12736](https://github.com/moq-dev/moq/pull/12736) has landed `Options::retain`, keep `retain` preserving unwatched encoding only for base renditions, not simulcast rungs).
     - For a simulcast rung (`self.lower.is_some()`): do **not** call `self.rest()` (which forces `Enabled(ceiling)` and drops `lower` from the grant policy). Instead, if `self.watched` was true, clear `self.watched = false` and call `self.mark()?` once (after draining) to mark the timeline break, then call `self.follow_unwritten().await` so a congestion-disabled rung re-enables in the catalog as `Encoding::Idle` without opening an encoder and a funded rung transitions to `Disabled` if bandwidth drops below its floor while unwatched. Return `drained` after marking and following, matching the base-rendition error ordering.
     - When demand returns (`self.demand.wanted()`), `write_watched` runs `self.follow().await` and `self.encode(frame).await`, which reopens `Encoding::Idle` via `reopen` on a keyframe at the funded rate (and still enforces the `ceiling_only` guard when a backend refuses a partial funded rate while `lower` still serves).
   - Share the unwatched-rung state transition between `Producer::write` and `capture.rs` (`Work::Unwatched` at `capture.rs:851-887`) so neither path duplicates the state machine while keeping capture's retained-original path (`write_captured` when `!on_demand`), per-lane skip/cut accounting, and non-fatal drain logging on viewer departure (`Producer::stop`).
2. **Update API and user documentation**:
   - `rs/moq-video/src/encode/producer.rs:40-47` (`Options::lower`), `:110-113` (`Producer`), `:388-394` (`Producer::write`), and `:613-618` (`follow_unwritten`).
   - `rs/moq-ffi/src/video.rs:228-236` (`MoqVideoProducerOptions::lower`), `:750-751` (`demand`), and `:761-768` (`write`).
   - `rs/libmoq/src/video.rs:133-140` (`moq_video_encode_options::lower`), `:896-899` (`moq_encode_video_demand`), and `:921-931` (`moq_encode_video_frame`).
   - `doc/lib/rs/moq-video.md:49-55` (and check any wrapper docs in `py/`, `go/`, `kt/`, `swift/` that repeat the old base-only wording).
3. **Update existing tests and add regression coverage across layers**:
   - `rs/moq-video/src/encode/producer/test.rs`: update the five existing rung tests that call `high.write(...)` without a viewer (`disables_and_reenables_its_rendition`, `a_refused_resume_waits_for_the_ceiling`, `an_unwatched_rung_re_enables_once_funded`, `a_rung_without_a_lower_rendition_keeps_encoding`, `a_refused_lazy_resume_stays_under_the_grant`) to subscribe while testing watched encoding and unsubscribe for the unwatched phase; add tests proving unwatched writes to a `lower: Some` rung never open an encoder, drain/close + mark once when the last viewer leaves, follow the grant unwritten through disable/re-enable without opening an encoder, and reopen on a funded keyframe when a viewer subscribes again.
   - `rs/moq-ffi/src/video.rs` and `rs/libmoq/src/test.rs`: add regression tests covering a simulcast ladder (`lower: Some`) where unwatched writes on the higher rung keep it advertised without encoding/emitting frames and watched writes reopen on a keyframe and deliver frames to a subscriber.
   - `rs/moq-cli`: if [moq-dev/moq#12736](https://github.com/moq-dev/moq/pull/12736)'s multi-rendition `--video-file` publisher has landed, add a regression test confirming unwatched scaled rungs stop encoding while watched rungs deliver; otherwise verify existing `moq-video` capture + `moq-cli` ladder tests stay green.
   - Run `just ci` (and `just test interop --all` if `moq-ffi` docs/bindings change generated artifacts).

Public API: none (behavior change only on `Producer::write` and its FFI/C wrappers; no signature changes). Wire: none.

## Closes

- [#12782](https://github.com/moq-dev/moq/issues/12782)

## Related

- [Add device-independent headless Y4M/WAV I/O and listener bandwidth adaptation to moq CLI](/quest/0.22.x/media-transport-bench/cli-headless-av-io.md) - open PR [#12736](https://github.com/moq-dev/moq/pull/12736) hit this gap on multi-rendition `--video-file` capture and proposes `Options::retain`; non-blocking
