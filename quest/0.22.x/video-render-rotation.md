# [S] Support clockwise quarter-turn rotation in moq-video render::Renderer

## Goal

Add clockwise quarter-turn rotation (`0°`, `90°`, `180°`, `270°`) to `moq_video::render::Renderer` via an additive `Rotation` enum on `#[non_exhaustive]` `render::Config` and a live `Renderer::set_rotation` setter (no pipeline rebuild on mid-stream catalog changes), rotating UVs in `shader.wgsl` across RGBA, NV12, and I420 with zero extra GPU copies and swapping inferred output dimensions on `90°`/`270°` when `Config::size` is `None`.

Non-goals: arbitrary non-quarter-turn angles, horizontal flip, changing `moq_video::render::Conversion`'s public WGSL layout or `to_bytes` size (`phase = "additive"`), or adding extra GPU blit passes.

## Plan

Imported 2026-12-27 from [#14619](https://github.com/moq-dev/moq/issues/14619).

Decided 2026-12-27 (maintainer, `/quest-import` of [#14619](https://github.com/moq-dev/moq/issues/14619)): ✅ plan `[S]` in `0.22.x` with a dedicated clockwise `Rotation` enum on `#[non_exhaustive]` `moq_video::render::Config`, a `Renderer::set_rotation` live setter (no pipeline rebuild), in-shader UV rotation across RGBA/NV12/I420 with zero extra GPU copies, swapping inferred output dimensions on `90°`/`270°` when `Config::size` is `None` (preserving explicit `Config::size`), and GPU/llvmpipe readback tests (`just rs render-sw`) (rejected: per-frame render argument or raw `u16` degrees; duplicating rotation in `moq-dev/studio`).

Verified locations on `origin/main`:

- `rs/moq-video/src/render/renderer.rs`:
  - `#[non_exhaustive] pub struct Config` and `Default` (`lines 11-57`)
  - `pub struct Renderer` (`lines 76-92`)
  - `Renderer::draw` uniform update (`lines 146-153`; note that currently `self.uniform` is only written when `source.color` is `Some(...)`, which skips RGBA frames!)
  - `Renderer::output` texture sizing (`lines 212-255`)
- `rs/moq-video/src/render/shader.wgsl:23-56`: fullscreen triangle vertex shader (`vertex`) and `rgba`, `nv12`, `i420` fragment entry points.
- `rs/moq-video/src/render/color.rs:13-53`: public `Conversion` (`pub const WGSL` and `pub fn to_bytes(self) -> [u8; 64]`), which external compositing shaders rely on and must stay unchanged.
- `rs/moq-video/src/thumbnail.rs:71-100`: existing public `pub enum Rotation { R0, R90, R180, R270 }` with `from_degrees(f64) -> Self` and `rotate(Size) -> Size` (already used by `encode/capture.rs` and `moq-transcode`).
- `rs/manual.just:172-181`: `just rs render-sw` selects `render::renderer::tests` via an explicit 7-name allowlist rather than matching the whole module.
- `rs/hang/src/catalog/video/mod.rs:65` and `rs/moq-mux/src/container/rotation.rs:13-53`: canonical clockwise quarter-turn semantics (`0` / `90` / `180` / `270` degrees clockwise).

### Design and implementation

1. **Reuse `moq_video::thumbnail::Rotation` and add `Config` / `Renderer` API (`rs/moq-video/src/`)**:
   - Do **not** introduce a second `Rotation` enum: move `thumbnail::Rotation` (`R0`, `R90`, `R180`, `R270`, `from_degrees`, `rotate`) to a shared crate-level module (re-exported as `moq_video::Rotation`, `moq_video::thumbnail::Rotation`, and `moq_video::render::Rotation`) so thumbnailing, capture, transcoding, and rendering all share one type with zero conversions and zero breaking changes (`phase = "additive"`).
   - Add `pub rotation: Rotation` (defaulting to `Rotation::R0`) to `#[non_exhaustive]` `moq_video::render::Config`.
   - Add `pub fn set_rotation(&mut self, rotation: Rotation)` (and `pub fn rotation(&self) -> Rotation`) on `Renderer` so mid-stream `catalog.video.rotation` updates take effect on the next `render` call without recreating pipelines or importers.
2. **In-shader UV rotation without breaking `Conversion` (`shader.wgsl`, `renderer.rs`)**:
   - Leave `Conversion`, `Conversion::WGSL`, and `Conversion::to_bytes` unchanged so external callers using `Importer` + `Conversion` are unaffected.
   - Extend `Renderer`'s internal uniform buffer (`binding(0)` in `shader.wgsl`) with a renderer-internal wrapper struct carrying `conversion: MoqConversion` followed by a 16-byte-aligned rotation field (e.g. `rotation: vec4<u32>` where `.x` is `0..=3` clockwise quarter turns), initialized on `Renderer::new` and updated whenever either resolved `Color` **or** `Rotation` changes, including for `Layout::Rgba` where `source.color` is `None` (fixing the `if let Some(source_color)` gate at `renderer.rs:146`).
   - Rotate UVs in `shader.wgsl` (either in `vertex` or via a small helper shared by `rgba`, `nv12`, and `i420`) with exact clockwise mapping in top-left UV coordinates (`(0,0)` top-left, `(1,1)` bottom-right):
     - `0°`: `(u, v)`
     - `90° CW`: `(v, 1.0 - u)` (source top-left `(0,0)` lands at output top-right `(1,0)`)
     - `180° CW`: `(1.0 - u, 1.0 - v)`
     - `270° CW`: `(1.0 - v, u)` (source top-left `(0,0)` lands at output bottom-left `(0,1)`)
   - Note that rotating the vertex shader's `out.uv` directly (using the uniform with `VERTEX | FRAGMENT` visibility) or transforming `in.uv` in the fragment shader keeps the exact same single fullscreen-triangle pass and zero extra GPU copies; if done in `vertex`, verify UV interpolation stays exact on the oversized triangle (`(0,0)`, `(2,0)`, `(0,2)` -> transform `uv` after interpolation in the fragment helper or transform the linear basis carefully, since affine transforms commute with linear interpolation). Prefer a single `rotate_uv(in.uv, params.rotation.x)` call in the fragment paths or verified affine vertex math so there are no corner-sign mistakes.
3. **Output texture sizing (`renderer.rs:212-255`)**:
   - When `self.config.size` is `None`, derive output dimensions via `self.config.rotation.rotate(frame)` (`(frame.height, frame.width)` for `R90`/`R270` and `(frame.width, frame.height)` for `R0`/`R180`); `Renderer::output` automatically recreates the cached output texture whenever the effective size changes (e.g. on a mid-stream `R0 -> R90` update).
   - When `self.config.size` is `Some(explicit)`, keep the caller's explicit output size unchanged (preserving `Config::size`'s documented stretch-to-fill contract).
4. **Real GPU / llvmpipe readback tests (`just rs render-sw` and `rs/manual.just`)**:
   - Widen the `render-sw` filter in `rs/manual.just:178-180` to `test(/^render::renderer::tests::/)` (or add the new test names to the filter) so the new `#[ignore]`d rotation tests actually execute under `just rs render-sw` and CI's `suite-tests.yml`.
   - Add `#[ignore = "needs a GPU; run by just rs render-sw"]` readback tests in `rs/moq-video/src/render/renderer.rs` (alongside the existing readback tests at lines 645-850):
     - Asymmetric four-quadrant color test pattern (distinct RGB colors in TL/TR/BL/BR) on non-square dimensions (both even, e.g. `64x32`, and odd-width/height or chroma-edge dimensions supported by planar formats) verified across `R0`, `R90`, `R180`, and `R270` for **I420**, **NV12**, and **RGBA** paths, asserting both output texture dimensions (`32x64` on `R90`/`R270` when `Config::size` is `None`, and preserved explicit size when `Config::size` is `Some(...)`) and exact rotated corner pixel colors (including chroma alignment on NV12/I420).
     - Dynamic mid-stream rotation test (`R0 -> R90 -> R180 -> R270 -> R0`) reusing the same `Renderer` instance via `set_rotation`, asserting output texture dimensions and rotated pixels update cleanly without rebuilding the renderer.
   - Run `just rs render-sw` (confirming the new rotation tests are listed and pass, not skipped), `just rs fast moq-video`, `just api-diff --deny --changed=origin/main`, and `just check`.

Public API: additive (`moq_video::Rotation` / `moq_video::render::Rotation` re-exporting `thumbnail::Rotation`, `moq_video::render::Config::rotation`, `moq_video::render::Renderer::set_rotation` / `rotation`). Wire: none.

## Closes

- [#14619](https://github.com/moq-dev/moq/issues/14619)

## Related

- [Carry video rotation in fMP4 Muxer (HLS export) and mp4 Reader](/quest/0.24/hls-and-mp4-reader-rotation.md) - carries the same clockwise quarter-turn convention through HLS export and `mp4::Reader`
