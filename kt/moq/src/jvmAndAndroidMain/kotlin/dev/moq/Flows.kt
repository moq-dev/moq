package dev.moq

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.onCompletion
import uniffi.moq.MoqException

/**
 * Stream of reads: decoded audio frames in the layout declared by the [AudioDecoderOutput] the
 * consumer was created with, and the gaps and encoder ends between them.
 */
fun dev.moq.audio.Consumer.reads(): Flow<dev.moq.audio.Read> = pull({ cancel() }) { next() }

/**
 * Stream of reads: decoded video frames, and the gaps and encoder ends between them. Each frame
 * owns the decoder's surface: close it (or `use` it) when done, since held frames stall the
 * decoder.
 */
fun dev.moq.video.Consumer.reads(): Flow<dev.moq.video.Read> = pull({ cancel() }) { next() }

/** Stream of encoded media frames, gaps, and encoder ends in delivery order. */
fun dev.moq.media.TrackConsumer.reads(): Flow<dev.moq.media.Read> = pull({ cancel() }) { next() }

/** Stream of groups in start order, skipping forward if the reader falls behind. */
fun TrackConsumer.groups(): Flow<GroupConsumer> = pull({ cancel() }) { nextGroup() }

/**
 * Stream of groups in arrival order, including out-of-order deliveries. Groups already held come in
 * the subscription's order, newest first unless it asks ascending, as `recvGroup` returns them.
 */
fun TrackConsumer.groupsAsArrived(): Flow<GroupConsumer> = pull({ cancel() }) { recvGroup() }

/**
 * Stream of timestamped raw frames from one-frame-per-group tracks.
 *
 * Completed empty groups are skipped, and so are failed ones. The flow ends when the track ends.
 */
fun TrackConsumer.frames(): Flow<Frame> = pull({ cancel() }) { readFrame() }

/** Stream of best-effort datagrams in arrival order. */
fun DatagramConsumer.datagrams(): Flow<Datagram> = pull({ cancel() }) { recv() }

/** Stream of tracks requested by subscribers, ending once the broadcast closes. */
fun BroadcastRequests.requestedTracks(): Flow<TrackRequest> =
    pull({ cancel() }) { requestedTrack() }

/**
 * Stream of fills that completes when the broadcast closes, or when a reader still on the track
 * renews it, whose next producer's own handler serves it. An aborted track throws its cause and
 * explicit cancellation of the handle throws [MoqException.Cancelled]. The handler doesn't keep the
 * track live: once the track closes, finished or not, it goes on serving the groups below where the
 * track ended until then.
 */
fun TrackRequests.requestedFills(): Flow<Fill> = pull({ cancel() }) { requestedFill() }

/**
 * Stream of broadcasts requested beneath a claim, ending once the claim is retracted or the origin
 * closes. Ending the collection early leaves the claim advertised; cancelling it while it waits
 * retracts the claim, matching every binding.
 */
fun Claim.requestedBroadcasts(): Flow<BroadcastRequest> = pull {
    try {
        requested()
    } catch (e: CancellationException) {
        cancel()
        throw e
    }
}

/** Stream of timestamped raw frames within a group. */
fun GroupConsumer.frames(): Flow<Frame> = pull({ cancel() }) { readFrame() }

/** Stream of a metadata subscription's groups in arrival order, as `recvGroup` returns them. */
fun MetaConsumer.groupsAsArrived(): Flow<MetaGroup> = pull({ cancel() }) { recvGroup() }

/** Stream of frame headers within a metadata group. */
fun MetaGroup.headers(): Flow<FrameHeader> = pull({ cancel() }) { nextHeader() }

/**
 * Stream of announce events, as `announced(config).updates()`.
 *
 * Collect it once: the handle is cancelled when collection ends, however it ends.
 */
fun AnnounceConsumer.updates(): Flow<AnnounceEvent> = pull({ cancel() }) { next() }

/**
 * The session's grant, as `grants().updates()`: the current one, then each change, null while there
 * is none.
 *
 * Collect it once: the consumer is cancelled when collection ends, however it ends. Completes when
 * the session shuts down, and throws its close reason otherwise.
 */
fun GrantConsumer.updates(): Flow<Grant?> = updates(::grant, ::changed, ::cancel)

/**
 * Emit the current token status and changes until shutdown. Ending collection cancels the watch.
 */
fun TokenWatch.updates(): Flow<TokenStatus> =
    pull({ cancel() }) {
        try {
            next()
        } catch (e: MoqException) {
            if (e.isShutdown) null else throw e
        }
    }

private fun <T> updates(current: () -> T, changed: suspend () -> T, cancel: () -> Unit): Flow<T> =
    flow {
            emit(current())
            while (true) {
                currentCoroutineContext().ensureActive()
                val value =
                    try {
                        changed()
                    } catch (e: MoqException) {
                        if (e.isShutdown) break
                        throw e
                    }
                emit(value)
            }
        }
        .onCompletion { cancel() }

/** Emits [next] until it returns null, checking for cancellation before each pull. */
internal fun <T : Any> pull(next: suspend () -> T?): Flow<T> = flow {
    while (true) {
        currentCoroutineContext().ensureActive()
        emit(next() ?: break)
    }
}

/**
 * [pull], calling [cancel] when collection ends, however it ends, so the native handle wakes a
 * pending [next] and releases the stream. Collect it once.
 */
internal fun <T : Any> pull(cancel: () -> Unit, next: suspend () -> T?): Flow<T> =
    pull(next).onCompletion { cancel() }

/** Stream of datagram tracks requested by consumers, ending once the broadcast closes. */
fun DatagramRequests.requestedDatagrams(): Flow<DatagramRequest> =
    pull({ cancel() }) { requested() }
