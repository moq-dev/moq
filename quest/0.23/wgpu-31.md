# [S] Bump workspace wgpu to 31

## Goal

The workspace bumps `wgpu` from `30` to `31` across `moq-video/render` and `moq-cli/play` so [moq-dev/studio#369](https://github.com/moq-dev/studio/pull/369) can drop its `wgpu-core 30` fork patch once `egui-wgpu` also ships `wgpu` 31.

Non-goals: waiting on `emilk/egui#9018` before landing in `moq`.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10830](https://github.com/moq-dev/moq/issues/10830).

Root `Cargo.toml:255` pins `wgpu = "30"`, used behind `moq-video`'s `render` feature (`rs/moq-video/src/render/`) and `moq-cli`'s `play` feature (`rs/moq-cli/src/play/`). Because `moq_video::render::Renderer` exposes `wgpu::Device` and `wgpu::Texture` in its public API, this is a **breaking public API change** for `moq-video/render` and is placed in `0.23` for `phase = "breaking"` (after the `0.22.0` cut).

A finished port, built and `render-sw`-tested before this quest's phase deferred it, sits in [651f993](https://github.com/moq-dev/moq/commit/651f993c294a11f1245f4f8fcdd21f1f5aef50e3) and [db02e3f](https://github.com/moq-dev/moq/commit/db02e3fff14b71ae5400f387fc3c8a16182e7342) on [moq-dev/moq#11380](https://github.com/moq-dev/moq/pull/11380): `Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF` is gone (wgpu enables the DMA-BUF extensions wherever supported, so import support reads the device's enabled Vulkan extensions), `Queue::submit` returns `Option`, `create_texture_from_hal` takes `cleared` (pass `true`: wgpu cannot lazily clear a hal texture), texture descriptors gain `texture_binding_view_dimension`, dx12 `texture_from_raw` takes a drop callback, and `TextureFormat::is_srgb` is `has_srgb_suffix`. On top of it, return `Readback::copy`'s buffer to its pool when submission fails, keep `moq-video`'s and `moq-audio`'s `windows` on the version wgpu-hal 31 links (0.62), and remove the `wgpu` ignore in `.github/dependabot.yml`.

Steps:
- Bump `wgpu` to `31` in root `Cargo.toml`, update `rs/moq-video/src/render/` and `rs/moq-cli/src/play/` for any `wgpu` 31 API changes, update `rs/Cargo.nix`, and add a `MIGRATE.md` entry in `rs/moq-video/MIGRATE.md`.
- Run `moq-video` (`--features render`) and `moq-cli` (`--features play`) checks and tests.

Public API: breaking (`moq-video/render` re-exposes `wgpu` types; lands in `phase = "breaking"`). Wire: none.

## Closes

- [#10830](https://github.com/moq-dev/moq/issues/10830)
