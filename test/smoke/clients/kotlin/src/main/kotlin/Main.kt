// Subscribe-only cross-language interop client for the smoke test, built on the
// ergonomic Kotlin API of the published dev.moq:moq package (the `dev.moq.Moq`
// connect facade + the `dev.moq` Flow extensions), not the raw uniffi.moq
// handles. Connect, find the video track in the catalog, and exit 0 as soon as
// any non-empty frame arrives (1 on timeout).
//
//   smoke subscribe --url http://127.0.0.1:4443 --broadcast b.hang --timeout 20
//
// Publishing isn't wired up: the raw-stream importer the other clients publish
// with isn't exercised here, so this client only subscribes.
import dev.moq.BroadcastConsumer
import dev.moq.ClientConfig
import dev.moq.ClientTls
import dev.moq.Moq
import dev.moq.media.CatalogConsumer
import dev.moq.media.ReadFrame
import dev.moq.media.TrackConfig
import dev.moq.media.TrackConsumer
import dev.moq.media.Video
import dev.moq.media.VideoRendition
import dev.moq.media.updates
import dev.moq.reads
import kotlinx.coroutines.TimeoutCancellationException
import kotlinx.coroutines.flow.filterIsInstance
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import java.time.Duration
import kotlin.system.exitProcess

// A catalog update that actually carries a video track. A lazy publisher may
// announce video in a later update, not the first snapshot.
private suspend fun videoTrack(bc: BroadcastConsumer): Pair<String, Video> =
    CatalogConsumer.subscribe(bc, Duration.ZERO).use { catalogs ->
        catalogs.updates()
            .mapNotNull { it.video.entries.firstOrNull() }
            .first()
            .let { it.key to it.value }
    }

private suspend fun subscribe(url: String, broadcast: String) {
    // insecure: the smoke relay uses a self-signed cert. `use` cancels
    // the session on the way out: a subscriber has nothing to drain.
    Moq.connect(url, ClientConfig(tls = ClientTls(insecure = true))).use { moq ->
        // The first answer is the broadcast once it is announced, never null.
        moq.follow(broadcast).use { following ->
            val bc = checkNotNull(following.available())

            val (id, video) = videoTrack(bc)
            val media = TrackConsumer.subscribe(bc, TrackConfig(rendition = VideoRendition(id, video)))

            // Suspends until the first non-empty frame, or throws if the flow ends.
            // Gaps, encoder ends, and unknown records carry no media payload.
            val read = media.reads().filterIsInstance<ReadFrame>().first { it.frame.payload.isNotEmpty() }
            System.err.println("received ${read.frame.payload.size} bytes from $broadcast")
        }
    }
}

fun main(args: Array<String>) {
    var url = ""
    var broadcast = ""
    var timeout = 20.0
    var i = 0
    while (i < args.size) {
        when (args[i]) {
            "--url" -> url = args.getOrElse(++i) { "" }
            "--broadcast" -> broadcast = args.getOrElse(++i) { "" }
            "--timeout" -> timeout = args.getOrElse(++i) { "20" }.toDoubleOrNull() ?: 20.0
            // leading "subscribe" positional and anything else ignored
        }
        i++
    }
    if (url.isEmpty() || broadcast.isEmpty()) {
        System.err.println("usage: smoke subscribe --url U --broadcast B [--timeout S]")
        exitProcess(2)
    }

    val code = runBlocking {
        try {
            withTimeout((timeout * 1000).toLong()) { subscribe(url, broadcast) }
            0
        } catch (e: TimeoutCancellationException) {
            System.err.println("error: timed out waiting for data")
            1
        } catch (e: Exception) {
            System.err.println("error: ${e.message}")
            1
        }
    }
    exitProcess(code)
}
