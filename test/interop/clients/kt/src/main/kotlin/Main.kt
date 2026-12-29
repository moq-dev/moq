import dev.moq.*
import dev.moq.audio.Codec
import dev.moq.audio.Consumer
import dev.moq.audio.DecoderOutput
import dev.moq.audio.EncoderInput
import dev.moq.audio.EncoderOutput
import dev.moq.audio.Frame as AudioFrame
import dev.moq.audio.Producer
import dev.moq.audio.ProducerOptions
import dev.moq.audio.ReadFrame as AudioFrameRead
import dev.moq.audio.SampleFormat
import dev.moq.audio.TrackConfig as AudioTrackConfig
import dev.moq.media.*
import dev.moq.media.ReadFrame as VideoFrameRead
import dev.moq.media.ReadGap as VideoGap
import dev.moq.media.TrackConfig as MediaTrackConfig
import dev.moq.media.TrackConsumer as MediaConsumer
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardOpenOption.CREATE_NEW
import java.time.Duration
import kotlin.math.PI
import kotlin.math.sin
import kotlin.time.Duration.Companion.seconds
import kotlin.time.TimeSource
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import kotlinx.serialization.json.Json

private val maxDelay = Duration.ofSeconds(5)
private const val rate = 48000

// Write 20 ms of interleaved f32 at a time, paced from sample zero to avoid drift.
private suspend fun tone(audio: Producer, tones: List<Double>) {
    val start = TimeSource.Monotonic.markNow()
    val pcm = ByteBuffer.allocate(960 * tones.size * 4).order(ByteOrder.LITTLE_ENDIAN)
    var sample = 0L
    while (currentCoroutineContext().isActive) {
        pcm.clear()
        repeat(960) { i ->
            for (hz in tones) pcm.putFloat((0.5 * sin(2 * PI * hz * (sample + i) / rate)).toFloat())
        }
        audio.write(AudioFrame(Timestamp(sample.toULong(), rate.toULong()), pcm.array()))
        sample += 960
        delay((sample.toDouble() / rate).seconds - start.elapsedNow())
    }
}

private suspend fun Moq.publish(path: String, tones: List<Double>, ack: String?) {
    route(path, RouteOptions(hidden = true)).use { route ->
        route.broadcast().use { broadcast ->
            CatalogProducer(broadcast).use { catalog ->
                val input = EncoderInput(SampleFormat.f32(), rate.toUInt(), tones.size.toUInt())
                val output =
                    EncoderOutput(codec = Codec.opus(), frameDuration = Duration.ofNanos(2500000))
                val video =
                    TrackStreamProducer.video(
                        broadcast,
                        Named(null),
                        VideoInit(VideoFormat.h264(), byteArrayOf()),
                    )
                video.use {
                    Producer(catalog, ProducerOptions(input, output, track = "tone")).use { audio ->
                        route.announce()
                        coroutineScope {
                            val job = launch(Dispatchers.Default) { tone(audio, tones) }
                            val buf = ByteArray(65536)
                            while (isActive) {
                                val n = System.`in`.read(buf)
                                if (n < 0) break
                                video.write(buf.copyOf(n))
                            }
                            job.cancelAndJoin()
                        }
                        audio.finish()
                    }
                    video.finish()
                }
                catalog.finish()
                if (ack == null) return
                println("finish ready linger_us=10000000")
                delay(10.seconds)
                broadcast.end()
            }
        }
    }

    route("$path.health", RouteOptions(hidden = true)).use { health ->
        health.broadcast().use { broadcast ->
            broadcast.publishTrack("live", null).use { live ->
                live.appendGroup(Frame("session-alive".encodeToByteArray(), Timestamp.unscaled(0u))).use { it.finishAt(1u) }
                live.finish()
                health.announce()
                File(ack).bufferedReader().use { check(it.readLine() == "complete") }
                check(session.state().connects == 1uL)
                println("finish acknowledged")
            }
        }
    }
}

private suspend fun decode(
    broadcast: BroadcastConsumer,
    id: String,
    audio: Audio,
    prefix: String,
    ms: Int,
) {
    val output = DecoderOutput(format = SampleFormat.f32(), delay = Delay(maxDelay, maxDelay))
    val base = "$prefix.${audio.codec.substringBefore('.')}"
    Consumer.subscribe(broadcast, AudioTrackConfig(id, audio, output)).use { decoder ->
        Files.newBufferedWriter(Path.of("$base.txt"), CREATE_NEW).use { log ->
            Files.newOutputStream(Path.of("$base.pcm"), CREATE_NEW).buffered().use { pcm ->
                log.appendLine("${audio.sampleRate} ${audio.channelCount}")
                var total = 0L
                while (total * 1000 < ms * audio.sampleRate.toLong()) {
                    val item = decoder.next()
                    check(item is AudioFrameRead) { "audio gap or early end after $total samples" }
                    val frame = item.frame
                    val samples = frame.data.size / (4 * audio.channelCount.toInt())
                    log.appendLine("${frame.timestamp.toDuration().inWholeMicroseconds} $samples")
                    pcm.write(frame.data)
                    total += samples
                }
            }
        }
    }
}

private suspend fun BroadcastConsumer.readMedia(args: Map<String, String>, frames: Int?) {
    CatalogConsumer.subscribe(this, Duration.ZERO).use { catalogs ->
        var catalog: Catalog
        do {
            catalog = checkNotNull(catalogs.next()) { "catalog ended before media" }
        } while (catalog.video.isEmpty() || (frames == null && catalog.audio.isEmpty()))

        val (id, video) = catalog.video.entries.first()
        val config =
            MediaTrackConfig(VideoRendition(id, video), Subscription(Delay(null, maxDelay)))
        coroutineScope {
            if (frames == null) {
                for ((key, audio) in catalog.audio) launch {
                    decode(
                        this@readMedia,
                        key,
                        audio,
                        args.getValue("--audio-out"),
                        args.getValue("--audio-ms").toInt(),
                    )
                }
            }
            MediaConsumer.subscribe(this@readMedia, config).use { media ->
                var count = 0
                while (true) {
                    val item = media.next() ?: break
                    check(item !is VideoGap) { "video gap" }
                    if (item is VideoFrameRead && item.frame.payload.isNotEmpty()) {
                        count++
                        if (frames == null) break
                        check(count <= frames)
                    }
                }
                check(count == (frames ?: 1)) { "received $count video frames" }
            }
        }
        if (frames != null)
            while (catalogs.next() != null) {
                /* require natural EOF */
            }
    }
}

private suspend fun Moq.subscribe(path: String, args: Map<String, String>, frames: Int?) {
    val announcements = if (frames != null) announced(AnnounceConfig(prefix = path)) else null
    announcements.use {
        follow(path).use { following ->
            checkNotNull(following.available()).use { it.readMedia(args, frames) }
        }
        if (announcements == null) return
        var present = false
        while (true) {
            when (val event = checkNotNull(announcements.next())) {
                is AnnounceEventPresent -> if (event.announce.prefix == path) present = true
                is AnnounceEventAbsent ->
                    if (event.announce.prefix == path) {
                        check(present)
                        break
                    }
                else -> continue
            }
        }
    }
    follow("$path.health").use { following ->
        checkNotNull(following.available()).use { health ->
            health.subscribeTrack("live", null).use { live ->
                var seen = false
                live.groups().collect { group ->
                    group.use {
                        it.frames().collect { frame ->
                            check(!seen && frame.payload.decodeToString() == "session-alive")
                            seen = true
                        }
                    }
                }
                check(seen)
            }
        }
    }
    check(session.state().connects == 1uL)
    println("finish clean frames=$frames catalog=eof announce=end health=ok")
}

fun main(argv: Array<String>) = runBlocking {
    val options = argv.drop(1).iterator()
    val args = mutableMapOf<String, String>()
    for (key in options) {
        args[key] =
            when (key) {
                "--grant",
                "--finish" -> ""
                "--url",
                "--broadcast",
                "--version",
                "--timeout",
                "--tone",
                "--audio-out",
                "--audio-ms",
                "--frames",
                "--finish-ack" -> options.next()
                else -> error("unknown argument $key")
            }
    }
    val timeout = (args["--timeout"] ?: "20").toDouble().seconds
    val path = args.getValue("--broadcast")
    val frames = if ("--finish" in args) (args["--frames"] ?: "10").toInt() else null
    val ack = args["--finish-ack"]
    require(frames == null || (frames > 0 && argv.first() == "subscribe"))
    require(ack == null || argv.first() == "publish")
    val config =
        ClientConfig(
            tls = ClientTls(uniffi.moq.MoqClientTrust.Insecure),
            versions = listOfNotNull(args["--version"]),
            websocket =
                if (frames != null || ack != null) uniffi.moq.MoqWebSocketConfig.Disabled
                else uniffi.moq.MoqWebSocketConfig.Enabled(),
        )
    logLevel("warn")
    withTimeout(timeout) { Moq.connect(args.getValue("--url"), config) }
        .use { client ->
            if ("--grant" in args) {
                val grant =
                    withTimeout(timeout) {
                        client.grants().use { it.updates().filterNotNull().first() }
                    }
                println(
                    "auth granted publish=${Json.encodeToString(grant.publish)} subscribe=${Json.encodeToString(grant.subscribe)}"
                )
            }
            when (argv.first()) {
                "publish" ->
                    client.publish(
                        path,
                        args.getValue("--tone").split(',').map(String::toDouble),
                        ack,
                    )
                "subscribe" -> {
                    if (frames != null) {
                        println("finish reader ready")
                        check(readln() == "read")
                    } else require(args.getValue("--audio-ms").toInt() > 0)
                    withTimeout(timeout) { client.subscribe(path, args, frames) }
                }
                else -> error("expected publish or subscribe")
            }
            // Wait for the transport to drain before the JVM stops the native runtime.
            client.shutdown()
            client.session.closed()
        }
}
