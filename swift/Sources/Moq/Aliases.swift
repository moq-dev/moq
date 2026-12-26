import MoqFFI

// Plain data types (records + enums) and small objects (e.g. `Audio.Codec`)
// are re-exported under de-prefixed names.
// These carry no behavior, so a typealias keeps them in lockstep with the
// `moq-ffi` crate automatically. The stateful handle types are fully wrapped
// instead (see Client.swift, Broadcast.swift, etc.), so MoqFFI's `Moq`-prefixed
// classes never appear in the public API.

/// An exact media timestamp: `value` units at `scale` units per second, or on a scale-less track
/// `Timestamp.unscaled(key)`, whose `value` is the group key (a datagram's key) and `scale` nil.
public typealias Timestamp = MoqFFI.MoqTimestamp
/// A payload plus the presentation timestamp it should play at. The unit of
/// every raw write and raw read.
public typealias Frame = MoqFFI.MoqFrame
/// A frame's header without its payload, as a metadata subscription reads it: the declared
/// payload `size` in bytes (0 for an empty frame) and its timestamp.
public typealias FrameHeader = MoqFFI.MoqFrameHeader
/// A datagram payload keyed by its timestamp.
public typealias Datagram = MoqFFI.MoqDatagram
/// Names one continuous stream at a path: `Identity.parse(text:)` names one, only a session mints
/// one, and `==` also compares `isMinted()`, so pin a reported stream with the identity, not its text.
public typealias Identity = MoqFFI.MoqIdentity

/// A continuous stream and its publisher epoch.
public typealias StableIdentity = MoqFFI.MoqStableIdentity
/// The read-only facts on a received route: the `Identity` of the stream it serves, its static
/// production and link cost, lower wins, and whether a usable path reaches it.
public typealias RouteInfo = MoqFFI.MoqRouteInfo
/// A route over a prefix: the origin-relative `prefix` and the `route` serving it.
/// Resolve a path with `OriginConsumer.request`.
public typealias Announce = MoqFFI.MoqAnnounce
/// What an `AnnounceConsumer` yields, each carrying an `Announce`: `.present` once a route
/// covers the path, and `.absent` once none does, whether its origin withdrew it or this side
/// let go of it. Another publisher identity taking a path over keeps it present: hold a
/// `Following` to see the broadcast change. `.unknown` is an event this version cannot name yet.
public typealias AnnounceEvent = MoqFFI.MoqAnnounceEvent
/// Per-subscription delivery preferences: delay, and the ranges of the track to deliver, each
/// with its own priority and group ordering.
public typealias Subscription = MoqFFI.MoqSubscription
/// How far behind the live edge a subscriber or decoder plays: `min` is the target latency, and once
/// stated, zero included, a range with no start is a live join that far behind the live edge; `nil`
/// leaves it unstated, so such a range reaches back as far as `max` allows (a decoder starts it as
/// zero). `max`, `nil` for no subscriber limit, is how far a non-latest group may fall behind before
/// a read stops waiting for it, and how far newer media may run past a missing group before a decoder
/// gives it up. One already here is still returned, though a decoder passes over it too.
/// A `min` past `max` starts a live join no further back than the group covering the point `max`
/// behind the live edge.
public typealias Delay = MoqFFI.MoqDelay
/// Options for fetching one complete group by start.
public typealias FetchGroupOptions = MoqFFI.MoqFetchGroupOptions
/// Publisher-side track properties: priority, max age, refresh, timescale,
/// and compression.
public typealias TrackInfo = MoqFFI.MoqTrackInfo
/// When a subscriber asks a track's publisher for a new group, which `TrackDemand.refresh()`
/// reports: a join once the newest group outweighs `ratio` times its first frame (any join
/// when `nil`), waiting out `interval` (`nil` for no wait), which caps how often the publisher
/// makes groups however many subscribers ask. A bare `TrackRefresh()` asks for nothing.
public typealias TrackRefresh = MoqFFI.MoqTrackRefresh
/// How a track's frames are compressed on the wire: `Compression.deflate()`, or `nil` in `TrackInfo`
/// for none. Compare a received one with `==` or by `name()`.
public typealias Compression = MoqFFI.MoqCompression

/// A snapshot of connection statistics (RTT, bandwidth estimates, byte/packet
/// counters). Fields are `nil` when the transport backend doesn't report them.
public typealias ConnectionStats = MoqFFI.MoqConnectionStats

/// Retry pacing for the automatic reconnect; see `Client(backoff:)`. A `nil`
/// field keeps its default, zero means zero (retry at once, or give up at the
/// first failure), and `maxUnlimited` lifts the ceiling. It paces redials of an
/// established session, and of a first connect the relay closed with
/// `TOO_MANY_REQUESTS`: any other first connect throws its error rather than
/// retrying.
public typealias Backoff = MoqFFI.MoqBackoff

/// Certificate trust and the mTLS identity for a `Client`.
public typealias ClientTls = MoqFFI.MoqClientTls

/// The served TLS identity for a `Server`: PEM files or generated hostnames.
public typealias ServerTls = MoqFFI.MoqServerTls

/// QUIC transport tuning, such as the peer's inbound stream cap.
public typealias QuicConfig = MoqFFI.MoqQuicConfig

/// The idle timeout each transport uses while `QuicConfig.idleTimeout` is nil.
public typealias IdleTimeouts = MoqFFI.MoqIdleTimeouts

/// The congestion control algorithm for a QUIC connection. Build one with `CongestionControl.kbr()`,
/// `.bbr()`, `.cubic()`, or `.unlimited()`; a new algorithm joins as a new constructor named after it.
public typealias CongestionControl = MoqFFI.MoqCongestionControl

/// The WebSocket fallback raced against QUIC: whether it runs and QUIC's head start.
public typealias WebSocketConfig = MoqFFI.MoqWebSocketConfig

/// Where a connection is in its lifecycle, carrying that phase's failure or version, or
/// `.unknown` for a phase this version cannot name yet.
public typealias ConnectionPhase = MoqFFI.MoqConnectionPhase

/// One coherent connection lifecycle snapshot.
public typealias ConnectionState = MoqFFI.MoqConnectionState

/// The network transport carrying an incoming session, or `.unknown` for one this version cannot
/// name yet.
public typealias Transport = MoqFFI.MoqTransport

/// The error thrown by every throwing call in this package. Already conforms to
/// `Swift.Error` and `LocalizedError`; see `Errors.swift` for conveniences.
public typealias MoqError = MoqFFI.MoqError

/// Whether a protocol code is from the session or stream registry.
public typealias ErrorScope = MoqFFI.MoqErrorScope

/// A recognized protocol kind, or `app` / `unknown` when the code is not named.
public typealias ProtocolKind = MoqFFI.MoqProtocolKind

/// A protocol failure: scope, verbatim wire code, kind, and a diagnostic message.
public typealias ProtocolError = MoqFFI.MoqProtocolError

/// What to do after a request failed: ask the same source again, find another route, or give up.
public typealias Retry = MoqFFI.MoqRetry

/// A location within a track: a group start and a frame index in it.
public typealias Position = MoqFFI.MoqPosition

// Nested rather than top-level: a module-level `Range` would shadow `Swift.Range`
// in every file that imports Moq.
extension Subscription {
    /// A span of a track to deliver: from the group containing `start` through the group
    /// containing `end`, each a `Timestamp.unscaled` time in the track's timescale (a scaled one
    /// is refused). Every end includes its whole group. A `nil` `start` is no start, which the
    /// subscription's `delay` places: a stated `min` is a live join that far behind the live edge
    /// (zero is the latest group), and an unstated one reaches back as far as `max` allows. A
    /// `nil` `end` keeps following the live edge. `priority` is how urgently its groups go out,
    /// higher first, and `order` which of them comes first, `nil` for newest first. Before
    /// moq-lite-07 the publisher sends every range at the highest priority any asks, newest first.
    public typealias Range = MoqFFI.MoqRange
    /// Which of a range's groups comes first, as the publisher sends them and `recvGroup` returns
    /// those held: `.ascending` or `.descending`. Before moq-lite-07 the publisher sends newest
    /// first whatever this asks.
    public typealias Order = MoqFFI.MoqOrder

    /// moq-net's defaults, whose `delay` (no `min`, a zero `max`) starts at the newest group and
    /// never waits for an older one. A `nil` subscription means the same; copy this one to
    /// change a field. A `Subscription(...)` must name `delay`.
    public static var `default`: Subscription { moqSubscriptionDefaults() }
}

/// Publisher priority and optional timestamp scale fixed for a datagram track.
public typealias DatagramInfo = MoqFFI.MoqDatagramInfo
