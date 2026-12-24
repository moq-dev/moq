/** Sweep retained groups, held groups and subscribers for one group published through a track and received. */

import { Duration } from "@moq/clock";
import { DEFAULT_EXPIRY } from "../src/cache.ts";
import type { Consumer as GroupConsumer, Producer as GroupProducer } from "../src/group.ts";
import { hooks } from "../src/internal.ts";
import { Timescale, Timestamp } from "../src/time.ts";
import { Producer, type Subscriber } from "../src/track.ts";
import { GivenUp } from "../src/util/given_up.ts";

const retainedCounts = [25, 100, 400, 1500];
const subscriberCounts = [1, 4, 16];
const heldCounts = [1, 4, 16, 64];
// What each subscriber does with the oldest groups while newer ones arrive. `evict` holds none, and
// slides the cache window so each arrival evicts the oldest group. The rest leave them open under
// one clock step, budget and retention, so they differ only in the operation parked on each:
// nothing (`none`, the control), its next read, or the stream open a publisher waits on.
type Operation = "evict" | "none" | "read" | "open";
type Case = { retained: number; subscribers: number; held: number; operation: Operation };
const parked = ["none", "read", "open"] as const;
const groups = 100;
const reps = 7;
// Publishing a group must not cost more as the retained window grows, or a guard or cache pass
// has gone back to scanning every retained group. The sweep spans 60x, so a scan lands well past
// this; the margin is loose because the machine is noisy.
const maxSlope = 5;
const payload = new Uint8Array(80);
let checksum = 0;

// Advance the idle clock independently of media timestamps, so the fixed cache
// window retains N groups. Timing reads the real clock.
const now = performance.now.bind(performance);
let clock = 0;
performance.now = () => clock;

// Let every woken reader re-evaluate its guard before the next group.
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

function receive(subscribers: Subscriber[]): GroupConsumer[] {
	const received: GroupConsumer[] = [];
	for (const subscriber of subscribers) {
		const group = subscriber.tryRecvGroup();
		if (!group) throw new Error("group was not delivered");
		const frame = group.tryReadFrame();
		if (!frame) throw new Error("frame was not delivered");
		checksum += frame.payload.byteLength;
		received.push(group);
	}
	return received;
}

async function measure({
	retained,
	subscribers: subscriberCount,
	held,
	operation,
}: Case): Promise<{ publish: number; end: number; idle: number }> {
	// Held groups stay within the idle window while the media budget keeps their frames usable.
	const evict = operation === "evict";
	const window = Duration.millis(evict ? retained : 3_600_000);
	const step = evict ? DEFAULT_EXPIRY.asMillis() / retained : 1;
	const producer = new Producer("bench", { timescale: Timescale.MILLI, maxAge: window });
	const subscribers = Array.from({ length: subscriberCount }, () => producer.subscribe({ ranges: [{}] }));
	let sequence = 0;
	// Inserted by sequence, the way the wire hands a subscribed track its groups.
	const publish = (close: boolean) => {
		clock += step;
		const group = hooks.createEmpty(producer, BigInt(sequence));
		group.writeFrame({ payload, timestamp: Timestamp.fromMillis(sequence++) });
		if (close) group.finish();
		return group;
	};

	// Hold the oldest groups open while newer ones arrive.
	const open: GroupProducer[] = [];
	const reads: Promise<unknown>[] = [];
	const opened: (() => void)[] = [];
	for (let index = 0; index < retained; index++) {
		const isHeld = index < held;
		const group = publish(!isHeld);
		const received = receive(subscribers);
		if (isHeld) {
			open.push(group);
			for (const consumer of received) {
				if (operation === "read") reads.push(consumer.readFrame());
				else if (operation === "open") {
					// The watch a publisher holds while a group stream waits for credit.
					const opening = Promise.withResolvers<void>();
					opened.push(opening.resolve);
					const givenUp = new GivenUp(consumer);
					reads.push(givenUp.write(() => opening.promise).finally(() => givenUp.close()));
				}
			}
		}
	}
	await flush();

	const start = now();
	for (let index = 0; index < groups; index++) {
		publish(true);
		receive(subscribers);
		await flush();
	}
	const elapsed = now() - start;

	for (const done of opened) done();
	for (const group of open) group.finish();
	await Promise.all(reads);
	// Completion wakes every subscriber independently of producer closure.
	const ending = subscribers.map((subscriber) => subscriber.recvGroup());
	const endStart = now();
	producer.finishAt({ group: BigInt(sequence), frame: 0 });
	for (const group of await Promise.all(ending)) {
		if (group) throw new Error("track did not end at its declared boundary");
	}
	const end = (now() - endStart) * 1000;
	producer.finish();
	producer.close();
	// Ending the track releases the newest group too; idle cleanup reclaims the cache.
	clock += 2 * DEFAULT_EXPIRY.asMillis();
	const idleStart = now();
	const replay = producer.subscribe({ ranges: [{}] });
	if (replay.tryRecvGroup()) throw new Error("idle cache entries were retained");
	const idle = (now() - idleStart) * 1000;
	replay.close();
	return { publish: (elapsed * 1000) / groups, end, idle };
}

// The fastest run is the one least disturbed by the rest of the machine.
async function report(row: Case): Promise<number> {
	const samples: { publish: number; end: number; idle: number }[] = [];
	for (let rep = 0; rep < reps; rep++) samples.push(await measure(row));
	const us = Math.min(...samples.map((sample) => sample.publish));
	const end = Math.min(...samples.map((sample) => sample.end));
	const idle = Math.min(...samples.map((sample) => sample.idle));
	const { retained, subscribers, held, operation } = row;
	console.log(
		`${retained},${subscribers},${held},${operation},${us.toFixed(1)},${end.toFixed(1)},${idle.toFixed(1)}`,
	);
	return us;
}

// Warm the JIT so the first row isn't the slowest.
await measure({ retained: 100, subscribers: 1, held: 0, operation: "evict" });

console.log("retained,subscribers,held,operation,publish_us,end_us,idle_us");
for (const operation of ["evict", ...parked] as const) {
	for (const subscribers of subscriberCounts) {
		let baseline: number | undefined;
		for (const retained of retainedCounts) {
			const us = await report({ retained, subscribers, held: operation === "evict" ? 0 : 16, operation });
			baseline ??= us;
			if (us > baseline * maxSlope) {
				throw new Error(
					`${retained} retained groups cost ${us.toFixed(1)} us/group, over ${maxSlope}x ${baseline.toFixed(1)}`,
				);
			}
		}
	}
}
// The retained sweep above already covers 16 held.
for (const held of heldCounts.filter((held) => held !== 16))
	for (const subscribers of subscriberCounts)
		for (const operation of parked) await report({ retained: 100, subscribers, held, operation });
if (checksum === 0) throw new Error("benchmark did no work");
