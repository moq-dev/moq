# [M] AudioToolbox decode on macOS and iOS

## Goal

On macOS and iOS, `moq-audio` decodes AAC-LC, HE-AAC v1 and v2, and
multichannel AAC through AudioToolbox, and whichever of AC-3, E-AC-3, MP3, and
FLAC the framework opens. The OBS source and `moq play` play the streams #3498
documents as unsupported.

## Plan

An `AudioConverter` from the packetized format to interleaved `f32` at the
codec's native rate and layout, behind the decode seam
(`rs/moq-audio/src/decode/backend`) as the first platform candidate on
`target_os = "macos"` and `"ios"`. `objc2-audio-toolbox` is the binding,
alongside the `objc2-core-audio-types` the crate already carries.

- With a platform tier in place, `Auto` falling past a refusing platform
  decoder to software should warn, as moq-video's `select` does; the seam
  only aggregates the refusals into its error today.

- Build the `AudioStreamBasicDescription` and magic cookie from the catalog
  description; the converter reports the output layout, which maps to
  `Layout` from the AudioChannelLayout tag rather than a count.
- HE-AAC: the converter reads SBR in band and reports the doubled rate; the
  seam passes it through. No config-level guessing.
- Priming and remainder: AudioToolbox reports `kAudioConverterPrimeInfo`;
  report it as the backend's startup delay, which the front end trims, so
  timestamps line up with symphonia's output on the same stream.
- Every codec the backend advertises has a fixture and a decode test, and the
  test asserts the layout order matches the canonical one (the LFE and centre
  end up where `Layout` says).
- iOS: the binding compiles into the moq-ffi iOS slice; runtime proof waits
  on a device like the rest of the mobile line.
- Docs: the `decode` row in `doc/lib/rs/moq-audio.md` ("AAC-LC (mono or
  stereo)") names what macOS and iOS also decode.

Media Foundation decode (`rs/moq-audio/src/decode/backend/mediafoundation.rs`)
is the same shape on Windows: its AAC decoder holds a packet's output until the
next packet, which `decode::Consumer` places, and its conformance vectors
(HE-AAC v1/v2, 5.1) are the ones this backend joins. It advertises only what
symphonia can't decode (`Candidate::supports` sees the whole `AudioConfig`):
HE-AAC the config signals, AAC-LC with three or more channels, and AC-3/E-AC-3,
leaving mono and stereo AAC-LC to symphonia. Decide whether AudioToolbox takes
the same split or all AAC.
