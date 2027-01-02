import { Duration } from "@moq/clock";
import { Container } from "@moq/hang";
import type * as Moq from "@moq/net";
import { Errors as NetError, Time } from "@moq/net";
import { type Effect, type Getter, type GetterInit, getter } from "@moq/signals";
import type { BroadcastReader } from "./broadcast.ts";
import type { Origin, Sync } from "./sync.ts";

/**
 * How long the subscription of a reader at `delay` keeps a group: `join` reaches its min delay and the
 * headroom to fetch it, `caught` is that or its max until it catches up with the join, and `settled`
 * is its max alone. Zero stays zero, the latest group, since a player at the live edge buffers nothing.
 */
function budgets(delay: Container.Delay, warmup: Duration): Record<"join" | "caught" | "settled", Duration | null> {
	const settled = delay.max === null ? null : (delay.max ?? Duration.ZERO).add(warmup);
	if ((delay.min ?? null) === null) return { join: settled, caught: settled, settled };
	const stated = delay.min ?? Duration.ZERO;
	const min = delay.max === null ? stated : stated.min(delay.max ?? Duration.ZERO);
	const join = (min.isZero() ? min : min.add(Container.HEADROOM)).add(warmup);
	return { join, caught: settled === null ? null : settled.max(join), settled };
}

/** Whether `max` keeps a group longer than `held`, `null` being no limit. */
function widens(max: Duration | null, held: Duration | null): boolean {
	return held !== null && (max === null || max.gt(held));
}

/**
 * Open a media subscription at a fixed time, or live within reach of its min delay. The delay is the
 * reader's own: the subscription asks for no min, and keeps groups the headroom longer than the
 * reader does until it catches up with the join, since the group it starts on is already that old as
 * it is asked for.
 *
 * Once `place` names the group the reader started on, a seek and a max raised past the one asked are
 * placed there, so live expiry applies without the subscription reaching back for groups the reader passed.
 * Updates otherwise keep a join where it started and retune its max, priority, and order.
 *
 * @internal
 */
export function subscribeMedia(
	effect: Effect,
	props: {
		broadcast: Moq.Broadcast.Consumer;
		track: string;
		/** Start at the group containing this time in the track's timescale rather than live. */
		seek?: bigint;
		/** Where the reader stands: see {@link Container.Consumer.place}. */
		place?: Getter<Container.Place | undefined>;
		priority: GetterInit<number>;
		delay: Getter<Container.Delay>;
		/** How much further back than its delay the reader starts and reads. */
		warmup?: GetterInit<Duration>;
		/** The group order to ask for, the publisher's default (newest first) when omitted. */
		order?: GetterInit<Moq.Track.Order>;
	},
): Moq.Track.Subscriber | undefined {
	// Do not open a subscription on an already-closed handle, and do not tear down an
	// active reader when the broadcast closes later so buffered lookahead can finish draining.
	if (props.broadcast.closed.peek() !== undefined) return;
	const { seek } = props;
	const priority = getter(props.priority);
	const warmup = getter(props.warmup ?? Duration.ZERO);
	const order = props.order === undefined ? undefined : getter(props.order);
	// A join placed at a group stays there: taking it back would resolve it anew.
	let held: bigint | undefined;
	// The max the subscription carries, once it is asked.
	let carried: Duration | null | undefined;
	const asked = (
		place: Container.Place | undefined,
		delay: Container.Delay,
		warmup: Duration,
		range: Moq.Track.Range,
	): { delay: Container.Delay; subscription: Moq.Track.Subscription } => {
		const { join, caught, settled } = budgets(delay, warmup);
		const max = !place ? join : place.settled ? settled : caught;
		if (place && (seek !== undefined || widens(max, carried === undefined ? join : carried))) held ??= place.group;
		carried = max;
		// A time start has no expiry, so it stays one only until its group is known.
		const start = held === undefined ? seek : undefined;
		return {
			delay: { max },
			subscription: {
				ranges: [{ ...range, start }],
				placed: held === undefined ? undefined : new Map([[0, held]]),
			},
		};
	};
	const initial = asked(props.place?.peek(), props.delay.peek(), warmup.peek(), {
		priority: priority.peek(),
		order: order?.peek(),
	});
	const subscriber = props.broadcast
		.track(props.track)
		.subscribe(Container.subscription(initial.delay, initial.subscription));
	effect.cleanup(() => subscriber.close());
	effect.run((inner) => {
		const { delay, subscription } = asked(
			props.place && inner.get(props.place),
			inner.get(props.delay),
			inner.get(warmup),
			{ priority: inner.get(priority), order: order && inner.get(order) },
		);
		subscriber.update(Container.update(delay, subscriber.subscription.peek() ?? {}, subscription));
	});

	return subscriber;
}

/** A media time in a track's timescale, rounded down. @internal */
export function ticksAt(at: Duration, timescale: Time.Timescale): bigint {
	return BigInt(Time.floorAt(Time.Timestamp.fromMicros(at.asMicros()), timescale));
}

/**
 * Whether media still waits for a selection made from `broadcast`'s own catalog, in DVR the one read at
 * the sync's origin, so a seek or a switch of broadcast never subscribes a track, or a track's config,
 * named by the catalog it left. The selection carries the broadcast and origin of the catalog it came
 * from, which signals compare by value, so unrelated catalog edits never rerun media. Media holds its
 * picture meanwhile.
 * @internal
 */
export function resolving(
	effect: Effect,
	sync: Sync,
	broadcast: BroadcastReader,
	from: Getter<BroadcastReader | undefined>,
	origin: Getter<Origin | undefined>,
): boolean {
	if (!effect.get(broadcast.out.active)) return false;
	if (effect.get(broadcast.sync) !== sync) return false;
	if (effect.get(from) !== broadcast) return true;
	if (effect.get(sync.mode) !== "dvr") return false;
	return effect.get(origin)?.id !== effect.get(sync.origin).id;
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
	const { timescale } = await track.info({ signal });
	if (!timescale) throw new Error("DVR playback requires timed tracks");
	signal.throwIfAborted();
	const start = playhead.saturatingSub(props.preroll ?? Duration.ZERO);
	const { sub, open, next } = historyWindow(effect, sync, track, { timescale, start, priority: props.priority });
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
	// Wait for the playhead to come within half a window of the end, which leaves the rest for delivery. A
	// pause parks this wait with the frames, and a faster playhead's wider window brings it forward.
	const approach = async (wait: AbortSignal): Promise<boolean> => {
		while (!wait.aborted) {
			const resized = new AbortController();
			const stop = () => resized.abort();
			wait.addEventListener("abort", stop);
			const dispose = sync.out.maxDelay.subscribe(stop);
			try {
				const half = width() / 2n;
				const due = new Time.Timestamp(Number(end > half ? end - half : 0n), timescale);
				if (await sync.waitForWindow(Duration.micros(due.asMicros()), resized.signal)) return true;
			} finally {
				dispose();
				wait.removeEventListener("abort", stop);
			}
			// The clock restarted under this read, rather than the window growing.
			if (!resized.signal.aborted) return false;
		}
		return false;
	};
	/**
	 * Widen a drained window, or return false at the track end or once `wait` aborts. With `media`
	 * read, wait for the playhead to approach the window's end; without, probe further ahead at once.
	 */
	const next = async (media: boolean, wait = signal) => {
		if (signal.aborted) return false;
		if (sub.closed.peek() !== undefined) await finished;
		if (final !== undefined && end + 1n >= final) return false;
		if (!media) {
			const window = width();
			// No usable floor or only discontinuity markers: double the search
			// horizon so even a long pruned prefix takes logarithmic round trips.
			opened = false;
			const floor = sub.floor();
			end = floor !== undefined && floor > end ? floor + window : end + (end - start);
			if (final !== undefined && end >= final) end = final - 1n;
		} else {
			if (!(await approach(wait))) return false;
			end = ticks(sync.now() ?? Duration.ZERO) + width();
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
		if (!(err instanceof NetError.Stream || err instanceof NetError.Dropped)) throw err;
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
