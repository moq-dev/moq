import Foundation
import MoqFFI

/// What the peer lets this side do, in this side's own paths: the broadcast
/// prefixes it may publish and subscribe to, and `expires` until it lapses. Each
/// prefix covers its path and everything beneath it. An empty list grants nothing
/// in that direction; the empty prefix `""` grants everything.
public typealias Grant = MoqFFI.MoqGrant

/// Follows the grant a session's peer gave it. Iterate directly:
/// `for try await grant in session.grants() { ... }` yields the current grant,
/// then each change, `nil` while there is none.
///
/// Returned by `Session.grants()`. AUTH is only on `moq-lite-07`; elsewhere
/// the grant stays `nil`. The sequence ends when the session does; cancelling the
/// consuming task cancels the consumer.
public final class GrantConsumer: AsyncSequence, Sendable {
    /// The grant emitted by this sequence, `nil` while there is none.
    public typealias Element = Grant?

    let ffi: MoqGrantConsumer

    init(_ ffi: MoqGrantConsumer) { self.ffi = ffi }

    /// The grant now, or `nil` until the peer first answers a token.
    /// A client session reads `nil` while it reconnects.
    public func grant() -> Grant? { ffi.grant() }

    /// Suspend until the grant differs from the one this last returned, or held when
    /// it was made, returning it.
    /// Throws once nothing will change it again: a client's connection or a server's
    /// session ended, or `cancel()`. A reconnect is not an end.
    public func changed() async throws -> Grant? { try await ffi.changed() }

    /// Cancel all current and future `changed()` calls.
    public func cancel() { ffi.cancel() }

    /// Create an iterator that cancels the native wait when iteration ends.
    public func makeAsyncIterator() -> AsyncThrowingStream<Grant?, Swift.Error>.Iterator {
        let first = First()
        return moqStream(cancel: { [ffi] in ffi.cancel() }) { [ffi] () async throws -> Grant?? in
            if first.take() { return .some(ffi.read()) }
            do {
                return .some(try await ffi.changed())
            } catch let error as MoqError where error.isShutdown {
                return nil
            }
        }.makeAsyncIterator()
    }
}

/// Whether the initial snapshot is still to be delivered, taken once.
private final class First: @unchecked Sendable {
    private let lock = NSLock()
    private var pending = true

    func take() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        defer { pending = false }
        return pending
    }
}

/// The credentials a native client session presents, replaceable while it runs.
///
/// Returned by `Session.tokens()`, seeded from `Client(tokens:)`.
public final class Tokens: Sendable {
    let ffi: MoqTokens

    init(_ ffi: MoqTokens) {
        self.ffi = ffi
    }

    /// Replace the credentials every dial presents, such as before the current ones expire.
    ///
    /// A caller-configured URL carrying `?jwt=` cannot be combined with a non-empty list.
    /// This does not check that: the next dial of such a URL ends the session with
    /// `MoqError.Config`. The first token is the connection credential, and each other one widens
    /// the grant over in-band AUTH. A peer-supplied GOAWAY redirect's own non-empty `?jwt=` is the
    /// connection credential instead, and then every token rides AUTH. The next dial presents them,
    /// and a live session with in-band AUTH presents them at once, withdrawing each
    /// replaced token once its replacements are answered, even when one is refused.
    /// - Throws: `MoqError.Config` for an empty token.
    public func set(_ tokens: [String]) throws {
        try ffi.set(tokens: tokens)
    }

    /// Follow one token without presenting it. An empty token throws `MoqError.Config`.
    public func watch(_ token: String) throws -> TokenWatch {
        TokenWatch(try ffi.watch(token: token))
    }

    /// Suspend until the peer's first verdict on the tokens the last `set` newly presented:
    /// return once each is granted, in band or as a later dial's connection credential.
    ///
    /// On moq-transport a request can use the old grant, so a replacement primary may
    /// wait until the next dial.
    ///
    /// A token the set kept counts only once refused, and nothing is re-checked after the
    /// answer. Throws the peer's refusal as `MoqError.Protocol` carrying its code,
    /// `MoqError.Unsupported` when the session cannot carry an in-band token, or the
    /// connection's close reason. The native wait ends with that answer, not with the
    /// calling task.
    public func answered() async throws {
        try await ffi.answered()
    }
}

/// One token's latest verdict and its grant on the live session.
public typealias TokenStatus = MoqFFI.MoqTokenStatus

/// The peer's answer for a token, including the reason for refusal or revocation.
public typealias TokenVerdict = MoqFFI.MoqTokenVerdict

/// Iterate for the current status, then changes until cancellation or connection shutdown.
public final class TokenWatch: AsyncSequence, Sendable {
    /// One snapshot of the watched token.
    public typealias Element = TokenStatus

    let ffi: MoqTokenWatch

    init(_ ffi: MoqTokenWatch) { self.ffi = ffi }

    /// Read the current status without consuming a change, even after cancellation.
    public func status() -> TokenStatus { ffi.status() }

    /// Wait for a status change. Refusals arrive as values.
    public func changed() async throws -> TokenStatus { try await ffi.changed() }

    /// End current and future waits without withdrawing the token.
    public func cancel() { ffi.cancel() }

    /// Cancelling the consuming task also cancels the native wait.
    public func makeAsyncIterator() -> AsyncThrowingStream<TokenStatus, Swift.Error>.Iterator {
        let first = First()
        return moqStream(cancel: { [ffi] in ffi.cancel() }) { [ffi] () async throws -> TokenStatus? in
            do {
                if first.take() { return ffi.read() }
                return try await ffi.changed()
            } catch let error as MoqError where error.isShutdown {
                return nil
            }
        }.makeAsyncIterator()
    }
}

/// A request token a session presents, which a `Route` or `Claim` names with `setAuth`.
///
/// Returned by `Session.credential(_:)`. It stays presented until `cancel()`, or until it
/// is released and no route or claim names it, answered or not.
public final class Credential: Sendable {
    let ffi: MoqCredential

    init(_ ffi: MoqCredential) {
        self.ffi = ffi
    }

    /// Suspend until the peer's first verdict on the token: return once a peer accepts it, at
    /// once on moq-transport, where only the requests that name it carry the token.
    ///
    /// Throws the peer's refusal as `MoqError.Protocol` carrying its code,
    /// `MoqError.Unsupported` when nothing can carry a token (moq-lite without AUTH), and
    /// `MoqError.Cancelled` once `cancel()` ran.
    public func answered() async throws {
        try await ffi.answered()
    }

    /// Release the credential now: withdrawn at once unless a route or claim still names it,
    /// and every `answered()` call throws `MoqError.Cancelled`.
    public func cancel() {
        ffi.cancel()
    }
}
