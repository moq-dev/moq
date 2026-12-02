package dev.moq

import uniffi.moq.MoqException
import uniffi.moq.MoqProtocolError
import uniffi.moq.moqErrorIsAuth
import uniffi.moq.moqErrorIsShutdown
import uniffi.moq.moqErrorRetry

/**
 * True for [MoqException.Cancelled] and [MoqException.Closed], which arise from graceful shutdown
 * rather than actual failures. Useful for swallowing the expected exception that a Flow produces
 * when its consumer cancels.
 */
val MoqException.isShutdown: Boolean
    get() = moqErrorIsShutdown(this)

/**
 * True for HTTP 401/403, an expired or malformed token, a protocol Unauthorized or Expired session
 * close, and a track revocation. Unlike a transport failure, retrying without new credentials won't
 * help, so callers should surface these rather than reconnect.
 */
val MoqException.isAuth: Boolean
    get() = moqErrorIsAuth(this)

/**
 * Whether asking again can succeed: [Retry.SAME] from the same source (its connection dropped, a
 * call was busy, or a producer was dropped unfinished), [Retry.REROUTE] only through another route,
 * or [Retry.NEVER] because the answer judged the request itself.
 */
val MoqException.retry: Retry
    get() = moqErrorRetry(this)

/**
 * The structured protocol failure, or null if this is not one.
 *
 * Carries the peer's session or stream scope, the verbatim wire code, a known kind when recognized,
 * and a diagnostic message.
 */
val MoqException.protocolError: MoqProtocolError?
    get() = (this as? MoqException.Protocol)?.details
