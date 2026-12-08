# [M] Transcribe on local hardware

## Goal

`moq-transcribe` gains a self-hosted backend built on `whisper.cpp` through `whisper-rs`, which runs with no hosted API across NVIDIA, AMD, and Intel GPUs, Apple GPUs (Metal), and CPU, choosing the backend at setup from what the host has. The caller supplies the model weights.

## Plan

Decided 2026-11-17 (maintainer, `/quest-plan`): ✅ NVIDIA, Vulkan, Metal, and CPU (rejected: NVIDIA and CPU only). Why: transcription should run wherever `moq-transcode` does.

Decided 2026-11-23 (maintainer, `/quest-run`): ✅ `whisper.cpp` through `whisper-rs` (rejected: `candle` Whisper, pure Rust with no Vulkan; `sherpa-onnx`, through ONNX Runtime, which has no Vulkan).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ gate on a `/quest-plan` session settling the `moq-transcribe` `Config` API shape, Cargo feature gating, Nix/C++ build dependencies, Vulkan-vs-CUDA on NVIDIA, VAD choice, and GPU-less CI tests before implementation starts.

Design gaps to settle in `/quest-plan`:
1. **`Config` public API and Cargo feature gating:** `rs/moq-transcribe/src/config.rs:15-43` currently hardcodes `pub deepgram: deepgram::Config` and `Config::new(deepgram::Config)`. Settle the backend-enum/additive `Config` API shape (preserving `phase = "additive"` if needed or marking breaking in `m4`) and feature-gate `whisper-rs` (C++ CMake + `bindgen` build) so default `cargo test` and `cargo-zigbuild` packaging stay lean.
2. **Linux GPU backend & Nix tooling:** `flake.nix` currently lacks `vulkan-loader`, `vulkan-headers`, `shaderc`/`glslc`, CUDA, and `whisper.cpp` CMake inputs. Decide whether NVIDIA on Linux uses Vulkan (avoiding CUDA toolkit bloat) or a separate CUDA feature.
3. **Endpointing / VAD:** Whisper decodes windows rather than streaming and has no endpointing (Deepgram endpoints server-side). Pick the VAD algorithm/crate and window/stride/overlap policy (speech onset opens an utterance, pause commits a final segment with optional interim updates where hardware keeps up, trailing silence finishes the group, plus per-segment language ID).
4. **CI test strategy:** Decide how CI verifies local transcription without GPUs or multi-hundred-MB weights (for example a tiny test model or mocked/CPU-only smoke test).

Public API: additive or breaking `moq-transcribe::Config` backend selection (TBD in `/quest-plan`). Wire: none.

## Waiting

- Maintainer (action): run a `/quest-plan` session to settle `moq-transcribe::Config` API + Cargo feature gating, Vulkan-only Linux vs CUDA, VAD crate/policy, and Nix + GPU-less CI test strategy (verify: Plan records all four settled choices and this wait is deleted).
