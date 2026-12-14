import { Container } from "@moq/hang";
import type * as Moq from "@moq/net";
import { Errors as NetError } from "@moq/net";
import { type Effect, type Getter, type GetterInit, getter } from "@moq/signals";

/**
 * Open a media subscription, joining live at its min delay, with its priority and delay on the
 * initial request, and its priority and max on every update. The serving hop starts the live join
 * that far behind the live edge, so a cold join, a replacement, or a fallback arrives with its buffer
 * full rather than replaying the retained backlog. An update keeps each live join's lag and retunes
 * only its max (see `Container.update`): a changed lag resolves again, which would place the join
 * anew and skip media buffered behind it. An `order` is asked on the range too, and an update
 * carries a change of it where the wire can (moq-transport fixes the order at subscribe time).
 *
 * @internal
 */
export function subscribeMedia(
	effect: Effect,
	props: {
		broadcast: Moq.Broadcast.Consumer;
		track: string;
		priority: GetterInit<number>;
		delay: Getter<Container.Delay>;
		/** The group order to ask for, the publisher's default (newest first) when omitted. */
		order?: GetterInit<Moq.Track.Order>;
	},
): Moq.Track.Subscriber | undefined {
	if (effect.get(props.broadcast.closed) !== undefined) return;
	const priority = getter(props.priority);
	const order = props.order === undefined ? undefined : getter(props.order);
	const range = (level: number, order: Moq.Track.Order | undefined): Moq.Track.Range =>
		order === undefined ? { priority: level } : { priority: level, order };
	const subscriber = props.broadcast
		.track(props.track)
		.subscribe(Container.subscription(props.delay.peek(), { ranges: [range(priority.peek(), order?.peek())] }));
	effect.cleanup(() => subscriber.close());

	effect.run((inner) => {
		const asked = {
			ranges: [range(inner.get(priority), order && inner.get(order))],
		};
		const delay = inner.get(props.delay);
		subscriber.update(Container.update(delay, subscriber.subscription.peek() ?? {}, asked));
	});

	return subscriber;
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
