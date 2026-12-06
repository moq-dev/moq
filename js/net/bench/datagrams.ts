/** Sweep datagram tracks x readers, live and draining a burst, with a stalled reader sharing each bounded buffer. */
import { Manual } from "@moq/clock/test";
import { Producer } from "../src/datagram.ts";
import { Timestamp } from "../src/time.ts";

// Every track captures this frozen clock, so a slow row measures its cost rather than expiring
// the datagrams its readers have yet to read.
new Manual().install();

const payload = new Uint8Array(1024);
async function measure(tracks: number, readers: number): Promise<{ join: number; delivery: number }> {
	const joining = performance.now();
	const producers = Array.from({ length: tracks }, () => new Producer("bench", {}));
	const consumers = producers.map((producer) => Array.from({ length: readers }, () => producer.consume()));
	const stalled = producers.map((producer) => producer.consume());
	const join = ((performance.now() - joining) * 1e6) / (tracks * (readers + 1));
	const start = performance.now();
	for (let i = 0; i < 256; i++) {
		for (const [index, producer] of producers.entries()) {
			// A scale-less datagram's timestamp is its bare key.
			producer.write({ timestamp: Timestamp.unscaled(i), payload });
			for (const consumer of consumers[index]) {
				if ((await consumer.recv())?.timestamp.value !== i) throw new Error("missing datagram");
			}
		}
	}
	const elapsed = performance.now() - start;
	for (const producer of producers) producer.finish();
	for (const row of consumers) for (const consumer of row) consumer.close();
	for (const consumer of stalled) consumer.close();
	return { join, delivery: (elapsed * 1e6) / (tracks * readers * 256) };
}

// The most empty datagrams the byte bound holds (212,992 / 64): a writer's burst ahead of its readers.
const BURST = 3328;
const empty = new Uint8Array(0);
async function burst(tracks: number, readers: number): Promise<number> {
	const producers = Array.from({ length: tracks }, () => new Producer("bench", {}));
	const consumers = producers.map((producer) => Array.from({ length: readers }, () => producer.consume()));
	const start = performance.now();
	for (const producer of producers)
		for (let i = 0; i < BURST; i++) producer.write({ timestamp: Timestamp.unscaled(i), payload: empty });
	// Every track full, drained round-robin, so each track's last reader releases one datagram per read.
	for (let i = 0; i < BURST; i++)
		for (const row of consumers)
			for (const consumer of row)
				if ((await consumer.recv())?.timestamp.value !== i) throw new Error("missing datagram");
	const elapsed = performance.now() - start;
	for (const producer of producers) producer.finish();
	for (const row of consumers) for (const consumer of row) consumer.close();
	return (elapsed * 1e6) / (tracks * readers * BURST);
}
await measure(4, 4);
console.log("tracks,readers,ns_per_join,ns_per_delivery,ns_per_burst_delivery");
for (const tracks of [1, 16, 64])
	for (const readers of [1, 16, 64]) {
		const runs = [];
		for (let run = 0; run < 3; run++) runs.push(await measure(tracks, readers));
		runs.sort((a, b) => a.delivery - b.delivery);
		const bursts = [];
		for (let run = 0; run < 3; run++) bursts.push(await burst(tracks, readers));
		bursts.sort((a, b) => a - b);
		console.log(
			`${tracks},${readers},${runs[1].join.toFixed(1)},${runs[1].delivery.toFixed(1)},${bursts[1].toFixed(1)}`,
		);
	}
