package dev.moq

// Constructors for [VideoEncoderBackend]. It is a sealed class, whose subtypes
// Kotlin 2.0.21 cannot reach through the typealias in Aliases.kt
// (`VideoEncoderBackend.Software` does not resolve), so these keep the whole
// publish surface inside `dev.moq` rather than sending callers to `uniffi.moq`
// for one argument.

/** Prefer a platform hardware encoder, falling back to software. */
val autoEncoder: VideoEncoderBackend = uniffi.moq.MoqVideoEncoderBackend.Auto

/**
 * Hardware only; fails if none is available. On Android this means MediaCodec, whose preferred
 * encoder is a software one on a device without hardware for the codec, such as an emulator.
 */
val hardwareEncoder: VideoEncoderBackend = uniffi.moq.MoqVideoEncoderBackend.Hardware

/** Software only (openh264, H.264 only). */
val softwareEncoder: VideoEncoderBackend = uniffi.moq.MoqVideoEncoderBackend.Software

/**
 * A specific backend these bindings compile: `"videotoolbox"` (macOS, iOS), `"mediafoundation"`
 * (Windows), `"mediacodec"` (Android), `"nvenc"` / `"vaapi"` (Linux), or `"openh264"` (software,
 * everywhere). Naming one this build lacks fails with a no-encoder error.
 */
fun namedEncoder(name: String): VideoEncoderBackend = uniffi.moq.MoqVideoEncoderBackend.Named(name)
