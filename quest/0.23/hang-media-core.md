# [L] Spike: fold thin MoQ media core from moq-mux into hang

## Goal

Implement and evaluate as a spike moving `moq-mux`'s MoQ media core (catalog producer/consumer/history/select/estimate, wire `container::{Producer,Consumer,legacy,loc,cts,raw,captions,text}` + CMAF wire framing, codec importers/splitters used by native video/WebRTC publishers (`codec::{h264,h265,av1}::{Import,Split}`, `codec::annexb`, and config descriptors), `sync`, `jitter`, `rate`, `select`, `follow`, `Ingest`, `Linger`, and `Source`/`Binding`) into `rs/hang`, keeping `rs/moq-mux` strictly for byte-stream file/stream container import/export (`ts`, `fmp4::Import`/`Export`/`Muxer`, `mp4`, `mkv`, `flv`, `import::*`). Drop `moq-mux` from `[dependencies]` of `moq-video`, `moq-audio`, `moq-watch`, `moq-transcode`, and `moq-webrtc` (keeping it only in `[dev-dependencies]` for conformance tests where needed). After implementation, evaluate incremental rebuild scope, actual dependency-graph weight (accounting for `mp4-atom` and codec bitstream parsers pulled into `hang`), compile time, and downstream migration cost across `moq.pro`, `kixel.ai`, `studio`, `obs`, and `rattle2` to decide whether the split is a clear net improvement worth landing in `0.23`.

Non-goals: landing without a post-implementation improvement verdict; merging `moq-{hls,webrtc,srt,rtmp,rtsp,archive}` gateway crates (imported directly by `moq.pro`, `kixel.ai`, `obs`, `rattle2`, and `code`); duplicating [kodecs-mpegts](/quest/0.22.x/kodecs-mpegts.md) or the upstream container extractions in `moq-dev/kodecs`; changing wire or catalog formats.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ spike folding `moq-mux`'s MoQ media core into `rs/hang` (`0.23` breaking) rather than creating a new `moq-media`/`moq-containers` crate or keeping everything behind Cargo features in `moq-mux`, while keeping gateway crates separate and extracting pure container/codec engines upstream to `moq-dev/kodecs`; evaluate after implementation whether it is a clear net improvement before landing (rejected: new `rs/moq-containers` crate; feature-gating containers inside one `moq-mux` crate; merging downstream-imported gateway crates).

### Verified baseline

- Every one of the 16 workspace crates depending on `moq-mux` already depends on `hang`.
- **Byte-stream container import/export (`ts`, `fmp4::Import`/`Export`/`Muxer`, `mp4`, `mkv`, `flv`, `import::*`)** is used in production by `moq-cli`, `moq-hls`, `moq-srt`, `moq-rtmp`, `moq-gst`, `moq-ffi` (`rs/moq-ffi/src/media.rs`), and `libmoq` (`rs/libmoq/src/publish.rs:588-717`: `import::ContainerInit`, `import::Demuxer`, `container::fmp4::Error`). By contrast, `moq-video`, `moq-audio`, and `moq-transcode` reference those byte-stream importers/exporters only in `#[cfg(test)]` / `tests/`, and `moq-watch` and `moq-webrtc` do not use them at all.
- **Dependencies that move into `hang` (must be weighed in the spike's evaluation)**:
  - `rs/moq-mux/src/catalog/msf/consumer.rs:511-589` (`cmaf_moov`) and `rs/moq-mux/src/catalog/hang/container.rs:67` (`fmp4::Wire::from_init`) parse ISOBMFF init/fragment atoms via `mp4-atom`, so `hang` gains `mp4-atom` unless CMAF/MSF init parsing is feature-gated or split. `catalog/hang/container.rs:208` references `mpeg2ts::ts::TsPacket::SIZE`, which is a fixed `188`-byte constant and should not pull `mpeg2ts` into `hang` (or keep `Format::Mpeg2ts` passthrough in `moq-mux`).
  - `rs/moq-video/src/encode/publisher.rs:36-45` (`h264::Split`, `h264::Import`, `h265::Import`, `av1::Import`), `rs/moq-video/src/decode/vui.rs:9` (`annexb::NalIterator`), and `rs/moq-webrtc/src/codec/{h264,av1}.rs` use `moq_mux::codec` in production. Dropping `moq-mux` from `moq-video` and `moq-webrtc` therefore requires moving those codec importers/splitters (and `kodecs-h264`, `kodecs-h265`, `scuffle-av1`, `bitstream-io`, until [kodecs-parsers](/quest/0.24/kodecs-parsers.md) extracts them) into `hang`, or evaluating leaving `moq-video`/`moq-webrtc` on `moq-mux` if moving codec importers bloats `hang` too much.
- **What `hang` drops completely**: the ~115k LoC byte-stream container stacks (`ts` 75.9k, `fmp4`+`mp4` 29.8k, `mkv` 10.4k, `flv` 7.8k) and their dependencies (`mpeg2ts`/`kodecs-mpegts`, `ebml-iterable`, `webm-iterable`, `roxmltree`, `crc`).

### Spike scope & evaluation

1. Move `catalog` producer/consumer/history/select/estimate, wire `container::{Producer,Consumer,legacy,loc,cts,raw,captions,text}` + `fmp4::Wire` (replacing `mpeg2ts::ts::TsPacket::SIZE` with a local 188-byte constant or keeping `Format::Mpeg2ts` in `moq-mux`), codec importers/splitters/descriptors (`codec::{h264,h265,av1,annexb,...}`), `sync`, `jitter`, `rate`, `select`, `follow`, `Ingest`, `Linger`, and `Source`/`Binding` into `rs/hang` (comparing whether `codec` importers belong in `hang` vs keeping `moq-video`/`moq-webrtc` on `moq-mux`).
2. Keep `rs/moq-mux` focused on byte-stream container import/export (`ts`, `fmp4::Import`/`Export`/`Muxer`, `mp4`, `mkv`, `flv`, `import::*`), depending on `hang`. Keep `libmoq` and `moq-ffi`'s container import paths on `moq-mux`.
3. Drop `moq-mux` from `[dependencies]` of `moq-video`, `moq-audio`, `moq-watch`, `moq-transcode`, and `moq-webrtc` (keeping it only in `[dev-dependencies]` where conformance tests need container fixtures).
4. **Post-implementation evaluation (keep/drop verdict)**:
   - Measure before/after warm incremental rebuild counts and CPU/wall time for `moq-mux` container edits (`container/ts/export.rs`, `container/fmp4/export.rs`, `container/mkv/import.rs`), direct/transitive crate counts for `hang`, `moq-video`, `moq-audio`, `moq-watch`, and `moq-webrtc` (explicitly checking whether `mp4-atom` + codec parsers in `hang` undercut the win), and `cargo check` / `just check` cost.
   - Audit downstream migration scope for `moq.pro`, `kixel.ai`, `studio`, `obs`, and `rattle2`, drafting `hang`/`moq-mux` `MIGRATE.md` entries if the verdict is keep.
   - Land only if the measured build/dependency win justifies both `hang`'s added deps (`mp4-atom`, codec parsers) and the `0.23` breaking import migration; otherwise record findings and drop.

Public API: breaking in `0.23` (`moq-mux` media-core modules move into `hang`; `moq-mux` retains byte-stream container import/export). Wire: none.

## Related

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - extracts the pure MPEG-TS engine out of `moq-mux`
- [Spike: adopt kodecs-mp4 in moq-mux](/quest/0.24/kodecs-mp4.md) - extracts pure fMP4/MP4 out of `moq-mux`
- [Spike: adopt kodecs-mkv in moq-mux](/quest/0.24/kodecs-mkv.md) - extracts pure MKV/WebM out of `moq-mux`
- [Spike: adopt kodecs-flv in moq-mux](/quest/0.24/kodecs-flv.md) - extracts pure FLV out of `moq-mux`
- [Spike: adopt extracted codec parsers from kodecs](/quest/0.24/kodecs-parsers.md) - extracts pure codec/caption bitstream parsers into `moq-dev/kodecs`
