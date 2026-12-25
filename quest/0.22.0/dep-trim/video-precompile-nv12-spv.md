# [S] Precompile nv12.wgsl and drop naga 31 from moq-video

## Goal

`moq-video`'s `vulkan-video` backend loads checked-in precompiled SPIR-V (`nv12.spv`)
instead of compiling static 62-line `nv12.wgsl` at runtime with `naga 31.0.1`,
removing `naga` from root `Cargo.toml`, `rs/moq-video/Cargo.toml`, and `Cargo.lock`
(eliminating the duplicate `naga`/`naga-types`/`bit-set`/`bit-vec` stack alongside
`wgpu 30` and multi-MB runtime compiler codegen).

Non-goals: runtime WGSL compilation or changing `nv12.wgsl`'s shader logic or push
constant layout.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ precompile
`rs/moq-video/src/encode/backend/vulkan/nv12.wgsl` into checked-in `nv12.spv`
(matching `rs/moq-video/src/frame/nv12_resize.ptx` and `rgba_to_nv12.ptx`) and delete
the workspace `naga = "31"` dependency (rejected: keeping `naga` at runtime or as a
build-dependency).

Implementation:

1. Compile `rs/moq-video/src/encode/backend/vulkan/nv12.wgsl` to SPIR-V 1.3 with the
   exact `naga::back::spv::Options` (`lang_version: (1, 3)` and bindings `0..3` in
   descriptor set `0`) currently in `rs/moq-video/src/encode/backend/vulkan/convert.rs:53-74`,
   writing `rs/moq-video/src/encode/backend/vulkan/nv12.spv` (tiny ~few KiB binary,
   well under the 500 KiB limit). Document the exact regeneration command in a header
   comment in `nv12.wgsl` (matching `nv12_resize.ptx:1-5`).
2. Update `convert.rs` to load `include_bytes!("nv12.spv")` into aligned `u32` words
   (e.g. `chunks_exact(4)` -> `u32::from_le_bytes`, validating length divisible by 4
   and SPIR-V magic `0x07230203`) and pass directly to `vk::ShaderModuleCreateInfo`.
3. Remove `dep:naga` from `vulkan-video` in `rs/moq-video/Cargo.toml:63,271` and
   `naga = "31"` from root `Cargo.toml:188`. Regenerate `Cargo.lock`,
   `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`, confirming `naga 31.0.1`,
   `naga-types 31.0.1`, `bit-set 0.11.1`, and `bit-vec 0.10.2` disappear from
   `Cargo.lock`.
4. Add `|| lib.hasSuffix ".spv" path` to `filterSources` in `nix/crates.nix:17-22`
   and extend `checks.package-source-assets` in `flake.nix:908-918` to assert
   `nv12.spv` is packaged alongside `nv12_resize.ptx` (or verify `moq-video`'s Nix
   source includes it).
5. Verify with `cargo check -p moq-video --features vulkan-video`,
   `cargo nextest run -p moq-video --features vulkan-video`, `nix flake check`, and
   `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - compiles Linux-only `moq-video` `vulkan-video` feature
- nix - validates `nix/crates.nix` `.spv` source filter and `flake.nix` check

## Related

- [Bump workspace wgpu to 31](/quest/0.23/wgpu-31.md) - `wgpu`'s internal `naga` stays independent of `vulkan-video`
