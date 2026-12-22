import Foundation
import MoqFFI

/// Native audio encoding, publication, and decoding.
public enum Audio {
    /// The PCM layout (format, sample rate, channels) written to a `Producer`.
    public typealias EncoderInput = MoqFFI.MoqAudioEncoderInput
    /// The codec side: codec, rate, channels, bitrate, and frame duration.
    public typealias EncoderOutput = MoqFFI.MoqAudioEncoderOutput
    /// The PCM layout a `Consumer` delivers, how stale a group may get, and its playout delay.
    public typealias DecoderOutput = MoqFFI.MoqAudioDecoderOutput
    /// Interleaved PCM with its presentation timestamp.
    public typealias Frame = MoqFFI.MoqAudioFrame
    /// One item a `Consumer` reads, in delivery order: `.frame`, a `.gap` where media
    /// was lost, an `.end` where the publisher stopped its encoder, or `.unknown` for a
    /// kind this version cannot name yet, carrying no media: read past it.
    public typealias Read = MoqAudioRead
    /// One encoded payload from an `Encoder`.
    public typealias Packet = MoqAudioPacket
    /// The packets an `Encoder` drains on finish and the padded samples to discard.
    public typealias EncoderFinish = MoqAudioEncoderFinished
    /// Selects the audio encoder codec. Build one with `Codec.opus()` or `Codec.aac()`.
    public typealias Codec = MoqFFI.MoqAudioCodec
    /// The PCM sample layout written to a `Producer` or delivered by a `Consumer`. Build one
    /// with a constructor such as `SampleFormat.f32()` or `SampleFormat.s16Planar()`.
    public typealias SampleFormat = MoqFFI.MoqAudioSampleFormat
    /// A catalog audio rendition, its ID, and how to decode it.
    public typealias TrackConfig = MoqFFI.MoqAudioTrackConfig

    /// Write side of a raw-audio track. PCM written here is encoded (e.g. to Opus)
    /// inside the FFI boundary per the `EncoderInput`/`EncoderOutput` given at construction.
    public final class Producer: Sendable {
        let ffi: MoqAudioProducer

        /// Open an audio track on the catalog's broadcast and register its rendition.
        public init(
            catalog: Media.CatalogProducer,
            input: EncoderInput,
            output: EncoderOutput,
            track: String? = nil,
            bandwidth: Allocator? = nil
        ) throws {
            try checkDuration(output.frameDuration, "frameDuration")
            ffi = try MoqAudioProducer(
                catalog: catalog.ffi,
                options: MoqAudioProducerOptions(
                    input: input, output: output, track: track, bandwidth: bandwidth?.ffi))
        }

        private init(_ ffi: MoqAudioProducer) {
            self.ffi = ffi
        }

        /// Open an audio track on the track a subscriber's `request` asks for, which names it.
        ///
        /// This is how an on-demand publisher serves a track asked for again after its producer
        /// was released while read: pass the settings it was first published with. Settings that
        /// change the track info its readers hold end the track with `MalformedTrack` and throw here;
        /// nothing checks the codec settings, which its readers decode with, so keep those too.
        /// The request must belong to the catalog's broadcast, and a config that can't be encoded
        /// rejects it with `NotFound`.
        public static func requested(
            catalog: Media.CatalogProducer,
            request: TrackRequest,
            input: EncoderInput,
            output: EncoderOutput,
            bandwidth: Allocator? = nil
        ) throws -> Producer {
            try checkDuration(output.frameDuration, "frameDuration")
            return Producer(
                try MoqAudioProducer.requested(
                    catalog: catalog.ffi, request: request.ffi,
                    options: MoqAudioProducerOptions(
                        input: input, output: output, track: nil, bandwidth: bandwidth?.ffi)))
        }

        /// A watch-only handle to whether the audio track has subscribers.
        public func demand() throws -> TrackDemand {
            TrackDemand(try ffi.demand())
        }

        /// Re-anchor the timeline to the next frame after an idle gap.
        public func reanchor() throws {
            try ffi.reanchor()
        }

        /// Encode and write one PCM frame.
        public func write(_ frame: Frame) throws {
            try ffi.write(frame: frame)
        }

        /// This encoder's bandwidth reservation, if published against a session allocator.
        public func reservation() -> Reservation? {
            ffi.reservation().map(Reservation.init)
        }

        /// Finish the track and finalize encoding.
        public func finish() throws {
            try ffi.finish()
        }

        /// Release the track without finishing it, as releasing the last reference does. Later
        /// calls throw `Closed`; closing again is a no-op.
        public func close() { ffi.close() }
    }

    /// Read side of a raw-audio track. Iterating yields decoded PCM frames in the
    /// layout declared by the `TrackConfig.output` passed to `subscribe`, and the gaps
    /// and encoder ends between them.
    public final class Consumer: AsyncSequence, Sendable {
        /// The frame, gap, or end emitted by this sequence.
        public typealias Element = Read

        let ffi: MoqAudioConsumer

        init(_ ffi: MoqAudioConsumer) {
            self.ffi = ffi
        }

        /// Subscribe to a catalog audio rendition and decode it, following its broadcast and track.
        public static func subscribe(broadcast: BroadcastConsumer, config: TrackConfig) async throws -> Consumer {
            try checkAudio(config.rendition)
            try checkDelay(config.output.delay)
            return Consumer(try await MoqAudioConsumer.subscribe(broadcast: broadcast.ffi, config: config))
        }

        /// The next frame, gap, or end, or `nil` once the track ends or is closed.
        public func next() async throws -> Read? {
            try await ffi.next()
        }

        /// Delivered PCM sample rate in Hz after resampling.
        public var sampleRate: UInt32 { ffi.sampleRate() }

        /// Delivered PCM channel count after remixing.
        public var channels: UInt32 { ffi.channels() }

        /// The playout delay to hold ahead of the playhead: the fixed `DecoderOutput.delay.min`,
        /// or with `DecoderOutput.estimate` the estimate from every frame read so far.
        public var delay: TimeInterval { ffi.delay() }

        /// Cancel all current and future reads.
        public func cancel() {
            ffi.cancel()
        }

        /// Create an iterator that cancels native reads when iteration ends.
        public func makeAsyncIterator() -> AsyncThrowingStream<Read, Swift.Error>.Iterator {

            moqStream(cancel: { [ffi] in ffi.cancel() }) { [ffi] in
                try await ffi.next()
            }.makeAsyncIterator()
        }
    }

    /// Encodes PCM without publishing it.
    ///
    /// AAC starts with the encoder's priming, which the AudioSpecificConfig cannot declare: 2112
    /// samples on AudioToolbox (macOS and iOS), none on Media Foundation (Windows), and 1024 from
    /// the software encoder elsewhere. Stamp packet `n` at `origin + n * 1024 - priming` samples, as
    /// `Producer` does, or the audio decodes that much late. `Producer` picks an origin at least
    /// the priming past zero and past the previous stream's end, so no packet stamps negative or
    /// overlaps it.
    public final class Encoder: Sendable {
        let ffi: MoqAudioEncoder

        /// Open a codec-only encoder.
        public init(output: EncoderOutput) async throws {
            try checkDuration(output.frameDuration, "frameDuration")
            ffi = try await MoqAudioEncoder.open(output: output)
        }

        /// Samples per channel each `encode` call takes.
        public var frameSize: UInt64 {
            get throws { try ffi.frameSize() }
        }

        /// The OpusHead or AudioSpecificConfig that publishes these packets via `Media.TrackProducer.audio`.
        public func trackInit() throws -> Media.AudioInit { try ffi.trackInit() }

        /// Retune the live encoder in bits per second.
        public func setBitrate(_ bitrate: UInt64) async throws { try await ffi.setBitrate(bitrate: bitrate) }

        /// Submit one codec-sized interleaved f32 frame, whose packet `receive` returns.
        public func encode(_ pcm: [Float]) async throws { try await ffi.encode(pcm: pcm) }

        /// Pop the oldest ready packet, or nil while the codec holds the rest; call until nil.
        public func receive() throws -> Packet? { try ffi.receive() }

        /// Mark the end of input, so `receive` returns every packet the codec still holds, without closing the encoder.
        ///
        /// Nothing is padded, so the input the codec's lookahead still holds never comes out: AAC drops
        /// its priming's worth, the last 2112 samples on AudioToolbox (44 ms at 48 kHz) or 1024 from
        /// the software encoder, and primes again from the next frame. Media Foundation's AAC, Opus,
        /// and PCM drop nothing. End a stream with `finish` instead.
        public func flush() async throws { try await ffi.flush() }

        /// Pad an optional partial frame, drain the codec, and close the encoder.
        public func finish(_ pcm: [Float] = []) async throws -> EncoderFinish { try await ffi.finish(pcm: pcm) }

        /// Release the codec, dropping any packet not yet received. A call in flight finishes
        /// first. Later calls throw `Closed`; closing again is a no-op.
        public func close() { ffi.close() }
    }
}
