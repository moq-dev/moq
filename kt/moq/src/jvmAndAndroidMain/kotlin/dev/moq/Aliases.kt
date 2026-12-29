package dev.moq

// Re-export the UniFFI types under `dev.moq` so consumers import `dev.moq.*`
// only, never `uniffi.moq.*`. The generated bindings prefix everything with
// `Moq`; dropping that prefix is the kind of per-language convention a generic
// moq-ffi can't apply itself. Most entries are typealiases. The client wrapper
// below keeps the frozen Kotlin configuration API source-compatible.

// Session + connection handles. `Server` is not aliased: `dev.moq.Server` is the
// listen facade (see Server.kt), which exposes the raw handle as `server`.
/** A MoQ client built from a [ClientConfig]: connect it to a relay. */
class Client : AutoCloseable {
    private val inner: uniffi.moq.MoqClient

    constructor(config: ClientConfig) {
        inner = uniffi.moq.MoqClient(config.ffi())
    }

    // Keep settings-UI callers that obtain the generated defaults source-compatible.
    constructor(config: uniffi.moq.MoqClientConfig) {
        inner = uniffi.moq.MoqClient(config)
    }

    suspend fun connect(url: String): Session = inner.connect(url)

    fun cancel() = inner.cancel()

    override fun close() = inner.close()
}

/**
 * Client configuration: bind address, versions, tokens, TLS, QUIC, WebSocket, reconnect pacing, and
 * origins. The frozen Kotlin wrapper keeps its `once` and `backoff` settings and maps them onto the
 * generated reconnect mode when it constructs the native client.
 */
data class ClientConfig(
    var bind: String? = null,
    var versions: List<String> = emptyList(),
    var tokens: List<String> = emptyList(),
    var timeout: java.time.Duration? = null,
    var timeoutUnlimited: Boolean = false,
    var race: java.time.Duration? = null,
    var resolutionDelay: java.time.Duration? = null,
    var tls: ClientTls = ClientTls(uniffi.moq.MoqClientTrust.System),
    var quic: QuicConfig = QuicConfig(),
    var websocket: WebSocketConfig = uniffi.moq.MoqWebSocketConfig.Enabled(),
    var once: Boolean = false,
    var backoff: Backoff = Backoff(),
    var implementation: String? = null,
    var publish: OriginProducer? = null,
    var consume: OriginProducer? = null,
) {
    internal fun ffi(): uniffi.moq.MoqClientConfig =
        uniffi.moq.MoqClientConfig(
            bind = bind,
            versions = versions,
            tokens = tokens,
            timeout = timeoutBound(timeout, timeoutUnlimited),
            race = race,
            resolutionDelay = resolutionDelay,
            tls = tls,
            quic = quic.ffi(),
            websocket = websocket,
            mode =
                if (once) {
                    uniffi.moq.MoqReconnectMode.Once
                } else {
                    uniffi.moq.MoqReconnectMode.Redial(
                        backoff = backoff.ffi(),
                        goaway =
                            uniffi.moq.MoqHandover(
                                redirect = uniffi.moq.MoqRedirect.SAME_HOST,
                                handover = null,
                            ),
                        restart = uniffi.moq.MoqRestart.REDIAL,
                    )
                },
            healthy = null,
            implementation = implementation,
            origins = sessionOrigins(publish, consume),
        )
}

// The frozen API keeps the old pair. When both are supplied, unlimited wins as it did
// for the compatibility wrappers after lowering to the enum.
private fun timeoutBound(value: java.time.Duration?, unlimited: Boolean): uniffi.moq.MoqBound =
    when {
        unlimited -> uniffi.moq.MoqBound.Unlimited
        value != null -> uniffi.moq.MoqBound.Duration(value)
        else -> uniffi.moq.MoqBound.Default
    }

private fun sessionOrigins(
    publish: OriginProducer?,
    consume: OriginProducer?,
): uniffi.moq.MoqSessionOrigins =
    if (publish != null && consume != null && publish === consume) {
        uniffi.moq.MoqSessionOrigins.Shared(publish)
    } else {
        uniffi.moq.MoqSessionOrigins.Separate(publish, consume)
    }

/** The credentials a [Client] presents, replaceable while it runs. */
typealias Tokens = uniffi.moq.MoqTokens

/** Follows a token across revocations and reconnects without presenting it. */
typealias TokenWatch = uniffi.moq.MoqTokenWatch

/** The latest verdict and this token's own grant on the live session. */
typealias TokenStatus = uniffi.moq.MoqTokenStatus

/** The peer's latest answer for one token. */
typealias TokenVerdict = uniffi.moq.MoqTokenVerdict

/** The token has no answer yet. */
typealias TokenVerdictPending = uniffi.moq.MoqTokenVerdict.Pending

/** The peer accepted the token. */
typealias TokenVerdictGranted = uniffi.moq.MoqTokenVerdict.Granted

/** The token was refused, revoked or ended with an error. */
typealias TokenVerdictRefused = uniffi.moq.MoqTokenVerdict.Refused

/** A verdict this version cannot name. */
typealias TokenVerdictUnknown = uniffi.moq.MoqTokenVerdict.Unknown

/**
 * A request token a session presents, which a [Route] or [Claim] names with `setAuth`. Suspend on
 * `answered()` for the peer's verdict; `cancel()` withdraws it unless a route or claim still names
 * it.
 */
typealias Credential = uniffi.moq.MoqCredential

/** Certificate trust policy. */
typealias ClientTrust = uniffi.moq.MoqClientTrust

typealias ClientTrustSystem = uniffi.moq.MoqClientTrust.System

typealias ClientTrustRoots = uniffi.moq.MoqClientTrust.Roots

typealias ClientTrustFingerprints = uniffi.moq.MoqClientTrust.Fingerprints

typealias ClientTrustInsecure = uniffi.moq.MoqClientTrust.Insecure

/** A paired PEM certificate and private key. */
typealias TlsKeyPair = uniffi.moq.MoqTlsKeyPair

/** Certificate trust and the mTLS identity for a [ClientConfig]. */
typealias ClientTls = uniffi.moq.MoqClientTls

/** Server configuration: bind address, versions, TLS identity, QUIC, and origins. */
data class ServerConfig(
    var bind: String? = null,
    var versions: List<String> = emptyList(),
    var tls: ServerTls,
    var quic: QuicConfig = QuicConfig(),
    var implementation: String? = null,
    var publish: OriginProducer? = null,
    var consume: OriginProducer? = null,
) {
    internal fun ffi(): uniffi.moq.MoqServerConfig =
        uniffi.moq.MoqServerConfig(
            bind = bind,
            versions = versions,
            tls = tls,
            quic = quic.ffi(),
            implementation = implementation,
            origins = sessionOrigins(publish, consume),
        )
}

/** The served TLS identity for a [ServerConfig]: PEM files or generated hostnames. */
typealias ServerTls = uniffi.moq.MoqServerTls

typealias ServerTlsFiles = uniffi.moq.MoqServerTls.Files

typealias ServerTlsGenerate = uniffi.moq.MoqServerTls.Generate

/** QUIC transport tuning, such as the peer's inbound stream cap. */
data class QuicConfig(
    var maxStreams: ULong? = null,
    var idleTimeout: java.time.Duration? = null,
    var idleTimeoutUnlimited: Boolean = false,
    var pingInterval: java.time.Duration? = null,
    var gso: Boolean? = null,
    var mtuDiscovery: Boolean? = null,
    var congestionControl: CongestionControl? = null,
    var qlog: String? = null,
    var keylog: Boolean? = null,
) {
    internal fun ffi(): uniffi.moq.MoqQuicConfig =
        uniffi.moq.MoqQuicConfig(
            maxStreams = maxStreams,
            idleTimeout = timeoutBound(idleTimeout, idleTimeoutUnlimited),
            pingInterval = pingInterval,
            gso = gso,
            mtuDiscovery = mtuDiscovery,
            congestionControl = congestionControl,
            qlog = qlog,
            keylog = keylog,
        )
}

/** The idle timeout each transport uses while [QuicConfig.idleTimeout] is null. */
typealias IdleTimeouts = uniffi.moq.MoqIdleTimeouts

/**
 * The congestion control algorithm for a QUIC connection. Build one with `CongestionControl.kbr()`,
 * `bbr()`, `cubic()`, or `unlimited()`; a new algorithm joins as a new constructor named after it.
 */
typealias CongestionControl = uniffi.moq.MoqCongestionControl

/** The WebSocket fallback raced against QUIC: whether it runs and QUIC's head start. */
typealias WebSocketConfig = uniffi.moq.MoqWebSocketConfig

typealias WebSocketConfigEnabled = uniffi.moq.MoqWebSocketConfig.Enabled

typealias WebSocketConfigDisabled = uniffi.moq.MoqWebSocketConfig.Disabled

/**
 * A pub/sub session with publish and consume origins. Its `transport()` reports the negotiated
 * [Transport], or null while disconnected or after the session closes.
 */
typealias Session = uniffi.moq.MoqSession

/** An incoming session awaiting a decision: accept it to handshake, or reject it. */
typealias Request = uniffi.moq.MoqRequest

/** Compatibility overload lowers the former optional origin pair to SessionOrigins. */
suspend fun uniffi.moq.MoqRequest.accept(
    publish: OriginProducer? = null,
    consume: OriginProducer? = null,
): uniffi.moq.MoqSession = accept(sessionOrigins(publish, consume))

/** The network transport carrying a session. */
typealias Transport = uniffi.moq.MoqTransport

// Origin (broadcast discovery / announcement).
/** The publish side of an origin: create routes and claims so subscribers can discover them. */
typealias OriginProducer = uniffi.moq.MoqOriginProducer

/**
 * An exact route on an origin, owning one broadcast (`broadcast()` to fill it). `announce`,
 * `withdraw`, `setCost`, and `setAuth` advertise it. It stays announced while any handle publishing
 * on its broadcast is open: the route, the broadcast, its catalog, or any track producer or request
 * handler. `close()` (or `use { }`) only releases this handle, so call `cancel()` to retract the
 * route at once, or the broadcast's `end()` to end both.
 */
typealias Route = uniffi.moq.MoqRoute

/**
 * A prefix route on an origin, from `OriginProducer.claim`: a claim that every path beneath a
 * prefix can be served, yielding each request (`requested()`). `announce`, `withdraw`, `setCost`,
 * and `setAuth` advertise it. Closing or cancelling it retracts it and rejects the requests still
 * waiting.
 */
typealias Claim = uniffi.moq.MoqClaim

/** Config for creating an origin, such as its total cache budget. */
typealias OriginConfig = uniffi.moq.MoqOriginConfig

/** The subscribe side of an origin: discover and request published broadcasts. */
typealias OriginConsumer = uniffi.moq.MoqOriginConsumer

/** A requested broadcast not yet answered: serve it, route it, or reject it. */
typealias BroadcastRequest = uniffi.moq.MoqBroadcastRequest

/** A stream of announce events under a prefix. */
typealias AnnounceConsumer = uniffi.moq.MoqAnnounceConsumer

/**
 * The prefix to list, with every path beneath it, and the hidden-path opt-in for announcement
 * discovery.
 */
typealias AnnounceConfig = uniffi.moq.MoqAnnounceConfig

/** Follows a specific broadcast path across the publisher identities that serve it. */
typealias Following = uniffi.moq.MoqFollowing

/** A route over a prefix: its origin-relative path and route metadata. */
typealias Announce = uniffi.moq.MoqAnnounce

/**
 * What an [AnnounceConsumer] yields: [AnnounceEventPresent], [AnnounceEventAbsent], or
 * [AnnounceEventUnknown].
 *
 * Another publisher identity taking a path over keeps it present: hold a [Following] to see the
 * broadcast change.
 */
typealias AnnounceEvent = uniffi.moq.MoqAnnounceEvent

// Kotlin cannot reach a sealed class's subtypes through its typealias, so each
// variant gets its own.
/** A route now covers the path, which was absent; it may arrive unavailable. */
typealias AnnounceEventPresent = uniffi.moq.MoqAnnounceEvent.Present

/**
 * No route covers the path any more, whether its origin withdrew it or this side let go of it;
 * carries its last route.
 */
typealias AnnounceEventAbsent = uniffi.moq.MoqAnnounceEvent.Absent

/** A kind of event this version cannot name yet; skip it. */
typealias AnnounceEventUnknown = uniffi.moq.MoqAnnounceEvent.Unknown

// Broadcast / track / group producers and consumers.
/** The write side of a broadcast: publish tracks into it. */
typealias BroadcastProducer = uniffi.moq.MoqBroadcastProducer

/** The read side of a broadcast: subscribe to its catalog and tracks. */
typealias BroadcastConsumer = uniffi.moq.MoqBroadcastConsumer

/** Receives tracks requested from a dynamically served broadcast. */
typealias BroadcastRequests = uniffi.moq.MoqBroadcastRequests

/** The write side of a raw track: append groups of frames. */
typealias TrackProducer = uniffi.moq.MoqTrackProducer

/** A subscriber-requested track not yet accepted: accept it for a [TrackProducer] or reject it. */
typealias TrackRequest = uniffi.moq.MoqTrackRequest

/** A stream of the fills readers of one track need: runs of groups the cache lacks. */
typealias TrackRequests = uniffi.moq.MoqTrackRequests

/**
 * A watch-only handle to whether a published track has subscribers; holding it keeps nothing open.
 */
typealias TrackDemand = uniffi.moq.MoqTrackDemand

/** The read side of a raw track: yields groups in arrival order. */
typealias TrackConsumer = uniffi.moq.MoqTrackConsumer

/** The read side of a raw track: yields groups and frames in start order. */
typealias OrderedTrackConsumer = uniffi.moq.MoqOrderedTrackConsumer

/** A run of groups readers miss: accept each group you have and drop the rest. */
typealias Fill = uniffi.moq.MoqFill

/** The write side of a single group: append frames to it. */
typealias GroupProducer = uniffi.moq.MoqGroupProducer

/** The read side of a single group: yields timestamped raw frames. */
typealias GroupConsumer = uniffi.moq.MoqGroupConsumer

/**
 * The read side of a metadata subscription: yields a track's groups in arrival order, each frame as
 * its header alone.
 */
typealias MetaConsumer = uniffi.moq.MoqMetaConsumer

/** One group of a metadata subscription: yields its frames' headers, without their payloads. */
typealias MetaGroup = uniffi.moq.MoqMetaGroup

// Data types.
/** A datagram payload keyed by its timestamp, a bare [unscaled] key on a scale-less track. */
typealias Datagram = uniffi.moq.MoqDatagram

/**
 * A payload plus the timestamp it should be presented at, or its group's [unscaled] key on a
 * scale-less track.
 */
typealias Frame = uniffi.moq.MoqFrame

/**
 * A frame's header without its payload, as a metadata subscription reads it: the declared payload
 * `size` in bytes (0 for an empty frame) and its timestamp.
 */
typealias FrameHeader = uniffi.moq.MoqFrameHeader

/**
 * An exact timestamp: `value` units at `scale` units per second, or on a scale-less track a null
 * `scale` and the group key (a datagram's key) as `value`; see [unscaled].
 */
typealias Timestamp = uniffi.moq.MoqTimestamp

/**
 * Names one continuous stream at a path: `Identity.parse` names one, only a session mints one, and
 * equality also compares `isMinted()`, so pin a reported stream with the identity, not its text.
 */
typealias Identity = uniffi.moq.MoqIdentity

/** A continuous stream and its publisher epoch. */
typealias StableIdentity = uniffi.moq.MoqStableIdentity

/**
 * How a [Route] advertises itself: `hidden` until `announce`, its static production cost (lower
 * wins), and an optional [StableIdentity] (null mints a fresh identity for the route).
 */
typealias RouteOptions = uniffi.moq.MoqRouteOptions

/**
 * The read-only facts on a received route: the [Identity] of the stream it serves, static
 * production and link cost (lower wins), and whether a usable path reaches it.
 */
typealias RouteInfo = uniffi.moq.MoqRouteInfo

/**
 * Tunes how a track subscription is delivered: delay, and ranges, each with its own priority and
 * group ordering.
 */
typealias Subscription = uniffi.moq.MoqSubscription

/**
 * How far behind the live edge a subscriber or decoder plays: `min` is the target latency, and once
 * stated, zero included, a [Range] with no start is a live join that far behind the live edge; null
 * leaves it unstated, so such a range reaches back as far as `max` allows (a decoder starts it as
 * zero). `max`, null for no subscriber limit, is how far a non-latest group may fall behind before
 * a read stops waiting for it, and how far newer media may run past a missing group before a
 * decoder gives it up. One already here is still returned, though a decoder passes over it too. A
 * `min` past `max` starts a live join no further back than the group covering the point `max`
 * behind the live edge.
 */
typealias Delay = uniffi.moq.MoqDelay

/**
 * moq-net's defaults, whose `delay` (no `min`, a zero `max`) starts at the newest group and never
 * waits for an older one. A null subscription means the same; `copy` this one to change a field. A
 * `Subscription(...)` must name `delay`.
 */
fun uniffi.moq.MoqSubscription.Companion.default(): Subscription =
    uniffi.moq.moqSubscriptionDefaults()

/**
 * A span of a track to deliver: from the group containing `start` through the group containing
 * `end`, each an [unscaled] time in the track's timescale (a scaled one is refused). Every end
 * includes its whole group. A null `start` is no start, which the subscription's [Delay] places: a
 * stated `min` is a live join that far behind the live edge (zero is the latest group), and an
 * unstated one reaches back as far as `max` allows. A null `end` keeps following the live edge.
 * `priority` is how urgently its groups go out, higher first, and `order` which of them comes
 * first, null for newest first. Before moq-lite-07 the publisher sends every range at the highest
 * priority any asks, newest first.
 */
typealias Range = uniffi.moq.MoqRange

/**
 * Which of a range's groups comes first, as the publisher sends them and `recvGroup` returns those
 * held: `ASCENDING` or `DESCENDING`. Before moq-lite-07 the publisher sends newest first whatever
 * this asks.
 */
typealias Order = uniffi.moq.MoqOrder

/** A location within a track: a group start and a frame index in it. */
typealias Position = uniffi.moq.MoqPosition

/** Options for fetching one past group by start. */
typealias FetchGroupOptions = uniffi.moq.MoqFetchGroupOptions

/** Delivery settings for a raw track: priority, max age, refresh, timescale, and compression. */
typealias TrackInfo = uniffi.moq.MoqTrackInfo

/**
 * When a subscriber asks a track's publisher for a new group, which [TrackDemand.refresh] reports:
 * a join once the newest group outweighs `ratio` times its first frame (any join when `null`),
 * waiting out `interval` (`null` for no wait), which caps how often the publisher makes groups
 * however many subscribers ask. A bare `TrackRefresh()` asks for nothing.
 */
typealias TrackRefresh = uniffi.moq.MoqTrackRefresh

/**
 * How a track's frames are compressed on the wire: `Compression.deflate()`, or `null` in
 * [TrackInfo] for none. Compare a received one with `==` or by `name()`.
 */
typealias Compression = uniffi.moq.MoqCompression

/** Divides one connection's send estimate among the tracks sharing it. */
typealias Allocator = uniffi.moq.MoqAllocator

/** An owned bandwidth estimate; release it to stop receive PROBE demand. */
typealias BandwidthConsumer = uniffi.moq.MoqBandwidthConsumer

/**
 * One track's standing claim on an [Allocator]; `cancel()` lets go of it while the handle lives.
 */
typealias Reservation = uniffi.moq.MoqReservation

/** Divides one connection's receive estimate among the broadcasts watched over it. */
typealias Viewers = uniffi.moq.MoqViewers

/**
 * One watched broadcast's standing claim on [Viewers]; holding it requests PROBE, and `close()` or
 * `cancel()` releases the claim.
 */
typealias Viewer = uniffi.moq.MoqViewer

/** Turns a [Reservation]'s grant into a sender's [RateTarget]; call `update` on every frame. */
typealias RateControl = uniffi.moq.MoqRateControl

/** How a [RateControl] maps a grant onto a bitrate, and the lower rendition that disables it. */
typealias RatePolicy = uniffi.moq.MoqRatePolicy

/** What a sender following a [RateControl] should be doing: an enabled bitrate, or disabled. */
typealias RateTarget = uniffi.moq.MoqRateTarget

/** A snapshot of transport connection statistics. */
typealias ConnectionStats = uniffi.moq.MoqConnectionStats

/** Follows the grant a session's peer gave it; cancel it to release a pending wait. */
typealias GrantConsumer = uniffi.moq.MoqGrantConsumer

/** What the peer lets this side do: publish and subscribe patterns, and an expiry. */
typealias Grant = uniffi.moq.MoqGrant

/** Where a connection is in its lifecycle, carrying that phase's failure or version. */
typealias ConnectionPhase = uniffi.moq.MoqConnectionPhase

// Kotlin cannot reach a sealed class's subtypes through its typealias, so each
// variant gets its own.
/** No session has connected yet; carries the latest failed dial. */
typealias ConnectionPhaseConnecting = uniffi.moq.MoqConnectionPhase.Connecting

/** A session is serving; carries its negotiated version. */
typealias ConnectionPhaseConnected = uniffi.moq.MoqConnectionPhase.Connected

/** No session is serving while the connection redials; carries why. */
typealias ConnectionPhaseDisconnected = uniffi.moq.MoqConnectionPhase.Disconnected

/**
 * The old session serves while its replacement dials; carries its version and the replacement's
 * failure.
 */
typealias ConnectionPhaseMigrating = uniffi.moq.MoqConnectionPhase.Migrating

/** The connection has stopped for good; carries the terminal error, if any. */
typealias ConnectionPhaseClosed = uniffi.moq.MoqConnectionPhase.Closed

/** A phase this version cannot name yet. */
typealias ConnectionPhaseUnknown = uniffi.moq.MoqConnectionPhase.Unknown

/** One coherent connection lifecycle snapshot. */
typealias ConnectionState = uniffi.moq.MoqConnectionState

/**
 * Retry pacing for the automatic reconnect: initial delay, multiplier, ceiling, and give-up window.
 * A null field keeps its default, zero means zero (retry at once, or give up at the first failure),
 * and `maxUnlimited` lifts the ceiling. It paces redials of an established session, and of a first
 * connect the relay closed with `TOO_MANY_REQUESTS`: any other first connect throws its error
 * rather than retrying.
 */
data class Backoff(
    var initial: java.time.Duration? = null,
    var multiplier: UInt? = null,
    var max: java.time.Duration? = null,
    var maxUnlimited: Boolean = false,
    var timeout: java.time.Duration? = null,
) {
    internal fun ffi(): uniffi.moq.MoqBackoff =
        uniffi.moq.MoqBackoff(
            initial = initial,
            multiplier = multiplier,
            max = timeoutBound(max, maxUnlimited),
            timeout = timeout,
        )
}

/** A duration bound used by client, QUIC, and reconnect configuration. */
typealias Bound = uniffi.moq.MoqBound

/** The two origins a session uses for publishing and consuming. */
typealias SessionOrigins = uniffi.moq.MoqSessionOrigins

/** Whether a protocol code is from the session or stream registry. */
typealias ErrorScope = uniffi.moq.MoqErrorScope

/** A recognized protocol kind, or APP / UNKNOWN when the code is not named. */
typealias ProtocolKind = uniffi.moq.MoqProtocolKind

/** A protocol failure: scope, verbatim wire code, kind, and a diagnostic message. */
typealias ProtocolError = uniffi.moq.MoqProtocolError

/** Whether asking again can succeed after an error: `SAME`, `REROUTE`, or `NEVER`; see [retry]. */
typealias Retry = uniffi.moq.MoqRetry

// NOTE: Kotlin 2.0.21 can't resolve a sealed type's subtypes through a typealias.
// `MoqException` is intentionally NOT aliased, so reference `uniffi.moq.MoqException.Closed`
// directly. `dev.moq.media.Container` aliases `MoqContainer` for signatures, but its
// variants still need the full name (`uniffi.moq.MoqContainer.Loc`). Enums
// (DecodeStart) are fine: entry access through the alias works. Objects
// (`dev.moq.audio.Codec`, `dev.moq.media.AudioFormat`, Compression) expose
// constructors through the alias (`AudioFormat.opus()`).

/** Writes live datagrams keyed by their timestamp, with no cache. */
typealias DatagramProducer = uniffi.moq.MoqDatagramProducer

/** Reads a live datagram track in arrival order from its own cursor. */
typealias DatagramConsumer = uniffi.moq.MoqDatagramConsumer

/** A requested datagram track awaiting acceptance or rejection. */
typealias DatagramRequest = uniffi.moq.MoqDatagramRequest

/** Serves on-demand datagram tracks through their own request queue. */
typealias DatagramRequests = uniffi.moq.MoqDatagramRequests

/** Publisher priority and optional timestamp scale fixed for a datagram track. */
typealias DatagramInfo = uniffi.moq.MoqDatagramInfo
