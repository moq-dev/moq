import Foundation
import MoqFFI

/// A MoQ client, built from its configuration and then dialed with `connect(to:)`.
public final class Client: Sendable {
    let ffi: MoqClient

    /// Create a client. Every argument has a default, so pass only what you need.
    ///
    /// - Parameters:
    ///   - bind: The local UDP address to bind; `nil` binds an ephemeral dual-stack port.
    ///   - versions: Protocol versions to offer, most preferred first (`"moq-lite-03"`);
    ///     empty offers every supported version, which `versions()` lists.
    ///   - tokens: Credentials every dial presents. A caller-configured URL carrying `?jwt=`
    ///     cannot be combined with a non-empty list. The first token is the connection credential,
    ///     and each other one widens the session's grant over in-band AUTH. A peer-supplied GOAWAY
    ///     redirect's own non-empty `?jwt=` is the connection credential instead, and then every
    ///     token rides AUTH. Replace a session's
    ///     through `Session.tokens()`.
    ///   - timeout: How long one connect may take, dial and handshake together; 0 is refused.
    ///   - timeoutUnlimited: Wait forever for a connect instead. If `timeout` is also set,
    ///     unlimited wins for compatibility with the frozen wrapper API.
    ///   - race: Happy Eyeballs: how long before the next resolved address is also dialed.
    ///   - resolutionDelay: Happy Eyeballs: how long IPv4 waits for the full DNS answer.
    ///   - tls: Certificate trust (`.system`, `.roots`, `.fingerprints`, or `.insecure`),
    ///     the SNI override, and an optional paired mTLS `identity`.
    ///   - quic: QUIC tuning, such as the peer's inbound stream cap and the idle timeout.
    ///   - websocket: The WebSocket fallback raced against QUIC for `http(s)` URLs.
    ///   - once: Dial once instead of redialing with backoff whenever the transport drops.
    ///   - backoff: Retry pacing for the automatic reconnect.
    ///   - implementation: The caller's own space-separated product tokens (`myapp/1.2`),
    ///     advertised in SETUP ahead of this package's.
    ///   - publish: The origin whose broadcasts are published to the remote.
    ///   - consume: The origin that receives the remote's broadcasts. With neither origin
    ///     given, publishing and consuming are isolated.
    /// - Throws: `MoqError.Config` for a value the native side cannot use.
    public init(
        bind: String? = nil,
        versions: [String] = [],
        tokens: [String] = [],
        timeout: TimeInterval? = nil,
        timeoutUnlimited: Bool = false,
        race: TimeInterval? = nil,
        resolutionDelay: TimeInterval? = nil,
        tls: ClientTls = ClientTls(trust: .system),
        quic: QuicConfig = QuicConfig(),
        websocket: WebSocketConfig = .enabled(delay: nil),
        once: Bool = false,
        backoff: Backoff = Backoff(),
        implementation: String? = nil,
        publish: OriginProducer? = nil,
        consume: OriginProducer? = nil
    ) throws {
        try checkDuration(timeout, "timeout")
        try checkDuration(race, "race")
        try checkDuration(resolutionDelay, "resolutionDelay")
        try checkQuic(quic)
        if case .enabled(let delay) = websocket {
            try checkDuration(delay, "websocket.delay")
        }
        try checkBackoff(backoff)
        ffi = try MoqClient(
            config: MoqClientConfig(
                bind: bind,
                versions: versions,
                tokens: tokens,
                timeout: timeoutUnlimited
                    ? .unlimited
                    : timeout.map { .duration(value: $0) } ?? .default,
                race: race,
                resolutionDelay: resolutionDelay,
                tls: tls,
                quic: quic,
                websocket: websocket,
                mode: once
                    ? .once
                    : .redial(
                        backoff: backoff,
                        goaway: MoqHandover(redirect: .sameHost, handover: nil),
                        restart: .redial
                    ),
                implementation: implementationTokens(implementation),
                origins: makeSessionOrigins(publish: publish, consume: consume)
            ))
    }

    /// Connect, returning once the first session is established: the peer accepted its
    /// credential or drained it with a GOAWAY, or, on moq-lite 03/04, which never answer it,
    /// it stayed up 1s.
    ///
    /// Throws the first dial's error instead, such as `MoqError.Connect` or a refused credential
    /// (see `isAuth`), and never retries it: call again to retry. Unless `once` is set, a relay
    /// out of capacity (`TOO_MANY_REQUESTS`) is redialed with backoff, as is an established
    /// session. Cancelling the surrounding `Task`, or
    /// `cancel()`, stops the dial.
    public func connect(to url: String) async throws -> Session {
        Session(try await ffi.connect(url: url))
    }

    /// Cancel all current and future `connect()` calls.
    public func cancel() {
        ffi.cancel()
    }

}

/// The protocol versions offered by default, most preferred first, spelled the way
/// `Client(versions:)` takes them.
public func versions() -> [String] {
    moqVersions()
}

/// The default idle timeouts for QUIC and QMux (including WebSocket), for display while
/// `QuicConfig.idleTimeout` is unset.
public func idleTimeoutDefaults() -> IdleTimeouts {
    moqIdleTimeoutDefaults()
}

/// A MoQ session, established by `Client.connect(to:)` or `Request.accept`.
public final class Session: Sendable {
    let ffi: MoqSession

    init(_ ffi: MoqSession) {
        self.ffi = ffi
    }

    /// The publish-side origin: where local broadcasts are advertised to the
    /// remote. Either the one wired via `Client(publish:)`, or an isolated origin.
    public var publish: OriginProducer {
        OriginProducer(ffi.publish())
    }

    /// The subscribe-side origin: a read handle for the remote's announcements.
    /// Either derived from `Client(consume:)`, or an isolated origin.
    public var consume: OriginConsumer {
        OriginConsumer(ffi.consume())
    }

    /// Consume a named broadcast directly over this session without waiting for
    /// prior announcements or discovery.
    public func consumeBroadcast(_ path: String) throws -> BroadcastConsumer {
        BroadcastConsumer(try ffi.consumeBroadcast(path: path))
    }

    /// Suspend until the session is over: an error when the connection gave up for
    /// good, a normal return after a local `cancel()`. After `shutdown()`, wait for
    /// the drain and throw on delivery failure, or throw the cancel's error if
    /// `cancel()` came first. Transient drops
    /// the reconnect loop rides out don't resolve this; watch `stateChanged(after:)` for those.
    public func closed() async throws {
        try await ffi.closed()
    }

    /// Read one coherent lifecycle snapshot without advancing a watcher.
    public func state() -> ConnectionState {
        ffi.state()
    }

    /// The negotiated transport, or `nil` while disconnected or after the session closes.
    /// A client may use a different transport after reconnecting.
    public var transport: Transport? {
        ffi.transport()
    }

    /// Wait for a revision different from `after`; independent callers retain their own revisions.
    public func stateChanged(after: UInt64) async throws -> ConnectionState {
        try await ffi.stateChanged(after: after)
    }

    /// Close the session with the given error code. Code 0 means "no error";
    /// prefer `shutdown()` for that case.
    public func cancel(code: UInt32) {
        ffi.cancel(code: code)
    }

    /// Request a draining close now; await `closed()` for its result. After `cancel()`
    /// there is nothing to drain, and `closed()` throws the cancel's error.
    /// `moq-lite-05` and newer wait for the peer to receive finished tails; older
    /// Lite versions and IETF wait only for transport ACKs.
    public func shutdown() {
        ffi.shutdown()
    }

    /// Snapshot the current connection statistics (RTT, bandwidth estimates,
    /// byte/packet counters). Cheap to call; intended for periodic polling.
    /// Individual fields are `nil` when the transport backend doesn't report them.
    public func stats() -> ConnectionStats {
        ffi.stats()
    }

    /// Follow the grant the peer gave this session.
    ///
    /// Each call returns an independent consumer. A client session's grant follows
    /// each reconnect, reading `nil` while offline.
    public func grants() -> GrantConsumer {
        GrantConsumer(ffi.grants())
    }

    /// Present a request token on this session, for a `Route` or `Claim` to carry with
    /// `setAuth`.
    ///
    /// On moq-transport it rides each naming route's announcing request; on moq-lite it needs
    /// AUTH, where it earns a grant. A client session presents it again on every reconnect,
    /// and with no session live it waits for the next one.
    /// - Throws: `MoqError.Config` for an empty token.
    public func credential(_ token: String) throws -> Credential {
        Credential(try ffi.credential(token: token))
    }

    /// The credentials a native client session presents, to replace while it runs;
    /// `nil` for a server-accepted session, which presents none.
    public func tokens() -> Tokens? {
        ffi.tokens().map(Tokens.init)
    }

    /// Hold receive-estimate demand until the returned consumer is released.
    public func recvBandwidth() -> BandwidthConsumer? {
        ffi.recvBandwidth().map(BandwidthConsumer.init)
    }

    /// The session's bandwidth allocator.
    ///
    /// Every call returns a handle to the same registry, so reservations made
    /// through one are visible to the others. A client handle survives
    /// reconnects: the grant is `nil` while disconnected and resumes on the
    /// next connection.
    public func allocator() -> Allocator {
        Allocator(ffi.allocator())
    }

    /// The session's viewers, dividing the receive estimate among watched broadcasts.
    ///
    /// Every call returns a handle to the same registry, and the session sends what
    /// its viewers' ceilings add up to as its PROBE target. A client handle survives
    /// reconnects: a viewer reads `nil` while disconnected and resumes on the next
    /// connection.
    public func viewers() -> Viewers {
        Viewers(ffi.viewers())
    }
}
