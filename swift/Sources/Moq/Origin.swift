import MoqFFI

/// The publish side of an origin: create routes that own broadcasts, or claims that serve
/// them on demand, so subscribers can discover them.
public final class OriginProducer: Sendable {
    let ffi: MoqOriginProducer

    /// Create a standalone origin, optionally capping its cache at `cacheCapacityBytes`
    /// (nil uses the default capacity). Set `proxy` to forward broadcasts between sessions,
    /// as a relay does: a moq-lite-07 peer then also sees broadcasts this origin learned from
    /// its other sessions, not only those published on it.
    public init(cacheCapacityBytes: UInt64? = nil, proxy: Bool = false) {
        ffi = MoqOriginProducer(
            config: MoqOriginConfig(cacheCapacityBytes: cacheCapacityBytes, proxy: proxy))
    }

    init(_ ffi: MoqOriginProducer) {
        self.ffi = ffi
    }

    /// A read handle for this origin.
    public func consume() -> OriginConsumer {
        OriginConsumer(ffi.consume())
    }

    /// Create a route at exactly `path`, owning a new broadcast to fill.
    ///
    /// Visible at once unless `hidden`: a hidden route is invisible and unroutable, for this
    /// origin's consumers and peers alike, until `Route.announce()`, so create it hidden to
    /// fill the catalog first. It serves a fresh identity, kept across `withdraw` and
    /// `announce`, unless `identity` names one, with `epoch` ordering its runs; `cost` prices
    /// it, lower wins. It stays announced while any handle publishing on its broadcast is held,
    /// until `Route.cancel()` retracts it or `BroadcastProducer.close()` ends both.
    public func route(
        path: String, hidden: Bool = false, cost: UInt64 = 0, identity: StableIdentity? = nil
    ) throws -> Route {
        Route(
            try ffi.route(
                path: path,
                options: MoqRouteOptions(hidden: hidden, cost: cost, identity: identity)))
    }

    /// Claim `prefix` and serve the requests beneath it.
    ///
    /// A claim covers `prefix` and every path beneath it (`""` claims every path).
    /// A service that only serves some of them rejects the rest as they are
    /// requested. Iterate the claim, or call `requested()`, to answer each request; hold
    /// it while it should stay advertised.
    public func claim(
        prefix: String, hidden: Bool = false, cost: UInt64 = 0, identity: StableIdentity? = nil
    ) throws -> Claim {
        Claim(
            try ffi.claim(
                prefix: prefix,
                options: MoqRouteOptions(hidden: hidden, cost: cost, identity: identity)))
    }
}

/// A requested broadcast that has not been answered yet.
public final class BroadcastRequest: Sendable {
    let ffi: MoqBroadcastRequest

    init(_ ffi: MoqBroadcastRequest) {
        self.ffi = ffi
    }

    /// The requested broadcast path.
    public var path: String {
        get throws { try ffi.path() }
    }

    /// Answer with the path's own exact route, owning a new broadcast.
    ///
    /// It mints its own identity unless `identity` names one, so a restarted job is a new
    /// stream and the claim keeps its identity. A reader that resolved the path through the
    /// claim meets the job's identity as a new stream. Created visible, it announces now and
    /// releases the waiting requesters, which resolve the job; created `hidden`, they wait
    /// until `Route.announce()`, so the job can fill its catalog first. At the claim's own
    /// prefix the job may cost no more than the claim: a pricier one throws `Unroutable` and
    /// refuses the requesters.
    public func route(
        hidden: Bool = false, cost: UInt64 = 0, identity: StableIdentity? = nil
    ) throws -> Route {
        Route(
            try ffi.route(options: MoqRouteOptions(hidden: hidden, cost: cost, identity: identity)))
    }

    /// Serve held content under the claim's continuous group starts, without an exact route.
    public func serve(broadcast: BroadcastConsumer) throws {
        try ffi.serve(broadcast: broadcast.ffi)
    }

    /// Reject the request with an application error code.
    public func reject(errorCode: UInt16) throws {
        try ffi.reject(errorCode: errorCode)
    }
}

/// An exact route on an origin, owning one broadcast.
///
/// It stays announced while any handle publishing on its broadcast is held: the route, the
/// `BroadcastProducer`, its catalog, or any track producer or request handler. `cancel()` retracts
/// it at once, closing its broadcast ends both, and releasing the last of those handles does too.
public final class Route: Sendable {
    let ffi: MoqRoute

    /// The broadcast this route owns, the same one on every read.
    public let broadcast: BroadcastProducer

    init(_ ffi: MoqRoute) {
        self.ffi = ffi
        broadcast = BroadcastProducer(ffi.broadcast())
    }

    /// The stream this route serves, minted at creation unless one was named, and kept once
    /// cancelled.
    public var identity: Identity { ffi.identity() }

    /// Make the route visible, or keep it so; throws `Closed` once its broadcast closed, and
    /// `Unroutable` when a job's route would cost more than its visible claim at the claim's
    /// own prefix.
    public func announce() throws {
        try ffi.announce()
    }

    /// Hide the route, keeping its broadcast and identity: `announce()` brings the same stream back.
    public func withdraw() throws {
        try ffi.withdraw()
    }

    /// Re-price the route in place: lower wins among routes covering the same prefix. A job's
    /// route throws `Unroutable` when it would cost more than its visible claim at the claim's
    /// own prefix.
    public func setCost(_ cost: UInt64) throws {
        try ffi.setCost(cost: cost)
    }

    /// Swap the credential the route's announcing request carries, renewing that request in
    /// place, or `nil` to announce under the session's scope. Only the session it was minted
    /// on carries it. Throws `Closed` once its broadcast closed, keeping the credential it
    /// had, and `Cancelled` for a cancelled credential.
    public func setAuth(_ credential: Credential?) throws {
        try ffi.setAuth(credential: credential?.ffi)
    }

    /// Retract the route now: later calls throw `Cancelled`. Its broadcast lives on until
    /// closed.
    public func cancel() {
        ffi.cancel()
    }
}

/// A prefix route on an origin: a claim that every path beneath a prefix can be served,
/// yielding each request as it arrives. Iterate it directly:
/// `for try await request in claim { ... }`. A break leaves the claim advertised; cancelling
/// the consuming task while it waits retracts the claim.
///
/// Releasing or cancelling it retracts the claim and rejects the requests still waiting.
public final class Claim: AsyncSequence, Sendable {
    /// The broadcast request emitted by this sequence.
    public typealias Element = BroadcastRequest

    let ffi: MoqClaim

    init(_ ffi: MoqClaim) {
        self.ffi = ffi
    }

    /// The stream this claim serves, minted at creation unless one was named, and kept
    /// whatever its jobs do.
    public var identity: Identity { ffi.identity() }

    /// Make the claim visible, or keep it so; throws `Unroutable`, staying hidden, when it
    /// would cost less than a visible job's route at its own prefix.
    public func announce() throws {
        try ffi.announce()
    }

    /// Hide the claim, keeping its identity: `announce()` brings it back. Requests beneath it
    /// are rejected meanwhile.
    public func withdraw() throws {
        try ffi.withdraw()
    }

    /// Re-price the claim in place: lower wins among routes covering the same prefix. Throws
    /// `Unroutable` when the claim would cost less than a visible job's route at its own prefix.
    public func setCost(_ cost: UInt64) throws {
        try ffi.setCost(cost: cost)
    }

    /// Swap the credential the claim's announcing request carries, renewing that request in
    /// place, or `nil` to announce under the session's scope. Only the session it was minted
    /// on carries it. Throws `Cancelled` for a cancelled credential.
    public func setAuth(_ credential: Credential?) throws {
        try ffi.setAuth(credential: credential?.ffi)
    }

    /// The next broadcast requested beneath this claim, or `nil` once the claim is retracted
    /// or the origin closes.
    public func requested() async throws -> BroadcastRequest? {
        try await ffi.requested().map { BroadcastRequest($0) }
    }

    /// Retract the claim now: pending requests are rejected and later calls throw
    /// `Cancelled`.
    public func cancel() {
        ffi.cancel()
    }

    /// Create an iterator that cancels the claim when iteration is cancelled.
    public func makeAsyncIterator() -> AsyncThrowingStream<BroadcastRequest, Swift.Error>.Iterator {
        moqStream(cancel: { [ffi] in ffi.cancel() }) { [ffi] in
            try await ffi.requested().map { BroadcastRequest($0) }
        }.makeAsyncIterator()
    }
}

/// The subscribe side of an origin: discover and request published broadcasts.
public final class OriginConsumer: Sendable {
    let ffi: MoqOriginConsumer

    init(_ ffi: MoqOriginConsumer) {
        self.ffi = ffi
    }

    /// List the paths at or beneath a prefix, which holds no `*`, as each
    /// becomes present or absent. A new publisher identity keeps its path present, so use
    /// `follow` to see it. Paths with a segment starting with `.` below the prefix are left
    /// out unless `hidden`.
    public func announced(prefix: String = "", hidden: Bool = false) throws -> AnnounceConsumer {
        AnnounceConsumer(try ffi.announced(config: MoqAnnounceConfig(prefix: prefix, hidden: hidden)))
    }

    /// Follow an exact path, resolving each stream that serves it.
    /// Pass an `identity` to follow only that stream.
    public func follow(path: String, identity: Identity? = nil) throws -> Following {
        Following(try ffi.follow(path: path, identity: identity))
    }

    /// Unless pinned, a request waits for covering sessions' initial announcements.
    /// It resolves one stream through the best route covering the path: a broadcast on this
    /// origin, a route a session announced (served on demand by that session), or a dynamic
    /// handler on the origin, or an error if nothing can serve it. Unlike `follow`, this
    /// does not wait for a future announcement. Pass an `identity` to refuse any other stream.
    public func request(path: String, identity: Identity? = nil) async throws -> BroadcastConsumer {
        BroadcastConsumer(try await ffi.request(path: path, identity: identity))
    }
}

/// A listing of paths as each becomes present or absent.
/// Iterate directly:
/// `for try await event in announced { ... }`.
/// The sequence ends when the origin closes; cancelling the consuming task
/// cancels the subscription.
public final class AnnounceConsumer: AsyncSequence, Sendable {
    /// The announce event emitted by this sequence.
    public typealias Element = AnnounceEvent

    let ffi: MoqAnnounceConsumer

    init(_ ffi: MoqAnnounceConsumer) {
        self.ffi = ffi
    }

    /// The next announce event, or `nil` once the origin closes.
    public func next() async throws -> AnnounceEvent? {
        try await ffi.next()
    }

    /// Cancel all current and future `next()` calls.
    public func cancel() {
        ffi.cancel()
    }

    /// Create an iterator that cancels native reads when iteration ends.
    public func makeAsyncIterator() -> AsyncThrowingStream<AnnounceEvent, Swift.Error>.Iterator {
        moqStream(cancel: { [ffi] in ffi.cancel() }) { [ffi] in
            try await ffi.next()
        }.makeAsyncIterator()
    }
}

/// Follows a specific broadcast path across the publisher identities that serve it.
public final class Following: Sendable {
    let ffi: MoqFollowing

    init(_ ffi: MoqFollowing) {
        self.ffi = ffi
    }

    /// Suspend until the publisher identity serving the path changes.
    /// The first call resolves the identity serving the path once one is announced, and
    /// never returns nil. Each later call returns another identity taking over (a
    /// restarted publisher, or a replacement session), or nil once the path goes offline
    /// (or, with an `identity`, another one takes it over), then whatever serves it next.
    /// Drop what was read from the previous identity then: its tracks end when its
    /// session does. Throws `Closed` if cancelled or the origin closes first.
    public func available() async throws -> BroadcastConsumer? {
        (try await ffi.available()).map(BroadcastConsumer.init)
    }

    /// Cancel all current and future `available()` calls.
    public func cancel() {
        ffi.cancel()
    }
}
