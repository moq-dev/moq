package dev.moq

/**
 * A MoQ session with publish/subscribe conveniences.
 *
 * Build one with [Moq.connect]. The underlying [session] always exposes a publisher and a
 * subscriber (wired from the origins in its [ClientConfig], or auto-created), so you can [route]
 * and collect [announced] updates without touching the raw [Client] handle.
 *
 * Passing [connect] a block drains finished tracks before it returns. Without one, `use` and
 * [close] cancel immediately: to drain first, call [shutdown], then await [Session.closed].
 */
class Moq
internal constructor(
    /**
     * The connecting or connected session, owned by this [Moq]: [close] releases it. Use it for
     * [Session.closed]/[Session.shutdown].
     */
    val session: Session
) : AutoCloseable {
    private val closed = java.util.concurrent.atomic.AtomicBoolean(false)

    /**
     * Create a route at exactly [path], owning a new broadcast to fill.
     *
     * Visible at once unless [options] is `hidden`: then fill `broadcast()` and advertise it with
     * `announce()`. It stays announced while any handle publishing on its broadcast is open:
     * [Route]'s `close()` only releases that handle, its `cancel()` retracts it at once, and the
     * broadcast's `end()` ends both.
     */
    fun route(path: String, options: RouteOptions = RouteOptions()): Route =
        session.publish().route(path, options)

    /**
     * List the paths matching [config] as each becomes present or absent; prefixes stay relative to
     * the origin. Collect `announced(config).updates()` for a [Flow] of [AnnounceEvent] that
     * cancels the handle when collection ends. A new publisher identity keeps its path present, so
     * use [follow] to see it.
     */
    fun announced(config: AnnounceConfig = AnnounceConfig()): AnnounceConsumer =
        session.consume().announced(config)

    /**
     * Follow exactly [path], resolving each stream that serves it.
     *
     * Unlike [request] this waits indefinitely for a future announcement, and each later
     * `available()` waits for the next stream, such as a restarted publisher, or returns null once
     * the path goes offline. Pass an [identity] to follow only that stream; another one taking over
     * also returns null. Cancel the returned handle to stop waiting.
     */
    fun follow(path: String, identity: Identity? = null): Following =
        session.consume().follow(path, identity)

    /**
     * Unless pinned, a request waits for covering sessions' initial announcements. Resolve one
     * stream of the broadcast at [path]: a local broadcast at the exact path, the best announced
     * route covering it, or a dynamic fallback on the origin.
     *
     * Unlike [follow] this does not wait for a future announcement; it throws when neither can
     * serve the path. Pass an [identity] to refuse any other stream.
     */
    suspend fun request(path: String, identity: Identity? = null): BroadcastConsumer =
        session.consume().request(path, identity)

    /**
     * Consume a named broadcast directly over this session without waiting for prior announcements
     * or discovery.
     */
    fun consumeBroadcast(path: String): BroadcastConsumer = session.consumeBroadcast(path)

    /**
     * The session's bandwidth allocator.
     *
     * Every call returns a handle to the same registry. [Allocator.reserve] a share for an
     * app-owned encoder, or pass the handle to an audio or video producer.
     */
    fun allocator(): Allocator = session.allocator()

    /**
     * The session's viewers, dividing the connection's receive estimate among the broadcasts
     * watched over it.
     *
     * Every call returns a handle to the same registry, and the session sends what its viewers'
     * ceilings add up to as its PROBE target. [Viewers.watch] a broadcast with the ceiling of the
     * largest rendition the player would switch to, read its slice with [Viewer.rate], and
     * [Viewer.close] it once the broadcast stops being watched.
     */
    fun viewers(): Viewers = session.viewers()

    /**
     * Follow the grant the peer gave this session.
     *
     * Collect `grants().updates()` for the current grant and each change. Every call returns an
     * independent consumer.
     */
    fun grants(): GrantConsumer = session.grants()

    /**
     * The credentials every dial presents ([ClientConfig.tokens]), to replace while running.
     *
     * [Tokens.set] replaces them, such as before the current ones expire: the next dial presents
     * them, and a live session with in-band AUTH presents them at once, withdrawing each replaced
     * token once its replacements are answered, even when one is refused. An empty token throws
     * `MoqException.Config`. Suspend on [Tokens.answered] for the relay's verdict. On moq-transport
     * a request can use the old grant, so a replacement primary may wait until the next dial.
     */
    fun tokens(): Tokens = checkNotNull(session.tokens()) { "a client session presents tokens" }

    /**
     * Present a request token, for a [Route] or [Claim] to carry with `setAuth`.
     *
     * On moq-transport it rides each naming route's announcing request; on moq-lite it needs AUTH,
     * where it earns a grant. The session presents it again on every reconnect. Suspend on
     * [Credential.answered] for the peer's verdict. An empty token throws `MoqException.Config`.
     */
    fun credential(token: String): Credential = session.credential(token)

    /**
     * Request a draining close now; await `session.closed()` for its result, then [close] to
     * release the session. `moq-lite-05` and newer wait for the peer to receive finished tails;
     * older Lite versions and IETF wait only for transport ACKs. After `session.cancel()` there is
     * nothing to drain, and `session.closed()` throws the cancel's error.
     */
    fun shutdown() {
        session.shutdown()
    }

    /**
     * Cancel the session immediately, aborting a drain [shutdown] started, and release its native
     * handle. Never blocks, so it is safe on a UI thread.
     */
    override fun close() {
        // One-shot: a second close (such as `use` after an explicit close) would hit a released
        // handle.
        if (!closed.compareAndSet(false, true)) return
        session.cancel(0u)
        session.close()
    }

    companion object {
        /**
         * Connect to a relay at [url], returning once the first session is established.
         *
         * Throws the first dial's error instead, such as `MoqException.Connect` or a refused
         * credential (see `isAuth`), and never retries it: call again to retry. Unless
         * [ClientConfig.once] is set, a relay out of capacity (`TOO_MANY_REQUESTS`) is redialed
         * with backoff, as is an established session; watch `session.state()` for its reconnects.
         * Cancelling the call stops the dial.
         *
         * [config] carries the TLS trust, bind address, protocol versions, QUIC and WebSocket
         * tuning, reconnect pacing, and origins; every field has a default. A value the native side
         * cannot use throws `MoqException.Config`.
         *
         * With neither [ClientConfig.publish] nor [ClientConfig.consume] set, both sides share one
         * origin, so a broadcast announced on this connection is discoverable via its own
         * [announced] (loopback). Wiring either side opts out and isolates the two directions.
         */
        suspend fun connect(url: String, config: ClientConfig = ClientConfig()): Moq =
            // The session owns its reconnects once established, so the client is released as
            // soon as it hands the session back.
            Client(config.copy(implementation = implementation(config.implementation))).use {
                Moq(it.connect(url))
            }

        /**
         * Connect to a relay at [url], run [block], and disconnect, returning the block's result.
         *
         * When [block] returns, this drains finished tracks to the peer before returning, and
         * throws if that fails, such as when a track was left unfinished. When [block] throws or is
         * cancelled, or has already called [close], it disconnects without draining.
         *
         * `connect(url, config).use { ... }` never drains and never waits. See the other overload
         * for how the dial and [config] behave.
         */
        suspend fun <T> connect(
            url: String,
            config: ClientConfig = ClientConfig(),
            block: suspend (Moq) -> T,
        ): T =
            connect(url, config).use { moq ->
                val result = block(moq)
                if (!moq.closed.get()) {
                    moq.shutdown()
                    moq.session.closed()
                }
                result
            }
    }
}
