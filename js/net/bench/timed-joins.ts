/**
 * Sweep group length and joins for a moq-transport join's Largest Object on a timed track: each
 * join reads the cached live group's last moq-timestamp Object ID, as the IETF publisher's
 * `timedObject` does. Every fourth frame ties its predecessor. A cost per join that grows with
 * `frames` means a join replays or rederives the whole group.
 *
 * Run with `bun bench/timed-joins.ts`.
 */
import { Duration } from "@moq/clock";
import { hooks } from "../src/internal.ts";
import { Timescale, Timestamp } from "../src/time.ts";
import { Producer } from "../src/track.ts";

const reps = 5;
const payload = new Uint8Array(80);
let checksum = 0n;

console.log("frames,joins,join_us");
for (const frames of [16, 256, 4096]) {
	for (const joins of [1, 100]) {
		const producer = new Producer("bench").accept({
			timescale: Timescale.MILLI,
			maxAge: Duration.millis(3_600_000),
		});
		const subscriber = producer.subscribe({ ranges: [{}] });
		const stamp = (index: number) => Timestamp.fromMillis(1_000 + index - Math.floor(index / 4));
		const group = hooks.createEmpty(producer, 1_000n);
		for (let index = 0; index < frames; index++) group.writeFrame({ payload, timestamp: stamp(index) });

		const join = () => {
			const largest = hooks.objectLargest(subscriber);
			if (!largest) throw new Error("no Largest Object");
			const id = hooks.cachedTimedId(subscriber, largest.group, largest.frame, Timescale.MILLI);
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
		console.log(`${frames},${joins},${best.toFixed(2)}`);
		group.finish();
		subscriber.close();
		producer.close();
	}
}
if (checksum === 0n) throw new Error("unreachable");
