/**
 * The recorder page: subscribes to a broadcast's audio and stamps each frame as it comes off its
 * group's stream, which is where the player's container consumer receives it.
 *
 * Built on the same transport, container and codec-duration readers, so it records the path a viewer's
 * player takes (a WebTransport session in Chromium, every group on its own stream) without a debug
 * hook in the player. It reads groups the way `Container.Consumer` does, concurrently and decoded
 * with the same format, but stamps them before the consumer's in-order delivery: a group the
 * consumer holds back waiting for a missing one, or skips for age, is a decision the replay makes
 * again at its own delay, and baking one in would censor the trace.
 *
 *     ?url=https://cdn.moq.dev/demo&broadcast=bbb.hang
 *
 * `record.ts` drains it through `globalThis.recorder`.
 *
 * @module
 */

import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Moq from "@moq/net";
import { race } from "@moq/signals";
import { format, joined, arrivals as readArrivals } from "./capture.ts";
import type { Arrival } from "./schema.ts";

/** How far back the relay may serve a group. Long, so a late group is recorded rather than dropped. */
const MAX_DELAY = Duration.millis(10_000);

/** What the recorder has, until the driver drains it. */
export type Recorder = {
	/** Each milestone wakes on failure too, so the driver can report the cause immediately. */
	subscribed: Promise<void>;
	firstArrival: Promise<void>;
	/** Arrivals since the last drain, `at` on this page's `performance.now()`. */
	drain(): Arrival[];
	/** The session and rendition, once subscribed. */
	info():
		| { transport: string; rtt: number | null; largest: number | undefined; config: Catalog.AudioConfig }
		| undefined;
	/** The failure that stopped recording, if one did. */
	error(): string | undefined;
};

declare global {
	var recorder: Recorder;
}

const params = new URLSearchParams(location.search);
const required = (name: string): string => {
	const value = params.get(name);
	if (!value) throw new Error(`missing ?${name}`);
	return value;
};

const arrivals: Arrival[] = [];
const subscribed = Promise.withResolvers<void>();
const firstArrival = Promise.withResolvers<void>();
let info: ReturnType<Recorder["info"]>;
let failure: string | undefined;
const fail = (err: unknown) => {
	failure ??= err instanceof Error ? err.message : String(err);
	subscribed.resolve();
	firstArrival.resolve();
	console.error("recorder:", failure);
};

globalThis.recorder = {
	subscribed: subscribed.promise,
	firstArrival: firstArrival.promise,
	drain: () => arrivals.splice(0, arrivals.length),
	info: () => info,
	error: () => failure,
};

async function record(): Promise<void> {
	const origin = new Moq.Origin.Producer();
	const connection = await Moq.Connection.connect({ url: new URL(required("url")), consume: origin });

	let rtt: number | null = null;
	let largest: number | undefined;
	connection.probe.subscribe((probe) => {
		if (probe.rtt === undefined) return;
		const sample = probe.rtt.asMillis();
		rtt = rtt === null ? sample : Math.min(rtt, sample);
	});

	// A local catalog can exist before the relay sees the publisher. Follow through that gap.
	const request = origin.follow(Moq.Path.from(required("broadcast")));
	let broadcast = request.active.peek();
	while (!broadcast) {
		await race([request.active.changed(), request.closed, connection.closed]);
		const ended = connection.closed.peek();
		if (ended !== undefined) throw ended ?? new Error("session closed before announcement");
		const closed = request.closed.peek();
		if (closed !== undefined) throw closed ?? new Error("broadcast follower closed");
		broadcast = request.active.peek();
	}

	let root: Catalog.Root | undefined;
	for await (const { value: update } of Catalog.watch(broadcast)) {
		if (Object.keys(update.audio?.renditions ?? {}).length > 0) {
			root = update;
			break;
		}
	}
	// Every recorded broadcast carries one audio rendition, so the first is the one a player picks.
	const [name, config] = Object.entries(root?.audio?.renditions ?? {})[0] ?? [];
	if (!name || !config) throw new Error("the catalog ended without an audio rendition");

	const decoder = format(config);
	const track = broadcast.track(name).subscribe({
		ranges: [{ start: { live: { min: null, max: MAX_DELAY } }, priority: Catalog.PRIORITY.audio }],
	});
	info = {
		transport: connection.transport,
		get rtt() {
			return rtt;
		},
		get largest() {
			return largest;
		},
		config,
	};
	subscribed.resolve();
	const tuned = Promise.withResolvers<void>();
	joined(track, tuned.promise)
		.then((n) => {
			largest = n;
		})
		.catch(fail);

	for (;;) {
		const group = await track.recvGroup();
		if (!group) throw new Error("the track ended");
		tuned.resolve();
		(async () => {
			for await (const arrival of readArrivals(group, { decoder, config })) {
				arrivals.push(arrival);
				firstArrival.resolve();
			}
		})().catch(fail);
	}
}

record().catch(fail);
