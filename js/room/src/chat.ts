/**
 * Chat over an uncompressed JSON window on `chat`, retaining ten seconds of messages.
 * Sender identity comes from the broadcast, not the payload.
 * @module
 */

import { Duration, type Instant, now } from "@moq/clock";
import * as Json from "@moq/json";
import { type Broadcast, Time, type Timed, type Track } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { expired } from "./flow.ts";

/** Name of the track carrying the chat window. */
export const TRACK = "chat";
/** Delivery priority, below audio and video. */
export const PRIORITY = 10;
/** How long a published message stays in the window. */
export const HISTORY = Duration.secs(10);
/** A batch of retained messages, a live append, or a range of expired or missed messages. */
export type Event = Json.Window.Event<string>;

/** Track settings for the latest chat window, timed in milliseconds since each message is stamped when sent. */
export function info(): Pick<Track.Info, "priority" | "timescale"> {
	return { priority: PRIORITY, timescale: Time.Timescale.MILLI };
}

/** Publishes chat messages and retires them after ten seconds, including while idle. */
export class Producer {
	#track: Track.Producer;
	#producer: Json.Window.Producer<string>;
	#expires = new Signal<Instant[]>([]);
	#signals = new Effect();

	/** Create the chat track on a broadcast. */
	static create(broadcast: Broadcast.Producer): Producer {
		const track = broadcast.createTrack(TRACK, info());
		if (!track) throw new Error(`the track ${TRACK} already exists`);
		return new Producer(track);
	}

	/** Publish a chat window over an existing track. */
	constructor(track: Track.Producer) {
		// Every edit restates the retained window, so a late reader never replays expired records.
		this.#track = track;
		this.#producer = new Json.Window.Producer({ track, ops: false });
		this.#signals.run((effect) => {
			const next = effect.get(this.#expires)[0];
			if (next === undefined) return;
			effect.timer(() => this.expire(), next.since(now()));
		});
	}

	/** Append nonempty text, first retiring messages whose history has elapsed. */
	send(text: string): void {
		if (!text) return;
		this.expire();
		this.#producer.push(text, Json.next(this.#track, Time.Timestamp.fromInstant(now())));
		this.#expires.update((expires) => [...expires, now().saturatingAdd(HISTORY)]);
	}

	/** Retire elapsed messages now; the producer also schedules this automatically. */
	expire(): void {
		const at = now();
		const expires = this.#expires.peek();
		const count = expired(expires, at);
		if (!count) return;
		this.#producer.pop(count, Json.next(this.#track, Time.Timestamp.fromInstant(at)));
		this.#expires.set(expires.slice(count));
	}

	/** Finish the track and cancel expiry timers. */
	close(): void {
		this.#signals.close();
		this.#producer.finish();
	}
}

function isMessage(value: unknown): value is string {
	return typeof value === "string";
}

/** Reads changes to a participant's retained chat window. */
export class Consumer {
	#consumer: Json.Window.Consumer<unknown>;

	/**
	 * Subscribe to the newest retained window on a broadcast: the default subscription joins at the
	 * latest group, so older windows are never replayed.
	 */
	static subscribe(broadcast: Broadcast.Consumer): Consumer {
		return new Consumer(broadcast.track(TRACK));
	}

	/** Read window changes from a track, starting where the ranges of `subscription` place it. */
	constructor(track: Track.Consumer, subscription?: Track.Subscription) {
		this.#consumer = new Json.Window.Consumer({ track, subscription });
	}

	/**
	 * Return the next window change and when its frame was sent, or undefined on clean completion;
	 * failures throw. A message first seen in a later window's header carries that header's time.
	 */
	async next(): Promise<Timed<Event> | undefined> {
		const next = await this.#consumer.next();
		if (!next) return undefined;
		const { value: event, at } = next;
		if ("checkpoint" in event) {
			const { index, records } = event.checkpoint;
			if (!records.every(isMessage)) throw new Error("chat record must be a string");
			return { value: { checkpoint: { index, records } }, at };
		}
		if ("push" in event) {
			if (!isMessage(event.push.value)) throw new Error("chat record must be a string");
			return { value: { push: { index: event.push.index, value: event.push.value } }, at };
		}
		return { value: event, at };
	}

	/** Cancel the subscription and release buffered records. */
	close(): void {
		this.#consumer.close();
	}
}
