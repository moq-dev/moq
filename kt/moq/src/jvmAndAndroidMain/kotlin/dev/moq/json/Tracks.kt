package dev.moq.json

// JSON tracks, mirroring the moq-json crate. Each type wraps a track: a
// producer takes over a `dev.moq.TrackProducer` (the snapshot and stream
// producers also advertise it in the broadcast's catalog, which has no window
// mode), and a consumer takes over a `dev.moq.TrackConsumer` that has not read
// a group yet. Compression is the track's, set through `TrackInfo(maxAge = Duration.ZERO,
// compression = Compression.deflate())`.
// Every write (a snapshot update, a stream append, a window push or pop) takes a
// timestamp on the broadcast clock, the epoch every track in the broadcast
// shares, so the track needs a timescale; one without is refused:
//
//     val track = broadcast.publishTrack("status", TrackInfo(maxAge = Duration.ZERO,
//         timescale = 1_000uL, compression = Compression.deflate()))
//     val status = SnapshotProducer(broadcast, track, SnapshotConfig())
//     status.update(Status(state = "live"), status.atOrAfter(CatalogProducer(broadcast).now()))
//     val reader = SnapshotConsumer(consumer, "status")

import dev.moq.MoqJson
import dev.moq.Timestamp
import dev.moq.pull
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.map
import kotlinx.serialization.serializer

/** Publishes lossy latest-value JSON snapshots on a track it takes over. */
typealias SnapshotProducer = uniffi.moq.MoqJsonSnapshotProducer

/** Consumes reconstructed latest-value JSON snapshots from a track it subscribes to itself. */
typealias SnapshotConsumer = uniffi.moq.MoqJsonSnapshotConsumer

/**
 * Publishes a lossless stream of JSON records on a track it takes over. Closed unfinished, it ends
 * its track cleanly while nobody reads it. A log has a single incarnation, so don't close and
 * recreate one a reader may still want under the same name: keep it while idle, or use a fresh name
 * or broadcast.
 */
typealias StreamProducer = uniffi.moq.MoqJsonStreamProducer

/** Consumes a lossless stream of JSON records from a track it takes over. */
typealias StreamConsumer = uniffi.moq.MoqJsonStreamConsumer

/** Configures a lossy latest-value JSON producer. */
typealias SnapshotConfig = uniffi.moq.MoqJsonSnapshotConfig

/** A snapshot consumer's subscription priority and playout delay. */
typealias SnapshotConsumerConfig = uniffi.moq.MoqJsonSnapshotConsumerConfig

/** A JSON string and the timestamp of the frame that carried it. */
typealias Value = uniffi.moq.MoqJsonValue

/**
 * Publishes a sliding window of JSON records, pushed at the back and popped from the front. Closed
 * unfinished, it ends its track cleanly while nobody reads it. A window has a single incarnation,
 * so don't close and recreate one a reader may still want under the same name: keep it while idle,
 * or use a fresh name or broadcast.
 */
typealias WindowProducer = uniffi.moq.MoqJsonWindowProducer

/** Consumes each push, pop, and skip of a JSON window from a track it takes over. */
typealias WindowConsumer = uniffi.moq.MoqJsonWindowConsumer

/** Configures a JSON window producer. */
typealias WindowConfig = uniffi.moq.MoqJsonWindowConfig

/**
 * One change to a window: [WindowEventPush], [WindowEventPop], [WindowEventSkip], or
 * [WindowEventUnknown].
 */
typealias WindowEvent = uniffi.moq.MoqJsonWindowEvent

// Kotlin cannot reach a sealed class's subtypes through its typealias, so each
// variant gets its own.
/** A record joined the window at its absolute index. */
typealias WindowEventPush = uniffi.moq.MoqJsonWindowEvent.Push

/** The records in `start until end` left the window. */
typealias WindowEventPop = uniffi.moq.MoqJsonWindowEvent.Pop

/** The records in `start until end` will never be delivered to this reader. */
typealias WindowEventSkip = uniffi.moq.MoqJsonWindowEvent.Skip

/** A kind of change this version cannot name yet; skip it. */
typealias WindowEventUnknown = uniffi.moq.MoqJsonWindowEvent.Unknown

/** A [WindowEvent] and the timestamp of the frame that carried it. */
typealias WindowTimed = uniffi.moq.MoqJsonWindowTimed

/**
 * A decoded JSON value and its frame timestamp on the broadcast clock, or its group's [unscaled]
 * key on a scale-less track.
 */
data class Timed<T>(val value: T, val timestamp: Timestamp)

/** Decode [Value.value] as [T], keeping the timestamp. */
inline fun <reified T> Value.decode(): Timed<T> =
    Timed(MoqJson.decodeFromString(serializer<T>(), value), timestamp)

/**
 * Publish [value] as a JSON snapshot at [timestamp] on the broadcast clock, superseding the last. A
 * no-op when unchanged.
 *
 * The `@Serializable` type is encoded with [MoqJson]. Pass an already-encoded `String` to serialize
 * with another library: the member overload takes it unchanged.
 */
inline fun <reified T> SnapshotProducer.update(value: T, timestamp: Timestamp) {
    update(MoqJson.encodeToString(serializer<T>(), value), timestamp)
}

/** Append [value] at [timestamp] on the broadcast clock. */
inline fun <reified T> StreamProducer.append(value: T, timestamp: Timestamp) {
    append(MoqJson.encodeToString(serializer<T>(), value), timestamp)
}

/** Push [value] onto the window at [timestamp] on the broadcast clock. */
inline fun <reified T> WindowProducer.push(value: T, timestamp: Timestamp) {
    push(MoqJson.encodeToString(serializer<T>(), value), timestamp)
}

/** Decode the pushed record as [T]. */
inline fun <reified T> WindowEventPush.decode(): T =
    MoqJson.decodeFromString(serializer<T>(), value)

/**
 * Stream of each JSON state from a snapshot track, in order.
 *
 * Skips every group a newer one supersedes, at the zero `delay.max` the consumer subscribes with.
 * Call [SnapshotConsumer.latest] to skip to the newest state.
 */
fun SnapshotConsumer.values(): Flow<Value> = pull({ cancel() }) { next() }

/** Stream of JSON records from a stream track, in order. */
fun StreamConsumer.values(): Flow<Value> = pull({ cancel() }) { next() }

/** Stream of changes to a window, in order. Group rolls never surface. */
fun WindowConsumer.events(): Flow<WindowTimed> = pull({ cancel() }) { next() }

/**
 * Stream of decoded snapshot states, in order.
 *
 * Use [SnapshotConsumer.values] for the undecoded JSON strings.
 */
inline fun <reified T> SnapshotConsumer.valuesAs(): Flow<Timed<T>> = values().map { it.decode<T>() }

/**
 * Stream of decoded stream records, in order.
 *
 * Use [StreamConsumer.values] for the undecoded JSON strings.
 */
inline fun <reified T> StreamConsumer.valuesAs(): Flow<Timed<T>> = values().map { it.decode<T>() }
