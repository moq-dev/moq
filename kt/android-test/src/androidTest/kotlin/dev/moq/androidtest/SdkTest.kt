package dev.moq.androidtest

import dev.moq.AnnounceEventPresent
import dev.moq.ClientConfig
import dev.moq.ClientTls
import dev.moq.Delay
import dev.moq.Frame
import dev.moq.Moq
import dev.moq.Order
import dev.moq.OriginConfig
import dev.moq.OriginProducer
import dev.moq.Range
import dev.moq.RouteOptions
import dev.moq.Server
import dev.moq.ServerConfig
import dev.moq.Subscription
import dev.moq.Timestamp
import dev.moq.TrackInfo
import dev.moq.accept
import dev.moq.media.CatalogConsumer
import dev.moq.media.CatalogProducer
import dev.moq.unscaled
import dev.moq.video.Codec
import dev.moq.video.Consumer as VideoConsumer
import dev.moq.video.DecoderOutput
import dev.moq.video.EncoderInput
import dev.moq.video.EncoderOutput
import dev.moq.video.Frame as VideoFrame
import dev.moq.video.FrameRate
import dev.moq.video.PixelFormat
import dev.moq.video.Producer as VideoProducer
import dev.moq.video.ProducerOptions
import dev.moq.video.ReadFrame
import dev.moq.video.TrackConfig
import dev.moq.video.hardwareBackend
import java.time.Duration
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertNotNull
import kotlin.test.assertTrue
import kotlinx.coroutines.async
import kotlinx.coroutines.test.runTest

/** The Kotlin SDK on the device, through `libmoq_ffi.so` as an app loads it. */
class SdkTest {
    /**
     * A client subscribes to a broadcast an in-process server publishes, over QUIC on the loopback
     * interface: the network path an app takes, without leaving the device.
     */
    @Test
    fun loopbackRelayRoundTrip() = runTest {
        val origin = OriginProducer(OriginConfig())
        Server.listen(
                ServerConfig(
                    bind = "127.0.0.1:0",
                    tls = uniffi.moq.MoqServerTls.Generate(listOf("localhost")),
                    publish = origin,
                )
            )
            .use { server ->
                origin.route("live", RouteOptions()).use { route ->
                    val track =
                        route
                            .broadcast()
                            .publishTrack("events", TrackInfo(maxAge = null, timescale = 1_000uL))
                    track
                        .appendGroup(Frame("hello".encodeToByteArray(), Timestamp(0uL, 1_000uL)))
                        .finish()

                    val accepted = async { server.server.accept()!!.accept() }
                    Moq.connect(
                            "https://${server.localAddr}",
                            ClientConfig(
                                bind = "127.0.0.1:0",
                                tls = ClientTls(uniffi.moq.MoqClientTrust.Insecure),
                                once = true,
                            ),
                        )
                        .use { moq ->
                            val session = accepted.await()
                            assertIs<AnnounceEventPresent>(moq.announced().next())
                            val events =
                                moq.request("live")
                                    .subscribeTrack(
                                        "events",
                                        Subscription(
                                            delay = Delay(min = null, max = null),
                                            ranges =
                                                listOf(
                                                    Range(
                                                        start = Timestamp.unscaled(0uL),
                                                        order = Order.ASCENDING,
                                                    )
                                                ),
                                        ),
                                    )
                            val group = assertNotNull(events.recvGroup())
                            assertEquals("hello", group.readFrame()?.payload?.decodeToString())
                            // Also keeps the producer alive: a collected one withdraws the track.
                            track.finish()
                            session.cancel(0u)
                        }
                }
            }
        origin.close()
    }

    /**
     * Raw pictures in, through the bindings' hardware encoder and decoder, which on Android is
     * MediaCodec, and the same picture back out.
     */
    @Test
    fun mediaCodecRoundTrip() = runTest {
        OriginProducer(OriginConfig()).use { origin ->
            origin.route("video", RouteOptions(hidden = true)).use { route ->
                val video =
                    VideoProducer.open(
                        CatalogProducer(route.broadcast()),
                        ProducerOptions(
                            input =
                                EncoderInput(
                                    format = PixelFormat.rgba(),
                                    width = 320u,
                                    height = 240u,
                                    framerate = FrameRate(30u, 1u),
                                ),
                            output = EncoderOutput(codec = Codec.h264(), backend = hardwareBackend),
                            track = "camera",
                            bandwidth = null,
                        ),
                    )
                route.announce()

                val rgba = ByteArray(320 * 240 * 4) { 0x80.toByte() }
                video.cut()
                for (i in 0 until 10) {
                    video.write(VideoFrame(timestamp = Timestamp(i.toULong(), 30uL), data = rgba))
                }

                val broadcast = origin.consume().request("video")
                val catalog = CatalogConsumer.subscribe(broadcast, Duration.ZERO).next()!!
                val decoder =
                    VideoConsumer.subscribe(
                        broadcast,
                        TrackConfig(
                            id = "camera",
                            rendition = catalog.video["camera"]!!,
                            output =
                                DecoderOutput(
                                    delay = Delay(min = null, max = null),
                                    backend = hardwareBackend,
                                ),
                        ),
                    )
                // Keep the encoder fed so the decoder sees frames after it joined.
                for (i in 10 until 40) {
                    video.write(VideoFrame(timestamp = Timestamp(i.toULong(), 30uL), data = rgba))
                }

                assertIs<ReadFrame>(decoder.next()).frame.use { frame ->
                    assertEquals(320u, frame.width())
                    assertEquals(240u, frame.height())
                    val i420 = frame.pixels(PixelFormat.i420())
                    // Mid-gray RGB is BT.601 limited-range luma near 125, as moq-video's
                    // decoder tests check it.
                    val luma = i420.copyOfRange(0, 320 * 240).map { it.toInt() and 0xff }.average()
                    assertTrue(luma in 110.0..140.0, "luma $luma off for a mid-gray picture")
                }
                decoder.cancel()
                video.finish()
            }
        }
    }
}
