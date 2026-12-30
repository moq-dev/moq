<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

[![Documentation](https://docs.rs/moq-mux/badge.svg)](https://docs.rs/moq-mux/)
[![Crates.io](https://img.shields.io/crates/v/moq-mux.svg)](https://crates.io/crates/moq-mux)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-mux

Media muxers and demuxers for [Media over QUIC](https://moq.dev). Takes
containerized or raw-codec media in, produces a [hang](https://github.com/moq-dev/moq/tree/main/rs/hang) broadcast - or the other way around.

**Containers:** fMP4 / CMAF, regular MP4 (import and seek index), MKV / WebM, MPEG-TS, FLV, LOC, hang Legacy.
**Codecs:** H.264, H.265, AV1, AAC, Opus.

The `flv`, `mkv`, `mp4`, `ts`, and `xml` features gate the file and stream formats, all on by default. With
`default-features = false`, keep `mp4` to read CMAF tracks.

The crate splits along two axes:

- `container::*` describes how media frames are packaged on the wire (and
  sometimes in a file). Each container owns its wire encoder plus any
  matching file-format import/export.
- `codec::*` parses each codec's configuration record and provides an
  importer that publishes a raw bitstream into a broadcast.

For format-string dispatch (e.g. `--format h264`), parse an `import::Format` and use
`import::Track`, `import::TrackStream`, or `import::Demuxer`. For lower-level control, instantiate a codec/container
importer directly.

See the [API docs](https://docs.rs/moq-mux/) for the full module map.
