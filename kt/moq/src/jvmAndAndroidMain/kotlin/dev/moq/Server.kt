package dev.moq

import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.launch
import uniffi.moq.MoqException
import uniffi.moq.MoqServer

/**
 * A listening MoQ server with publish/subscribe conveniences.
 *
 * Build one with [Server.listen]. [requests] streams each incoming [Request] for the caller to
 * accept or reject. To serve broadcasts to every session, pass a shared [ServerConfig.publish]
 * origin and create routes on it.
 *
 * [Server] is [AutoCloseable]; `use { ... }` (or [close]) stops accepting new sessions. In-flight
 * sessions stay alive until their handles are dropped or cancelled.
 */
class Server
internal constructor(
    /** The underlying server handle. */
    val server: MoqServer,
    /** The bound local address, e.g. `127.0.0.1:4443`. Resolved by [listen]. */
    val localAddr: String,
) : AutoCloseable {
    private val closed = AtomicBoolean(false)
    private val closeLock = Any()

    /** [requests] calls in flight, plus one until [close]; the handle is released at zero. */
    private val holds = AtomicInteger(1)

    /**
     * SHA-256 fingerprints of the configured TLS certificates, hex-encoded.
     *
     * Useful for pinning a generated self-signed certificate in a browser via WebTransport's
     * `serverCertificateHashes`.
     */
    fun certFingerprints(): List<String> = server.certFingerprints()

    /**
     * Stream of incoming sessions. Each [Request] must be answered with `accept()` to complete the
     * handshake, `reject(code)` to refuse it with an application code, or `rejectUnauthorized()` to
     * refuse its credentials; the returned session must be held to keep the connection alive.
     *
     * The Flow completes when the server stops accepting. Ending the collection leaves the server
     * listening; [close] it to stop accepting.
     */
    fun requests(): Flow<Request> = pull {
        // Hold the handle across the call, so a close ends the flow rather than releasing the
        // handle under its next accept.
        if (!hold()) return@pull null
        try {
            server.accept()
        } finally {
            release()
        }
    }

    private fun hold(): Boolean {
        while (true) {
            val n = holds.get()
            if (n == 0 || closed.get()) return false
            if (holds.compareAndSet(n, n + 1)) return true
        }
    }

    private fun release() {
        if (holds.decrementAndGet() == 0) server.close()
    }

    /**
     * Accept every session in a loop, holding each one alive in its own coroutine until it closes,
     * so memory does not grow with past connections.
     *
     * Returns when the server stops accepting. To inspect or reject requests, collect [requests]
     * instead.
     */
    suspend fun serve(): Unit = coroutineScope {
        requests().collect { request ->
            launch {
                // A session failing its handshake, or dying mid-stream, is
                // routine. Swallow it: letting it escape would cancel the scope
                // and let one client take the whole accept loop down.
                try {
                    request.accept().closed()
                } catch (e: MoqException) {
                    // Nothing to do; this session is already gone.
                }
            }
        }
    }

    /**
     * Stop accepting new sessions and release the native server handle, closing the listening
     * socket before it returns so the address can be bound again immediately. In-flight sessions
     * stay alive until their handles are dropped.
     */
    override fun close() {
        // Serialized, so a concurrent second close returns only once the first has shut down.
        synchronized(closeLock) {
            if (!closed.compareAndSet(false, true)) return
            server.cancel()
            release()
        }
    }

    companion object {
        /**
         * Bind a server described by [config] and start accepting.
         *
         * [config] carries the bind address (`[::]:443` when null), the TLS identity, protocol
         * versions, QUIC tuning, and origins. A value the native side cannot use throws
         * `MoqException.Config`.
         *
         * An origin left null gives each accepted session its own, so sessions are isolated by
         * default. Pass one [OriginProducer] as [ServerConfig.publish] to serve the routes created
         * on it to every session, and the same one as [ServerConfig.consume] to also let sessions
         * see each other's broadcasts.
         */
        suspend fun listen(config: ServerConfig): Server {
            val server =
                MoqServer(config.copy(implementation = implementation(config.implementation)))
            try {
                return Server(server, server.listen())
            } catch (e: Throwable) {
                // listen() failed: don't leak the server handle.
                server.cancel()
                server.close()
                throw e
            }
        }
    }
}
