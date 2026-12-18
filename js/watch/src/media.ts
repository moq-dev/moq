import { Duration } from "@moq/clock";
import { Container } from "@moq/hang";
import type * as Moq from "@moq/net";
import { Errors as NetError, Time } from "@moq/net";
import { type Effect, type Getter, type GetterInit, getter } from "@moq/signals";
import type { Broadcast } from "./broadcast.ts";
import type { Origin, Sync } from "./sync.ts";

// A direct broadcast is lazy. Its first verdict may arrive on any media
// subscription, even after the catalog finished or when it was supplied locally.
// Key by the individual consumer handle, never by a shared path or session.
type Refused = (track: string, error: Error) => void;
const verdicts = new WeakMap<Moq.Broadcast.Consumer, Refused>();

function reportRefusal(
	signal: AbortSignal,
	props: { broadcast: Moq.Broadcast.Consumer; track: string },
	error: unknown,
) {
	if (signal.aborted || !(error instanceof Error) || NetError.retry(error) === NetError.Retry.Same) return;
	verdicts.get(props.broadcast)?.(props.track, error);
}

/** @internal */
export function watchDirect(effect: Effect, consumer: Moq.Broadcast.Consumer, refused: Refused) {
	verdicts.set(consumer, refused);
	effect.cleanup(() => verdicts.delete(consumer));
}

/**
 * Open a media subscription at a fixed time or join live at its min delay. Once a seek
 * delivers its first group, keep that placement and apply live expiry there.
 * Updates keep a live join's lag and retune its max, priority, and order where supported.
 * Changing the lag would place the join anew and skip media buffered behind it.
 *
 * @internal
 */
export function subscribeMedia(
	effect: Effect,
	props: {
		broadcast: Moq.Broadcast.Consumer;
		track: string;
		/** The group containing this time in the track's timescale, when known. */
		seek?: { time: bigint; group: Getter<bigint | undefined> };
		priority: GetterInit<number>;
		delay: Getter<Container.Delay>;
		/** The group order to ask for, the publisher's default (newest first) when omitted. */
		order?: GetterInit<Moq.Track.Order>;
	},
): Moq.Track.Subscriber | undefined {
	if (effect.get(props.broadcast.closed) !== undefined) return;
	const priority = getter(props.priority);
	const order = props.order === undefined ? undefined : getter(props.order);
	const initial = { priority: priority.peek(), order: order?.peek(), start: props.seek?.time };
	const subscriber = props.broadcast
		.track(props.track)
		.subscribe(Container.subscription(props.delay.peek(), { ranges: [initial] }));
	effect.cleanup(() => subscriber.close());
	if (verdicts.has(props.broadcast)) {
		const signal = effect.abort;
		void subscriber.closed.then((error) => reportRefusal(signal, props, error));
	}

	effect.run((inner) => {
		// A time start has no expiry. Once resolved, name its group as an already placed
		// live join so even a zero max can shed stale groups without seeking again.
		const group = props.seek && inner.get(props.seek.group);
		const start = group === undefined ? props.seek?.time : undefined;
		const asked: Moq.Track.Subscription = {
			ranges: [{ priority: inner.get(priority), order: order && inner.get(order), start }],
			placed: group === undefined ? undefined : new Map([[0, group]]),
		};
		const delay = inner.get(props.delay);
		subscriber.update(Container.update(delay, subscriber.subscription.peek() ?? {}, asked));
	});

	return subscriber;
}

/** A media time in a track's timescale, rounded down. @internal */
export function ticksAt(at: Duration, timescale: Time.Timescale): bigint {
	return BigInt(Time.floorAt(Time.Timestamp.fromMicros(at.asMicros()), timescale));
}

/**
 * Whether DVR media still waits for a selection made from the catalog read at the sync's origin, so a
 * seek never subscribes a track, or a track's config, named by the catalog it left. The selection
 * carries the origin of the catalog it came from, which signals compare by value, so unrelated catalog
 * edits never rerun media. Media holds its picture meanwhile.
 * @internal
 */
export function resolving(effect: Effect, sync: Sync, broadcast: Broadcast, selected: Getter<Origin | undefined>) {
	if (effect.get(sync.mode) !== "dvr" || effect.get(broadcast.in.sync) !== sync) return false;
	if (!effect.get(broadcast.out.active)) return false;
	return effect.get(selected)?.id !== effect.get(sync.origin).id;
}

/**
 * A catalog snapshot a decoder has nothing to start from, and why: `finished` when the rendition it
 * selected there ended empty, rather than none being selected.
 * @internal
 */
export type Exhausted = { snapshot: number; finished: boolean };

/** A bounded history read of a media track, from the playhead. @internal */
export async function subscribeDvr(
	effect: Effect,
	sync: Sync,
	props: {
		broadcast: Moq.Broadcast.Consumer;
		track: string;
		priority: GetterInit<number>;
		/** How far before the playhead to read, for a codec to converge on. */
		preroll?: Duration;
	},
) {
	// A rendition switch continues at the playhead. Before anything anchored it, read from the origin.
	const playhead = sync.now() ?? sync.origin.peek().start;
	const track = props.broadcast.track(props.track);
	const signal = effect.abort;
	const { timescale } = await track.info({ signal }).catch((error: unknown) => {
		reportRefusal(signal, props, error);
		throw error;
	});
	if (!timescale) throw new Error("DVR playback requires timed tracks");
	signal.throwIfAborted();
	const start = playhead.saturatingSub(props.preroll ?? Duration.ZERO);
	const { sub, open, next } = historyWindow(effect, sync, track, { timescale, start, priority: props.priority });
	if (verdicts.has(props.broadcast)) {
		void sub.closed.then((error) => reportRefusal(signal, props, error));
	}
	return { sub, refill: { open, next }, playhead };
}

/**
 * Read a timed track oldest first from the group containing `start`, a window of the sync's max
 * delay at a time. A drained window resumes on the same ordered cursor once `next` widens it.
 * @internal
 */
export function historyWindow(
	effect: Effect,
	sync: Sync,
	track: Moq.Track.Consumer,
	props: { timescale: Time.Timescale; start: Duration; priority: GetterInit<number> },
) {
	const { timescale } = props;
	// Captured once: a rerun of the effect swaps in a fresh signal, which this read must not see.
	const signal = effect.abort;
	const ticks = (at: Duration) => ticksAt(at, timescale);
	const priority = getter(props.priority);
	const start = ticks(props.start);
	const width = () => ticks(sync.out.maxDelay.peek()) || 1n;
	let end = start + width();
	const options = (): Moq.Track.Subscription => ({
		ranges: [{ start, end, priority: priority.peek(), order: "ascending" }],
	});
	const sub = track.subscribe(options());
	effect.cleanup(() => sub.close());
	effect.cleanup(priority.subscribe(() => sub.update(options())));

	// A declared end can precede delivery. It only ends the read once that range drains.
	let final: bigint | undefined;
	const finished = sub.finished().then(({ group, frame }) => {
		final = frame === 0 ? group : group + 1n;
	});
	// A read error also rejects finished. Surface it on the read path.
	void finished.catch(() => {});

	// A probe may overshoot a long pruned prefix. Narrow it as soon as the
	// ordered reader sees the opening, before pulling more groups from it.
	let opened = false;
	/** Note the first group read since the window last probed, by its start. */
	const open = (group: bigint) => {
		if (opened) return;
		opened = true;
		const target = (group > start ? group : start) + width();
		if (target === end) return;
		end = target;
		sub.update(options());
	};
	/**
	 * Widen a drained window, or return false at the track end or once `wait` aborts. With `media`
	 * read, wait for the playhead to approach the window's end; without, probe further ahead at once.
	 */
	const next = async (media: boolean, wait = signal) => {
		if (signal.aborted) return false;
		if (sub.closed.peek() !== undefined) await finished;
		if (final !== undefined && end + 1n >= final) return false;
		const window = width();
		if (!media) {
			// No usable floor or only discontinuity markers: double the search
			// horizon so even a long pruned prefix takes logarithmic round trips.
			opened = false;
			const floor = sub.floor();
			end = floor !== undefined && floor > end ? floor + window : end + (end - start);
			if (final !== undefined && end >= final) end = final - 1n;
		} else {
			// Leave half a window for delivery. A pause parks this wait with the frames.
			const due = new Time.Timestamp(Number(end - window / 2n), timescale);
			if (!(await sync.waitForWindow(Duration.micros(due.asMicros()), wait))) return false;
			end = ticks(sync.now() ?? Duration.ZERO) + window;
		}
		sub.update(options());
		return true;
	};
	return { sub, open, next };
}

/**
 * The group order a media subscription asks for: oldest first when buffered, which wants its whole
 * window from the start, and newest first when live, which skips a backlog after a stall.
 * @internal
 */
export function mediaOrder(buffered: boolean): Moq.Track.Order {
	return buffered ? "ascending" : "descending";
}

/** A container read, or the publisher finishing the track once every read is delivered. @internal */
export type MediaRead = Container.Read | { kind: "finish" };

/**
 * Read the next media item. Undefined once the subscription is reset or `signal`, the reader's
 * owner, closed it: either way nothing says the media ended.
 * @internal
 */
export async function nextMedia(consumer: Container.Consumer, signal: AbortSignal): Promise<MediaRead | undefined> {
	try {
		const read = await consumer.next();
		// A reader only reads as finished on its own when the publisher finished the track cleanly.
		if (read || signal.aborted) return read;
		return { kind: "finish" };
	} catch (err) {
		if (!(err instanceof NetError.Stream)) throw err;
		// The subscription is over, even when other tracks on the session are still live.
		console.debug("media subscription ended", err);
		return undefined;
	}
}

/** The source a fatal decode failure belongs to. @internal */
export interface Failure {
	/** The catalog broadcast's identity. */
	broadcast: unknown;
	/** The identity of the broadcast the rendition reads. */
	media: unknown;
	track: string;
	identity: string;
}

/**
 * Whether the selection moved off a failed source. A rendition that is only unavailable (muted by
 * its publisher, or its broadcast override offline) keeps the failure, so it is not retried.
 *
 * @internal
 */
export function failureMoved(failure: Failure, selection: Partial<Failure>): boolean {
	if (selection.broadcast !== failure.broadcast) return true;
	if (selection.track === undefined || selection.identity === undefined) return false;
	if (selection.track !== failure.track || selection.identity !== failure.identity) return true;
	return selection.media !== undefined && selection.media !== failure.media;
}
