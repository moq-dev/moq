/**
 * The browser reader: one WebTransport session to the relay, subscribed to every track of the
 * broadcast at its tier's priority, reading each group's frames as they arrive.
 *
 * The driver calls {@link Window.subscribe} first, publishes once it resolves, then waits for
 * {@link Window.drained} before checking explicit fetches with {@link Window.report}.
 *
 * @module
 */
import * as Moq from "@moq/net";
import type { Plan, Received, Report, Track } from "./plan.ts";

declare global {
	interface Window {
		/** Dial `plan.url` and subscribe to every track, resolving once each subscription is live. */
		subscribe(plan: Plan): Promise<void>;
		/** Resolve when all live reads have ended. */
		drained(): Promise<void>;
		/** Fetch interrupted groups on lite-07 and close the session. */
		report(): Promise<Report>;
		/** What each subscription still reading has read so far. */
		pending(): Received[];
	}
}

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
	const reading = Promise.all(plan.tracks.map((track, i) => read(track, subscribers[i], started)));
	window.drained = async () => {
		await reading;
	};
	window.report = async () => {
		const tracks = await reading;
		// A one-shot fetch can itself lose credit to live traffic. Once the live reads
		// drain, check each interrupted group independently, one fetch at a time per track.
		if (plan.version === "moq-lite-07") {
			await Promise.all(
				tracks.map(async (track, i) => {
					for (const entry of track.groups) {
						if (entry.error === undefined) continue;
						const frames: string[] = [];
						try {
							const group = await consumers[i].fetchGroup(BigInt(entry.sequence));
							await readFrames(group, frames);
							entry.fetched = frames;
						} catch (err) {
							entry.fetched = String(err);
						}
					}
				}),
			);
		}
		const closed = connection.closed;
		await connection.close();
		return { version: connection.version, tracks, closed: String((await closed) ?? "") || null };
	};
};

window.pending = () => progress.filter((received) => received.at === undefined);

// Read every group the subscription hands out until it ends. Frames are read concurrently with
// the next group, since a group waiting on its frames must not hold back the groups after it.
// Only the original handle may continue a preempted group.
async function read(track: Track, subscriber: Moq.Track.Subscriber, started: number): Promise<Received> {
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
						await readFrames(group, entry.frames);
						entry.at = performance.now() - started;
					} catch (err) {
						entry.error = String(err);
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

async function readFrames(group: Moq.Group.Consumer, frames: string[]) {
	const decoder = new TextDecoder();
	for (;;) {
		const frame = await group.readFrame();
		if (!frame) return;
		frames.push(decoder.decode(frame.payload));
	}
}
