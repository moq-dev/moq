import Foundation
import MoqFFI

/// A subscriber-requested track that has not been accepted yet. Accept it to get
/// a `TrackProducer` for raw writes, or reject it to fail the subscriber.
public final class TrackRequest: Sendable {
    let ffi: MoqTrackRequest

    init(_ ffi: MoqTrackRequest) {
        self.ffi = ffi
    }

    /// The requested track name.
    public var name: String {
        get throws { try ffi.name() }
    }

    /// Accept the request as a raw track. `info` fixes the track's timescale,
    /// priority, and cache; omit for defaults.
    public func accept(info: TrackInfo? = nil) throws -> TrackProducer {
        try checkTrackInfo(info)
        return TrackProducer(try ffi.accept(info: info))
    }

    /// Watch this track's subscribers, including after accepting it.
    public func demand() throws -> TrackDemand {
        TrackDemand(try ffi.demand())
    }

    /// Create a fetch handler before accepting this requested track.
    public func requests() throws -> TrackRequests {
        TrackRequests(try ffi.requests())
    }

    /// Reject the request with an application error code, failing the subscriber.
    public func reject(errorCode: UInt16) throws {
        try ffi.reject(errorCode: errorCode)
    }
}

/// A run of groups readers miss, for a `TrackRequests` to serve.
///
/// Accept each group you have and drop the rest, one group at a time as `wantedChanged()`
/// returns them; `wanted` names what is still owed, in the fill's order. Releasing the fill
/// names whatever is left as dropped while a reader still wants it; once nobody does, it is
/// withdrawn, so stop serving it once `wanted` is nil. Stop serving a single group when
/// `unwanted(start:)` returns for it, and move on to `wanted`. Serve the fills you take
/// concurrently: each waits on its own readers.
public final class Fill: Sendable {
    let ffi: MoqFill

    init(_ ffi: MoqFill) {
        self.ffi = ffi
    }

    /// The first group to fill, and the frame within it to start from.
    public var start: Position {
        ffi.start()
    }

    /// The oldest group the first group may start at: `start`'s group, unless that is a reader's
    /// time start no cached group places. Then the first group is the one containing the time,
    /// the newest starting at or before it, from the floor up. A handler with an index may
    /// `accept` that group, or drop the start's key when none from the floor does; one knowing
    /// groups only by key serves the start as any other. A drop starts the reader at the group
    /// just below the floor, at its end once that group ended whole at or before the time, or
    /// past the time when the floor is 0. Readers still want the start's key, not the group
    /// answering it, so watch `isWanted` and `unwanted` on the start's key while serving it.
    public var floor: UInt64 {
        ffi.floor()
    }

    /// The exclusive end group.
    public var end: UInt64 {
        ffi.end()
    }

    /// The most urgent delivery priority among the readers waiting on it. Throws
    /// `MoqError.Cancelled` after `cancel()`.
    public var priority: Int8 {
        get throws { try ffi.priority() }
    }

    /// Which end to fill first now, as the readers waiting on it change. Throws
    /// `MoqError.Cancelled` after `cancel()`.
    public var order: Subscription.Order {
        get throws { try ffi.order() }
    }

    /// The next group still owed in the fill's order, or nil once every group is answered or
    /// no reader waits on the fill. It does not wait for the readers; `wantedChanged()` does.
    public var wanted: UInt64? {
        ffi.wanted()
    }

    /// Suspend until `wanted` changed and every group this fill accepted reached a reader,
    /// which picks it up when it next reads, and return it. Nil, once the fill is done, never
    /// waits; the first call returns at once unless an accepted group has yet to reach a reader.
    public func wantedChanged() async throws -> UInt64? {
        try await ffi.wantedChanged()
    }

    /// Insert group `start` and return a producer for it. The first group starts at
    /// `start`'s frame, so its frames keep their indices. On a timed track, frame 0 must be
    /// stamped at `start`, the group's name, or its write fails.
    public func accept(start: UInt64) throws -> GroupProducer {
        GroupProducer(try ffi.accept(start: start))
    }

    /// Name groups `start` up to the exclusive `end` as never to be delivered.
    public func dropGroups(start: UInt64, end: UInt64) {
        ffi.dropGroups(start: start, end: end)
    }

    /// Whether a reader still waits for group `start` from this fill: false once every
    /// reader took it or narrowed past it, or nobody waits on the fill.
    public func isWanted(start: UInt64) -> Bool {
        ffi.isWanted(start: start)
    }

    /// Suspend until no reader waits for group `start` from this fill, so stop serving it.
    public func unwanted(start: UInt64) async throws {
        try await ffi.unwanted(start: start)
    }

    /// Release the fill here, not when the handle is, naming whatever is left as dropped while
    /// a reader still wants it. Current and future waits throw `MoqError.Cancelled`; groups
    /// already accepted keep filling. Terminal.
    public func cancel() {
        ffi.cancel()
    }
}

/// A stream of the fills readers of one track need: runs of groups the cache lacks.
public final class TrackRequests: AsyncSequence, Sendable {
    /// The fill emitted by this sequence.
    public typealias Element = Fill

    let ffi: MoqTrackRequests

    init(_ ffi: MoqTrackRequests) {
        self.ffi = ffi
    }

    /// Wait for the next fill. Returns `nil` when the broadcast closes, or when a reader still
    /// on the track renews it, whose next producer's own handler serves it.
    /// Throws the track's error on abort and `MoqError.Cancelled` on explicit `cancel()`.
    /// This handler doesn't keep the track live: once the track closes, finished or not, it
    /// goes on serving the groups below where the track ended until then.
    public func requestedFill() async throws -> Fill? {
        try await ffi.requestedFill().map { Fill($0) }
    }

    /// Create a group at its first frame's `timestamp`, below the newest group or not, for
    /// out-of-order or replayed tracks. A group below it the track never produced stays owed
    /// while this handle (or another) lives, so a reader waits on it; once the last one is
    /// cancelled or released, those groups are skipped. A group already skipped throws.
    public func createGroup(_ payload: Data, timestamp: Timestamp) throws -> GroupProducer {
        GroupProducer(try ffi.createGroup(frame: Frame(payload: payload, timestamp: timestamp)))
    }

    /// Declare that groups `start` up to the exclusive `end`, below the newest group or not,
    /// will never be produced, so readers move past them. A fresh skip is protected through the
    /// publisher's finite Max Age, then up to 1,024 retired skip runs are retained. Once both
    /// indexes forget it, creating a group there may succeed again. A group already finished
    /// keeps what it is and one still being written ends skipped. Keep a sufficiently long
    /// history handler authoritative for retired read verdicts and preserve skipped keys across
    /// replay.
    public func skipGroups(start: UInt64, end: UInt64) throws {
        try ffi.skipGroups(start: start, end: end)
    }

    /// Declare that groups `start` up to the exclusive `end`, below the newest group or not, will
    /// not be produced: each drops as not found, so readers move past it. Unlike a skip it says
    /// nothing of whether a group ever existed, and a drop is not final: `createGroup` may create
    /// one again, though a reader the drop already moved past never sees it. A group already
    /// written keeps what it is. Once the track's end is declared, naming a group at or past it
    /// throws and records nothing.
    public func dropGroups(start: UInt64, end: UInt64) throws {
        try ffi.dropGroups(start: start, end: end)
    }

    /// Cancel all current and future fill waits.
    public func cancel() {
        ffi.cancel()
    }

    /// Create an iterator that cancels native waits when iteration ends.
    public func makeAsyncIterator() -> AsyncThrowingStream<Fill, Swift.Error>.Iterator {
        moqStream(cancel: { [ffi] in ffi.cancel() }) { [ffi] in
            try await ffi.requestedFill().map { Fill($0) }
        }.makeAsyncIterator()
    }
}

/// A stream of track requests from subscribers for tracks that are not published
/// yet. Iterate directly: `for try await request in requests { ... }`. Hold this
/// while such requests should be served; the sequence ends when the broadcast
/// closes, and cancelling the consuming task stops serving.
public final class BroadcastRequests: AsyncSequence, Sendable {
    /// The track request emitted by this sequence.
    public typealias Element = TrackRequest

    let ffi: MoqBroadcastRequests

    init(_ ffi: MoqBroadcastRequests) {
        self.ffi = ffi
    }

    /// The next requested track, or nil once the broadcast closes.
    public func requestedTrack() async throws -> TrackRequest? {
        try await ffi.requestedTrack().map { TrackRequest($0) }
    }

    /// Cancel all current and future `requestedTrack()` calls.
    public func cancel() {
        ffi.cancel()
    }

    /// Create an iterator that cancels native waits when iteration ends.
    public func makeAsyncIterator() -> AsyncThrowingStream<TrackRequest, Swift.Error>.Iterator {
        moqStream(cancel: { [ffi] in ffi.cancel() }) { [ffi] in
            try await ffi.requestedTrack().map { TrackRequest($0) }
        }.makeAsyncIterator()
    }
}
