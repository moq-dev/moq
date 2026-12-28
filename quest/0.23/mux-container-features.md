# [M] Feature-gate moq-mux container families

## Goal

Put `moq-mux`'s byte-stream container families (`flv`, `mp4`, `mkv`, `ts`, `xml`) behind Cargo features in `0.23` (`phase = "breaking"`) so single-format consumers such as `moq-rtmp` (and downstream `moq-dev/obs`'s `moq-ingest`) can compile `moq-mux` with only the formats they use (`default-features = false, features = ["flv"]`) and avoid pulling `ebml-iterable`/`webm-iterable` (including `syn 1`), `mpeg2ts`/`crc`, and `roxmltree`, while keeping CMAF playback enabled on all native player/decoder crates.

Non-goals: changing wire formats; removing core MoQ wire containers (`legacy`, `loc`, `raw`, `cts`); rewriting always-compiled codec decoder-configuration record parsers (`avcC`/`hvcC`/`av1C`/`vpcC` in `codec/{h264,h265,av1,vp8,vp9}` and `catalog::msf`) off `mp4-atom` (keep `mp4-atom` unconditional until codec-record parsing leaves it in `0.24`); or duplicating upstream container extraction into `moq-dev/kodecs` (tracked by `/quest/0.22.x/kodecs-mpegts.md` and `/quest/0.24/kodecs-*.md`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ target `0.23` (`phase = "breaking"`) for gating `moq-mux` container families because `rs/moq-mux/Cargo.toml:19` currently has `default = []` with unconditional `pub mod {flv,fmp4,isobmff,mp4,mkv,ts}` exports, so moving them behind features breaks `default-features = false` callers (rejected: breaking `moq-mux` in `0.22.x`; skipping container gates).

Verified state on `main`:
- `rs/moq-mux/Cargo.toml:19-54`: `default = []` and all container dependencies (`ebml-iterable`, `webm-iterable`, `mp4-atom`, `mpeg2ts`, `crc`, `roxmltree`, `isolang`) are unconditional.
- `mp4-atom` is not container-only: always-compiled codec modules (`rs/moq-mux/src/codec/{h264,h265,av1,vp8,vp9}/mod.rs`, called by FLV import too at `container/flv/import.rs:763-764`) and `rs/moq-mux/src/catalog/msf/consumer.rs:520` parse `avcC`/`hvcC`/`av1C`/`vpcC` and init boxes through `mp4-atom`, so `mp4-atom` stays unconditional here while `fmp4`/`isobmff`/`mp4` container modules are gated behind `mp4`.
- `rs/moq-mux/src/container/mod.rs:36-65`: exports `pub mod {cts,flv,fmp4,isobmff,legacy,loc,mkv,mp4,raw,ts}` plus private `ttml`, `auto`, `source`, and a compile-time `assert_sync` block naming `fmp4::Import`, `mkv::Import`, `flv::Import`, and `ts::Import`.
- Native playback and bridge crates (`moq-audio`, `moq-video`, `moq-watch`, `moq-transcode`, `moq-ffi`, `libmoq`, `moq-gst`, `moq-hls`) decode catalog tracks via `moq_mux::catalog::hang::Wire::try_from(...)`, whose `Container::Cmaf` arm uses `fmp4::Wire` (`rs/moq-mux/src/catalog/hang/container.rs:67`).

Steps:

1. **Define container features in `rs/moq-mux/Cargo.toml`**:
   - Add features `flv`, `mp4` (`mp4 = ["xml"]`, gating `fmp4` + `mp4` + `isobmff` container modules and keeping `rs/moq-mux/src/container/fmp4/text.rs`'s `stpp` TTML support intact; keep `mp4-atom` unconditional for codec config records and MSF until `0.24`), `mkv` (`dep:ebml-iterable`, `dep:webm-iterable`), `ts` (`dep:kodecs-mpegts`, plus `dep:mpeg2ts` if not yet removed by [remove-deprecated-apis](/quest/0.23/remove-deprecated-apis.md), and `dep:crc`), and `xml` (TTML/XML subtitle helpers, `dep:roxmltree`; keep `isolang` gated if only used by container/text modules).
   - Enable the container features in `default = ["flv", "mkv", "mp4", "ts", "xml"]` so external `moq-mux` users keep ergonomic defaults (or match `0.23` workspace convention with `default-features = false` in root `Cargo.toml` so each workspace crate names only the containers it uses).
2. **Gate modules and dispatch points cleanly**:
   - Gate `pub mod flv`, `pub mod fmp4`/`isobmff`/`mp4`, `pub mod mkv`, `pub mod ts`, `mod ttml`, `assert_sync` checks, `import/format.rs`, `container/auto.rs`, `container/source.rs`, `catalog/hang/container.rs` (return an explicit disabled-feature error on `Container::Cmaf` only when `mp4` is off), `error.rs`, and `fuzz` targets so every feature subset compiles cleanly (including `--no-default-features`, each single container feature alone, and `--all-features`).
   - Update `[package.metadata.docs.rs]` so docs.rs documents all container modules.
3. **Narrow workspace consumer manifests**:
   - Set `moq-mux = { version = ..., path = "rs/moq-mux", default-features = false }` in root `Cargo.toml` and enable only the needed container features per workspace crate:
     - Single-format / non-CMAF ingest crates: `rs/moq-rtmp/Cargo.toml` enables only `"flv"`, `rs/moq-srt/Cargo.toml` enables only `"ts"`, and `rs/moq-rtsp/Cargo.toml` enables no container features (codec importers only).
     - Native CMAF-capable playback, transcode, HLS, and GStreamer crates (`moq-audio`, `moq-video`, `moq-watch`, `moq-transcode`, `moq-hls`, `moq-gst`, and `moq-webrtc` if its egress reads `hang::Wire` CMAF tracks) explicitly enable `"mp4"` (which pulls `"xml"` for fMP4 `stpp`/TTML) so `Container::Cmaf` decoding never regresses.
     - Multi-format CLI and FFI binding crates (`rs/moq-cli/Cargo.toml`, `rs/moq-ffi/Cargo.toml`, and `rs/libmoq/Cargo.toml`, where `MoqContainerFormat` / `ContainerFormat` publicly exposes `fmp4`, `mkv`, `ts`, and `flv`) enable all container features they expose.
4. **Verify & document**:
   - Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`.
   - Confirm `cargo tree -p moq-rtmp -e normal` drops `ebml-iterable`, `webm-iterable`, `syn 1`, `kodecs-mpegts`, `mpeg2ts`, `crc`, and `roxmltree` (noting `mp4-atom` remains for `avcC`/`hvcC` codec records until `0.24`), and report before/after crate counts in the PR body.
   - Document the breaking feature change in `rs/moq-mux/MIGRATE.md` and mark the PR title with `!`; run `just rs features`, `just api-diff`, and `just ci`.

Public API: breaking (moves `moq_mux::container::{flv,fmp4,isobmff,mp4,mkv,ts}` and XML/TTML helpers behind optional Cargo features in `0.23`). Wire: none.

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - lands `kodecs-mpegts` before gating `moq-mux`'s `ts` container feature

## Closes

- [#14035](https://github.com/moq-dev/moq/issues/14035)

## Related

- [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md) - sibling `0.23` feature-default cleanup
- [Make async unconditional and drop the no-async feature matrix](/quest/0.23/drop-no-async-feature.md) - removes `moq-mux`'s `async` feature in `0.23`
- [Adopt kodecs-flv in moq-mux](/quest/0.24/kodecs-flv.md) - future `kodecs` extraction for FLV
- [Adopt kodecs-mkv in moq-mux](/quest/0.24/kodecs-mkv.md) - future `kodecs` extraction for MKV
- [Adopt kodecs-mp4 in moq-mux](/quest/0.24/kodecs-mp4.md) - future `kodecs` extraction for MP4/fMP4
- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - `0.22.x` `kodecs` extraction for MPEG-TS (lands before `0.23`)
