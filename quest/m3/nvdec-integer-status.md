# [XS] Adopt integer NVDEC statuses from kodecs-nvenc in moq-video

## Goal

`rs/moq-video/src/decode/backend/nvdec.rs` bumps `kodecs-nvenc` to the release returning raw integer `cuvid` status codes instead of transmuting undocumented driver integers into Rust's `CUresult` enum across FFI.

Non-goals: changing `moq-video` public APIs or other NVDEC behavior.

## Plan

Follow-up of [the kodecs epic](https://github.com/moq-dev/moq/blob/326b407b560d8cbdfafae1b7416aadc0ddf24f41/quest/m2/kodecs/README.md) and `moq-dev/kodecs#53`, tracked in [moq-dev/moq#10323](https://github.com/moq-dev/moq/issues/10323).

Currently `Cargo.toml` pins `kodecs-nvenc = "0.1.0"` and `rs/moq-video/src/decode/backend/nvdec.rs` compares 6 cuvid calls against `cudarc::driver::sys::CUresult::CUDA_SUCCESS` (plus 3 ignored cleanup return values).

Steps:
- Bump `kodecs-nvenc` in `Cargo.toml` (and regenerate `nix/Cargo.nix` / `workspace-hack`).
- Update all cuvid status checks in `rs/moq-video/src/decode/backend/nvdec.rs` to check integer status codes cleanly without `CUresult` enum UB.

Public API: none. Wire: none.

## Waiting

- moq-dev/kodecs: publish the next `kodecs-nvenc` release containing `moq-dev/kodecs#53` (integer NVDEC return statuses) on crates.io; check with `cargo info kodecs-nvenc`.

## Closes

- [#10323](https://github.com/moq-dev/moq/issues/10323)
