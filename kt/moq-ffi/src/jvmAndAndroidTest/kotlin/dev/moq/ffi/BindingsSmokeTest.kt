package dev.moq.ffi

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlinx.coroutines.test.runTest
import uniffi.moq.MoqBound
import uniffi.moq.MoqClient
import uniffi.moq.MoqClientConfig
import uniffi.moq.MoqClientTls
import uniffi.moq.MoqClientTrust
import uniffi.moq.MoqException
import uniffi.moq.MoqOriginConfig
import uniffi.moq.MoqOriginProducer
import uniffi.moq.MoqQuicConfig
import uniffi.moq.MoqReconnectMode
import uniffi.moq.MoqSessionOrigins
import uniffi.moq.MoqWebSocketConfig

/**
 * Validates the native lib loads and the raw UniFFI surface is usable, with no dependency on the
 * `dev.moq` wrapper. The wrapper's own ergonomics are covered by `:moq:jvmTest`.
 */
class BindingsSmokeTest {
    @Test
    fun `client constructs and connect fails fast on a bad url`() = runTest {
        MoqClient(
                MoqClientConfig(
                    mode = MoqReconnectMode.Once,
                    timeout = MoqBound.Default,
                    quic = MoqQuicConfig(idleTimeout = MoqBound.Default),
                    tls = MoqClientTls(MoqClientTrust.System),
                    websocket = MoqWebSocketConfig.Enabled(),
                    origins = MoqSessionOrigins.Separate(),
                )
            )
            .use { client ->
                client.cancel()
                assertFailsWith<MoqException> {
                    client.connect("https://localhost:0/test")
                }
            }
    }

    @Test
    fun `an exception prints the Rust error message`() {
        assertEquals("closed", MoqException.Closed().toString())
        assertEquals("transport: reset", MoqException.Transport("reset").toString())
    }

    @Test
    fun `origin producer constructs and consumes`() = runTest {
        MoqOriginProducer(MoqOriginConfig()).use { origin ->
            origin.consume().use { /* lifecycle smoke */ }
        }
    }
}
