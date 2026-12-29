import Foundation
import MoqFFI

/// Read side of a broadcast: subscribe to its catalog and tracks.
public final class BroadcastConsumer: Sendable {
    let ffi: MoqBroadcastConsumer

    init(_ ffi: MoqBroadcastConsumer) {
        self.ffi = ffi
    }

    /// Wait until the broadcast ends: its publisher closed it, or every producer left.
    public func closed() async throws {
        try await ffi.closed()
    }

    /// Subscribe to a track by name, delivering raw frame payloads with no codec
    /// or container parsing. `subscription` tunes delivery priority, group range, and
    /// staleness; omit for defaults.
    public func subscribeTrack(name: String, subscription: Subscription? = nil) async throws -> TrackConsumer {
        try checkSubscription(subscription)
        return TrackConsumer(try await ffi.subscribeTrack(name: name, subscription: subscription))
    }

    /// Subscribe to a track and read groups in start order.
    public func subscribeTrackOrdered(name: String, subscription: Subscription? = nil) async throws
        -> OrderedTrackConsumer
    {
        try checkSubscription(subscription)
        return OrderedTrackConsumer(try await ffi.subscribeTrackOrdered(name: name, subscription: subscription))
    }

    /// Subscribe to a track's metadata by name: its groups and each frame's header, without
    /// the payload. A subscription of its own beside any `subscribeTrack` of the same track; to
    /// read the payload after all, subscribe to the track from the group reached.
    /// `subscription` works as in `subscribeTrack`.
    public func subscribeMeta(name: String, subscription: Subscription? = nil) async throws -> MetaConsumer {
        try checkSubscription(subscription)
        return MetaConsumer(try await ffi.subscribeMeta(name: name, subscription: subscription))
    }

    /// Fetch one complete group by track name and group start without holding
    /// a live subscription. The group may still be receiving frames.
    public func fetchGroup(
        name: String,
        start: UInt64,
        options: FetchGroupOptions? = nil
    ) async throws -> GroupConsumer {
        GroupConsumer(try await ffi.fetchGroup(name: name, start: start, options: options))
    }

    /// Resolve a catalog rendition to the broadcast serving its track.
    ///
    /// The rendition's `broadcast` reference, `nil` or empty, names this broadcast; anything else
    /// names a sibling relative to it (e.g. `./source`). Call it on a rendition that carries a
    /// reference before `subscribeTrack` or `fetchGroup`, which take a
    /// track name rather than a rendition: the rendition's `track`, or its ID when `nil`. The
    /// rendition-based `Media.TrackConsumer.subscribe`, `Media.GroupConsumer.fetch`,
    /// `Audio.Consumer.subscribe`, and `Video.Consumer.subscribe` resolve it themselves.
    ///
    /// Throws if this broadcast came from a local producer rather than an origin, since a
    /// standalone broadcast has no sibling to name.
    public func resolve(_ rendition: Media.Rendition) async throws -> BroadcastConsumer {
        try checkRendition(rendition)
        return BroadcastConsumer(try await ffi.resolve(rendition: rendition))
    }

}

/// Write side of a broadcast: open tracks and publish frames. Its `Route`,
/// if any, announces it.
///
/// Constructing one directly creates a standalone broadcast for local pub/sub.
/// To publish at a path, use `OriginProducer.route(path:)` instead.
public final class BroadcastProducer: Sendable {
    let ffi: MoqBroadcastProducer

    /// Create a standalone broadcast for local pub/sub. To publish at a path,
    /// use `OriginProducer.route(path:)`.
    public init() throws {
        ffi = try MoqBroadcastProducer()
    }

    init(_ ffi: MoqBroadcastProducer) {
        self.ffi = ffi
    }

    /// A read handle for this broadcast's tracks.
    public func consume() throws -> BroadcastConsumer {
        BroadcastConsumer(try ffi.consume())
    }

    /// Accept subscriptions to tracks that are not published yet. Hold and iterate
    /// the returned `BroadcastRequests` while such requests should be served.
    public func requests() throws -> BroadcastRequests {
        BroadcastRequests(try ffi.requests())
    }

    /// Open a track for arbitrary byte payloads, with no codec or container.
    /// `info` sets track properties (priority, cache, timescale); omit for defaults.
    public func publishTrack(name: String, info: TrackInfo? = nil) throws -> TrackProducer {
        try checkTrackInfo(info)
        return TrackProducer(try ffi.publishTrack(name: name, info: info))
    }

    /// End the broadcast for good: retract it and serve no new tracks.
    ///
    /// Tracks still open on it end with `Unroutable` (`Internal` to a moq-transport reader),
    /// and their later calls throw `MoqError.Closed`; finish a track first to end it cleanly.
    /// Closing again is a no-op.
    public func close() throws {
        try ffi.close()
    }
}
