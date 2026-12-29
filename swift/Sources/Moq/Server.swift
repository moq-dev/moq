import MoqFFI

/// A MoQ server that accepts incoming QUIC/WebTransport sessions.
public final class Server: Sendable {
    let ffi: MoqServer

    /// Bind a server from its configuration.
    ///
    /// - Parameters:
    ///   - bind: The address to bind, e.g. `127.0.0.1:4443` or `localhost:0`; `nil` binds
    ///     `[::]:443`. DNS hostnames resolve at `listen()`.
    ///   - versions: Protocol versions to accept (`"moq-lite-03"`); empty accepts every
    ///     supported version.
    ///   - tls: The served identity: PEM `cert`/`key` files, or hostnames to `generate`
    ///     a self-signed certificate for (clients then pin `certFingerprints` or skip verification).
    ///   - quic: QUIC tuning, such as each peer's inbound stream cap.
    ///   - implementation: The caller's own space-separated product tokens (`myapp/1.2`),
    ///     advertised in SETUP ahead of this package's.
    ///   - publish: The origin whose broadcasts are served to incoming sessions.
    ///   - consume: The origin that receives broadcasts published by incoming sessions.
    /// - Throws: `MoqError.Config` for a value the native side cannot use.
    public static func listen(
        bind: String? = nil,
        versions: [String] = [],
        tls: ServerTls = ServerTls(),
        quic: QuicConfig = QuicConfig(),
        implementation: String? = nil,
        publish: OriginProducer? = nil,
        consume: OriginProducer? = nil
    ) async throws -> Server {
        try checkQuic(quic)
        let ffi = try await MoqServer.listen(
            config: MoqServerConfig(
                bind: bind,
                versions: versions,
                tls: tls,
                quic: quic,
                implementation: implementationTokens(implementation),
                origins: makeSessionOrigins(publish: publish, consume: consume)
            ))
        return Server(ffi: ffi)
    }

    private init(ffi: MoqServer) { self.ffi = ffi }

    /// Bind the listening socket. Returns the bound local address, useful when
    /// binding to an ephemeral port (`:0`).
    public var localAddr: String {
        ffi.localAddr()
    }

    /// Accept the next incoming session. Returns `nil` once the server closes.
    /// `listen()` must be called first.
    public func accept() async throws -> Request? {
        (try await ffi.accept()).map(Request.init)
    }

    /// SHA-256 fingerprints of the configured TLS certificates, hex-encoded.
    /// Useful for pinning a generated self-signed cert in a WebTransport client.
    public func certFingerprints() -> [String] {
        ffi.certFingerprints()
    }

    /// Cancel any in-flight `listen()` or `accept()` call.
    ///
    /// Returns once the listening socket is closed, so the address can be bound
    /// again immediately.
    public func cancel() {
        ffi.cancel()
    }
}

/// An incoming MoQ session that can be accepted or rejected.
public final class Request: Sendable {
    let ffi: MoqRequest

    init(_ ffi: MoqRequest) {
        self.ffi = ffi
    }

    /// The URL provided by the client, if any.
    public var url: String? {
        ffi.url()
    }

    /// The query-free request path, or an empty string for the root/missing path.
    public var path: String {
        ffi.path()
    }

    /// The encoded request query without `?`; it may contain credentials.
    public var query: String? {
        ffi.query()
    }

    /// The implementation the client advertised, like `moq-swift/0.5.1 moq-ffi/0.4.12 ...`.
    /// Peer-controlled: use it for logs and rollout counts, never to authorize.
    public var peerImplementation: String? {
        ffi.peerImplementation()
    }

    /// The network transport carrying this session.
    public var transport: Transport {
        ffi.transport()
    }

    /// Complete the handshake, inheriting server origins wherever an argument is nil.
    public func accept(publish: OriginProducer? = nil, consume: OriginProducer? = nil) async throws -> Session {
        Session(try await ffi.accept(origins: makeSessionOrigins(publish: publish, consume: consume)))
    }

    /// Reject the session with an application error code, sent verbatim.
    public func reject(code: UInt16) async throws {
        try await ffi.reject(code: code)
    }

    /// Reject the session as unauthorized: its credentials don't grant what it asked for.
    public func rejectUnauthorized() async throws {
        try await ffi.rejectUnauthorized()
    }

    /// Cancel any in-flight `accept()` or `reject()` call.
    public func cancel() {
        ffi.cancel()
    }
}
