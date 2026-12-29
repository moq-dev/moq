[![Documentation](https://docs.rs/hang/badge.svg)](https://docs.rs/hang/)
[![Crates.io](https://img.shields.io/crates/v/hang.svg)](https://crates.io/crates/hang)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# hang

A media library built on top of [`moq-net`](https://crates.io/crates/moq-net) for streaming audio and video.
`hang` provides media-specific functionality, split into a few components:

- **Broadcast**: A discoverable collection of tracks, documented using a catalog.
- **Catalog**: Metadata describing the available tracks, codec information, etc. This is a live track itself and is updated as tracks are added/removed/changed.
- **Sync**: The catalog's `sync` section: the broadcast's clock and the join interval, the longest group of any track, which an HLS edge numbers segments on.
- **Track**: Audio/video streams, as well as other types of data.
- **Group**: A group of pictures (video) or collection of samples (audio). Each group is independently decodable.
- **Frame**: A timestamp and a codec payload pair.

## Supported Codecs

Follows the [WebCodecs specification](https://www.w3.org/TR/webcodecs/#video-decoder-config) for codec metadata.

- **Video:** H.264, H.265, VP8, VP9, AV1
- **Audio:** AAC, Opus

## CMAF Import

For importing fMP4/CMAF files, see the `moq-mux` crate. For HLS, see the `moq-hls` crate.

## Examples

- [Publishing a video track](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/video.rs)
