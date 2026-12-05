/**
 * Sweep group length and joins for a moq-transport join's Largest Object on a timed track: each
 * join reads the cached live group's last moq-timestamp Object ID, as the IETF publisher's
 * `timedObject` does. Every fourth frame ties its predecessor. `direct` reads a track producer's
 * own subscriber; `routed` reads through an origin's route, as a relay's viewers do. A cost per
 * join that grows with `frames` means a join replays or rederives the whole group.
 *
 * Run with `bun bench/timed-joins.ts`.
 */
import { Duration, yieldNow } from "@moq/clock";
import { Producer as BroadcastProducer } from "../src/broadcast.ts";
import { WireRoute } from "../src/hop.ts";
import * as Identity from "../src/identity.ts";
import { hooks } from "../src/internal.ts";
import { Producer as OriginProducer } from "../src/origin.ts";
import * as Path from "../src/path.ts";
import { Timescale, Timestamp } from "../src/time.ts";
import { Producer, type Subscriber } from "../src/track.ts";
import { wireOf } from "../src/wire.ts";

const reps = 5;
const payload = new Uint8Array(80);
const info = { timescale: Timescale.MILLI, maxAge: Duration.millis(3_600_000) };
const path = Path.from("bench");
let checksum = 0n;

type Setup = { producer: Producer; subscriber: Subscriber; close(): void };

function direct(): Setup {
	const producer = new Producer("video").accept(info);
	const subscriber = producer.subscribe({ ranges: [{}] });
	return { producer, subscriber, close: () => producer.close() };
}

async function routed(): Promise<Setup> {
	const origin = new OriginProducer();
	const source = new BroadcastProducer();
	const handle = wireOf(origin).receive(
		path,
		WireRoute.normalize({ identity: Identity.parse("01900000-0000-7000-8000-000000000001"), cost: 1n }),
	);
	void (async () => {
		for await (const request of handle.requested()) request.serve(source.consume());
	})();
	const request = origin.consume().request(path);
	await yieldNow();
	const broadcast = request.active.peek();
	if (!broadcast) throw new Error("the route did not resolve");
	const producer = source.createTrack("video", info);
	if (!producer) throw new Error("no track");
	const subscriber = broadcast.track("video").subscribe({ ranges: [{}] });
	return {
		producer,
		subscriber,
		close: () => {
			subscriber.close();
			request.close();
			handle.close();
			source.close();
			origin.close();
		},
	};
}

console.log("kind,frames,joins,join_us");
for (const kind of ["direct", "routed"] as const) {
	for (const frames of [16, 256, 4096]) {
		for (const joins of [1, 100]) {
			const setup = kind === "direct" ? direct() : await routed();
			const stamp = (index: number) => Timestamp.fromMillis(1_000 + index - Math.floor(index / 4));
			const group = hooks.createEmpty(setup.producer, 1_000n);
			for (let index = 0; index < frames; index++) group.writeFrame({ payload, timestamp: stamp(index) });
			for (let i = 0; i < 8; i++) await yieldNow();

			const join = () => {
				const largest = hooks.objectLargest(setup.subscriber);
				if (!largest) throw new Error("no Largest Object");
				const id = hooks.cachedTimedId(setup.subscriber, largest.group, largest.frame, Timescale.MILLI);
				if (id === undefined) throw new Error("no timed Object ID");
				checksum += id;
			};
			join();
			let best = Number.POSITIVE_INFINITY;
			for (let rep = 0; rep < reps; rep++) {
				const start = performance.now();
				for (let index = 0; index < joins; index++) join();
				best = Math.min(best, ((performance.now() - start) * 1000) / joins);
			}
			console.log(`${kind},${frames},${joins},${best.toFixed(2)}`);
			group.finish();
			setup.close();
		}
	}
}
if (checksum === 0n) throw new Error("unreachable");
