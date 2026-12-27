package dev.moq

/**
 * The protocol versions offered by default, most preferred first, spelled the way
 * [ClientConfig.versions] takes them.
 */
fun versions(): List<String> = uniffi.moq.moqVersions()

/** Remove userinfo, query parameters, and fragments while retaining the URL path. */
@Throws(uniffi.moq.MoqException::class)
fun redactUrl(url: String): String = uniffi.moq.moqRedactUrl(url)

/** Return the first non-empty `jwt` query parameter, if present. */
@Throws(uniffi.moq.MoqException::class)
fun extractJwt(url: String): String? = uniffi.moq.moqExtractJwt(url)

/**
 * The default idle timeouts for QUIC and QMux (including WebSocket), for display while
 * [QuicConfig.idleTimeout] is unset.
 */
fun idleTimeoutDefaults(): IdleTimeouts = uniffi.moq.moqIdleTimeoutDefaults()

/**
 * The caller's product tokens, if any, then this package's, which moq-ffi advertises ahead of its
 * own.
 */
internal fun implementation(prefix: String?): String =
    listOfNotNull(prefix, "moq-kt/$VERSION").joinToString(" ")
