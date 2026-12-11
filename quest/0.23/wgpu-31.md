# [S] Bump workspace wgpu to 31

## Goal

The workspace bumps `wgpu` from `30` to `31` across `moq-video/render` and `moq-cli/play` so [moq-dev/studio#369](https://github.com/moq-dev/studio/pull/369) can drop its `wgpu-core 30` fork patch once `egui-wgpu` also ships `wgpu` 31.

Non-goals: waiting on `emilk/egui#9018` before landing in `moq`.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10830](https://github.com/moq-dev/moq/issues/10830).

Root `Cargo.toml:255` pins `wgpu = "30"`, used behind `moq-video`'s `render` feature (`rs/moq-video/src/render/`) and `moq-cli`'s `play` feature (`rs/moq-cli/src/play/`). Because `moq_video::render::Renderer` exposes `wgpu::Device` and `wgpu::Texture` in its public API, this is a **breaking public API change** for `moq-video/render` and is placed in `0.23` for `phase = "breaking"` (after the `0.22.0` cut).

Steps:
- Bump `wgpu` to `31` in root `Cargo.toml`, update `rs/moq-video/src/render/` and `rs/moq-cli/src/play/` for any `wgpu` 31 API changes, update `rs/Cargo.nix`, and add a `MIGRATE.md` entry in `rs/moq-video/MIGRATE.md`.
- Run `moq-video` (`--features render`) and `moq-cli` (`--features play`) checks and tests.

Public API: breaking (`moq-video/render` re-exposes `wgpu` types; lands in `phase = "breaking"`). Wire: none.

## Closes

- [#10830](https://github.com/moq-dev/moq/issues/10830)
