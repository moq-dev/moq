/**
 * The browser reader: one WebTransport session to the relay, subscribed to every track of the
 * broadcast at its tier's priority, reading each group's frames as they arrive.
 *
 * The driver calls {@link Window.subscribe} first, publishes once it resolves, then waits on
 * {@link Window.report} for every subscription to end.
 *
 * @module
 */
import * as Moq from "@moq/net";
import type { Plan, Received, Report, Track } from "./plan.ts";

declare global {
	interface Window {
		/** Dial `plan.url` and subscribe to every track, resolving once each subscription is live. */
		subscribe(plan: Plan): Promise<void>;
		/** Resolve once every subscription ended, with what each one read. */
		report(): Promise<Report>;
		/** What each subscription still reading has read so far. */
		pending(): Received[];
	}
}

let reading: Promise<Report> | undefined;
// Each subscription's reads so far, filled in as they happen.
const progress: Received[] = [];

window.subscribe = async (plan) => {
	const origin = new Moq.Origin.Producer();
	const connection = await Moq.Connection.connect({
		url: new URL(plan.url),
		versions: [plan.version],
		consume: origin,
		// The browser's own stream cap is the point, and only WebTransport has one.
		websocket: { enabled: false },
	});
	const request = origin.request(Moq.Path.from(plan.broadcast));
	const active = await request.broadcast();

	const consumers = plan.tracks.map((track) => active.track(track.name));
	const subscribers = plan.tracks.map((track, i) =>
		consumers[i].subscribe({
			ranges: [
				{
					start: {
						live: {
							min: Moq.Clock.Duration.millis(track.budget),
							max: Moq.Clock.Duration.millis(track.budget),
						},
					},
					priority: track.priority,
				},
			],
		}),
	);
	// Each subscription is a stream the browser opens; its info arrives once the relay answers.
	await Promise.all(subscribers.map((subscriber) => subscriber.info()));

	const started = performance.now();
	reading = (async () => {
		const tracks = await Promise.all(
			plan.tracks.map((track, i) => read(plan, track, consumers[i], subscribers[i], started)),
		);
		const closed = connection.closed;
		await connection.close();
		return { version: connection.version, tracks, closed: String((await closed) ?? "") || null };
	})();
};

window.report = () => {
	if (!reading) throw new Error("subscribe first");
	return reading;
};

window.pending = () => progress.filter((received) => received.at === undefined);

// Read every group the subscription hands out until it ends. Frames are read concurrently with
// the next group, since a group waiting on its frames must not hold back the groups after it. A
// group that ends early for any reason but going stale is fetched, as a reader that still wants
// it would: the relay reset its stream to make room. A fetch is a one-shot subscription whose group
// competes for the same cap. A moq-lite-05/06 copy serves live media alone, so the page leaves such
// a group lost.
async function read(
	plan: Plan,
	track: Track,
	consumer: Moq.Track.Consumer,
	subscriber: Moq.Track.Subscriber,
	started: number,
): Promise<Received> {
	const received: Received = { name: track.name, groups: [], ended: null };
	progress.push(received);
	const frames: Promise<void>[] = [];
	try {
		for (;;) {
			const group = await subscriber.recvGroup();
			if (!group) break;
			const entry: Received["groups"][number] = { sequence: Number(group.start), frames: [] };
			received.groups.push(entry);
			frames.push(
				(async () => {
					try {
						for (;;) {
							const frame = await group
								.readFrame()
								.then((frame) => frame && new TextDecoder().decode(frame.payload));
							if (frame === undefined) break;
							entry.frames.push(frame);
						}
						entry.at = performance.now() - started;
					} catch (err) {
						entry.error = String(err);
						if (err instanceof Moq.Errors.Stream && err.code === Moq.StreamCode.Old) return;
						entry.stopped = true;
						if (plan.fetch) entry.fetched = await fetch(consumer, group.start);
					}
				})(),
			);
		}
	} catch (err) {
		received.ended = String(err);
	}
	await Promise.all(frames);
	received.at = performance.now() - started;
	return received;
}

// Every frame of group `sequence`, fetched whole, or why the fetch failed. A fetch's group
// competes for the same cap, so the relay may reset its stream to make room too (TOO_FAR_BEHIND); a
// reader that still wants the rest of a preempted group asks again, as the draft says.
async function fetch(consumer: Moq.Track.Consumer, sequence: bigint): Promise<string[] | string> {
	for (;;) {
		const frames: string[] = [];
		try {
			const group = await consumer.fetchGroup(sequence);
			for (;;) {
				const frame = await group.readFrame().then((frame) => frame && new TextDecoder().decode(frame.payload));
				if (frame === undefined) return frames;
				frames.push(frame);
			}
		} catch (err) {
			if (err instanceof Moq.Errors.Stream && err.code === Moq.StreamCode.TooFarBehind) continue;
			return `${frames.length} frames, then ${err}`;
		}
	}
}
