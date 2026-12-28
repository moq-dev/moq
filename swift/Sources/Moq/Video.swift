import Foundation
import MoqFFI

/// Native video encoding, publication, and decoding.
public enum Video {
    /// An exact video frame rate in frames per second.
    public typealias FrameRate = MoqFFI.MoqVideoFrameRate

    /// The raw frame layout, resolution, and framerate the caller writes.
    public typealias EncoderInput = MoqFFI.MoqVideoEncoderInput
    /// The codec, bitrate, join interval, and backend preference.
    public typealias EncoderOutput = MoqFFI.MoqVideoEncoderOutput
    /// Selects the decoder and configures what a `Consumer` delivers.
    /// Set `backend: .software` to use kodecs-h264 for H.264.
    public typealias DecoderOutput = MoqFFI.MoqVideoDecoderOutput
    /// A specific encoder or decoder: `.hardware`, `.software`, or one `.named` backend. A `nil`
    /// backend prefers a platform hardware codec, falling back to software.
    public typealias Backend = MoqFFI.MoqVideoBackend
    /// One raw picture with its presentation timestamp.
    public typealias Frame = MoqFFI.MoqVideoFrame
    /// One item a `Consumer` reads, in delivery order: a decoded `.frame`, a `.gap`
    /// where media was lost, an `.end` where the publisher stopped its encoder, or `.unknown`.
    public enum Read: Sendable {
        /// A decoded picture; release it promptly, since held frames stall the decoder.
        case frame(DecodedFrame)
        /// Media after `timestamp` was lost; what follows resumes within `duration` and does not continue it.
        case gap(timestamp: Timestamp, duration: TimeInterval)
        /// The publisher stopped its encoder at `end`; what follows comes from a fresh encoder.
        case end(Timestamp)
        /// A kind this version cannot name yet, carrying no media: read past it.
        case unknown

        init(_ read: MoqVideoRead) {
            switch read {
            case .frame(let frame): self = .frame(DecodedFrame(frame))
            case .gap(let timestamp, let duration): self = .gap(timestamp: timestamp, duration: duration)
            case .end(let end): self = .end(end)
            case .unknown: self = .unknown
            }
        }
    }

    /// One decoded picture, owning the decoder's surface until `close()` or release;
    /// `pixels(format:)` converts it to packed CPU pixels.
    public final class DecodedFrame: Sendable {
        let ffi: MoqVideoDecodedFrame

        init(_ ffi: MoqVideoDecodedFrame) {
            self.ffi = ffi
        }

        /// The presentation timestamp.
        public func timestamp() -> Timestamp { ffi.timestamp() }

        /// The decoded width in pixels; `resize` is only a hint.
        public func width() -> UInt32 { ffi.width() }

        /// The decoded height in pixels.
        public func height() -> UInt32 { ffi.height() }

        /// The picture converted to tightly packed CPU pixels in `format`. Throws
        /// `MoqError.Closed` after `close()`.
        public func pixels(format: PixelFormat) throws -> Data { try ffi.pixels(format: format) }

        /// The decoder's platform surface, or `nil` when the frame is in CPU memory. Throws
        /// `MoqError.Closed` after `close()`.
        public func surface() throws -> Surface? { try ffi.surface() }

        /// Release the surface to the decoder's pool here, not when the frame is. Every `surface()`
        /// handle is invalid afterward. Closing again is a no-op.
        public func close() { ffi.close() }
    }

    /// The platform image backing a `DecodedFrame`, when `DecoderOutput` asked for one: a borrowed
    /// `CVPixelBufferRef` address (`.pixelBuffer`), valid until its frame closes or is released, or `.unknown` for a
    /// kind this version cannot name yet.
    public typealias Surface = MoqVideoSurface
    /// One encoded access unit from an `Encoder`.
    public typealias Packet = MoqVideoPacket
    /// Selects the video encoder codec. Build one with `Codec.h264()`, `Codec.h265()`, or `Codec.av1()`.
    public typealias Codec = MoqFFI.MoqVideoCodec
    /// A CPU pixel layout (I420 or RGBA).
    public typealias PixelFormat = MoqFFI.MoqVideoPixelFormat
    /// A catalog video rendition, its ID, and how to decode it.
    public typealias TrackConfig = MoqFFI.MoqVideoTrackConfig

    /// Write side of a raw-video track. Pixels written here are encoded (H.264, H.265,
    /// or AV1) inside the FFI boundary per the `EncoderInput`/`EncoderOutput` given
    /// at construction.
    public final class Producer: Sendable {
        let ffi: MoqVideoProducer

        /// Open a video track on the catalog's broadcast and register its rendition.
        ///
        /// Pass `lower`, the next rendition down a simulcast ladder, to disable this
        /// one while the bandwidth grant cannot fund it; it resumes once the grant
        /// recovers. Needs `bandwidth` and a bitrate above the lower rendition's.
        public init(
            catalog: Media.CatalogProducer,
            input: EncoderInput,
            output: EncoderOutput,
            track: String? = nil,
            bandwidth: Allocator? = nil,
            lower: Producer? = nil
        ) async throws {
            try checkDuration(output.join, "join")
            ffi = try await MoqVideoProducer.open(
                catalog: catalog.ffi,
                options: MoqVideoProducerOptions(
                    input: input, output: output, track: track, bandwidth: bandwidth?.ffi,
                    lower: lower?.ffi))
        }

        private init(_ ffi: MoqVideoProducer) {
            self.ffi = ffi
        }

        /// Open a video track on the track a subscriber's `request` asks for, which names it.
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
            bandwidth: Allocator? = nil,
            lower: Producer? = nil
        ) async throws -> Producer {
            try checkDuration(output.join, "join")
            return Producer(
                try await MoqVideoProducer.requested(
                    catalog: catalog.ffi, request: request.ffi,
                    options: MoqVideoProducerOptions(
                        input: input, output: output, track: nil, bandwidth: bandwidth?.ffi,
                        lower: lower?.ffi)))
        }

        /// A watch-only handle to whether the video track has subscribers.
        public func demand() throws -> TrackDemand {
            TrackDemand(try ffi.demand())
        }

        /// Encode and publish one raw frame.
        ///
        /// A hardware encoder pipelines, so a call that puts nothing on the wire is
        /// normal rather than an error. One call runs at a time: a call made while another
        /// is in flight throws `Busy`, so a capture callback that outruns the encoder drops
        /// the frame rather than queueing it.
        public func write(_ frame: Frame) async throws {
            try await ffi.write(frame: frame)
        }

        /// Start a new group at the next written frame.
        ///
        /// Optional: the encoder starts groups on its own per `output.join`, so a
        /// subscriber can always join without this. Reach for it only to place the
        /// boundaries yourself, aligning groups with something the encoder can't
        /// see such as a scene change. Throws if the selected encoder cannot force
        /// a keyframe; nothing is queued then and groups keep their interval.
        public func cut() async throws {
            try await ffi.cut()
        }

        /// Retune the live encoder, in bits per second.
        ///
        /// Cheap enough to drive from a congestion controller: no keyframe is
        /// forced. Throws if this backend cannot retune while running. That is not
        /// fatal: the encoder keeps its current rate.
        public func setBitrate(_ bitrate: UInt64) async throws {
            try await ffi.setBitrate(bitrate: bitrate)
        }

        /// This encoder's bandwidth reservation, if published against a session allocator.
        public func reservation() -> Reservation? {
            ffi.reservation().map(Reservation.init)
        }

        /// Flush any frames the codec is holding and finalize the track.
        public func finish() async throws {
            try await ffi.finish()
        }

        /// Release the track without finishing it, as releasing the last reference does. A call in
        /// flight throws `Closed`, as later calls do; closing again is a no-op.
        public func close() { ffi.close() }
    }

    /// Read side of a video track decoded inside the bindings. Iterating yields
    /// frames that own their decoded picture, and the gaps and encoder ends between
    /// them; call `pixels(format:)` for tightly packed CPU pixels. Release frames
    /// promptly: held frames hold decoder buffers.
    public final class Consumer: AsyncSequence, Sendable {
        /// The frame, gap, or end emitted by this sequence.
        public typealias Element = Read

        let ffi: MoqVideoConsumer

        init(_ ffi: MoqVideoConsumer) {
            self.ffi = ffi
        }

        /// Subscribe to a catalog video rendition and decode it, following its broadcast and track.
        public static func subscribe(broadcast: BroadcastConsumer, config: TrackConfig) async throws -> Consumer {
            try checkDelay(config.output.delay)
            return Consumer(try await MoqVideoConsumer.subscribe(broadcast: broadcast.ffi, config: config))
        }

        /// The next frame, gap, or end, or `nil` once the track ends or is closed.
        public func next() async throws -> Read? {
            try await ffi.next().map(Read.init)
        }

        /// Cancel all current and future reads.
        public func cancel() {
            ffi.cancel()
        }

        /// Create an iterator that cancels native reads when iteration ends.
        public func makeAsyncIterator() -> AsyncThrowingStream<Read, Swift.Error>.Iterator {

            moqStream(cancel: { [ffi] in ffi.cancel() }) { [ffi] in
                try await ffi.next().map(Read.init)
            }.makeAsyncIterator()
        }
    }

    /// Encodes raw pictures without publishing them. One call runs at a time: a call made
    /// while another is in flight throws `Busy`.
    public final class Encoder: Sendable {
        let ffi: MoqVideoEncoder

        /// Open a codec-only encoder.
        public init(input: EncoderInput, output: EncoderOutput) async throws {
            try checkDuration(output.join, "join")
            ffi = try await MoqVideoEncoder.open(input: input, output: output)
        }

        /// Submit one picture, whose access units `receive` returns.
        public func encode(_ frame: Frame) async throws { try await ffi.encode(frame: frame) }

        /// Pop the oldest ready access unit, or nil while the codec holds the rest; call until nil.
        public func receive() throws -> Packet? { try ffi.receive() }

        /// Force the next encoded picture to start a new group.
        public func cut() async throws { try await ffi.cut() }

        /// Retune the live encoder in bits per second.
        public func setBitrate(_ bitrate: UInt64) async throws { try await ffi.setBitrate(bitrate: bitrate) }

        /// Mark the end of input, so `receive` returns every access unit the codec still holds, without closing the encoder.
        public func flush() async throws { try await ffi.flush() }

        /// Release the codec, dropping any access unit not yet received. A call in flight finishes
        /// first. Later calls throw `Closed`; closing again is a no-op.
        public func close() { ffi.close() }
    }
}
