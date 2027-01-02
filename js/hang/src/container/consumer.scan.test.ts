// Differential replay against the full scans used before the sliding buffer indexes.
import { expect, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Time, type Track } from "@moq/net";
import * as fc from "fast-check";
import { hooks } from "../../../net/src/internal.ts";
import { playback } from "./consumer.test-util.ts";
import { Consumer, Groups } from "./consumer.ts";
import { encodeFrame, Format } from "./legacy.ts";
import type { BufferedRanges } from "./types.ts";

function* all(this: Groups) {
	for (let group = this.head; group; group = group.next) yield group;
}

function span(this: Groups) {
	let min = Infinity;
	let max = -Infinity;
	let successor: number | undefined;
	let newest: Groups["head"];
	for (const group of all.call(this)) {
		if (group.latest === undefined) continue;
		min = Math.min(min, group.frames[0]?.timestamp.asMicros() ?? group.latest);
		max = Math.max(max, group.latest);
		if (group !== this.head) successor ??= group.start;
		newest = group;
	}
	return { min, max, successor, newest };
}

function ranges(this: Groups, ordered: Track.Ordered) {
	const result: BufferedRanges = [];
	let prev: Groups["head"];
	let start: Duration | undefined;
	let end = 0;
	for (const group of all.call(this)) {
		const first = group.frames[0];
		if (!first || group.latest === undefined) continue;
		const contiguous =
			prev?.consumer.done &&
			(ordered.isSkipped(prev.consumer.start + 1n, group.consumer.start) ||
				(prev.end !== undefined && first.timestamp.asMicros() <= prev.end + 1000));
		if (start !== undefined && (end >= first.timestamp.asMicros() || contiguous)) {
			end = Math.max(end, group.latest);
		} else {
			if (start !== undefined) result.push({ start, end: Duration.micros(end) });
			start = first.timestamp;
			end = group.latest;
		}
		prev = group;
	}
	if (start !== undefined) result.push({ start, end: Duration.micros(end) });
	return result;
}

const arrival = fc.record({
	frames: fc.integer({ min: 0, max: 3 }),
	end: fc.boolean(),
	loss: fc.boolean(),
	order: fc.nat(),
	read: fc.boolean(),
});
const trace = fc.record({
	batches: fc.array(fc.array(arrival, { minLength: 2, maxLength: 7 }), { minLength: 2, maxLength: 5 }),
	budget: fc.constantFrom(0, 40, 120, 500, 10000),
	kind: fc.constantFrom("audio" as const, "video" as const),
});

type Trace = typeof trace extends fc.Arbitrary<infer T> ? T : never;

async function replay({ batches, budget, kind }: Trace, source: "direct" | "routed") {
	const clock = new Manual();
	const installed = clock.install();
	const { track, sub, close } = playback(source);
	const consumer = new Consumer(sub, {
		format: new Format(kind),
		delay: { max: Duration.millis(budget) },
	});
	const log: unknown[] = [];
	const warn = spyOn(console, "warn").mockImplementation((message) => {
		log.push(message);
	});
	const observe = () =>
		log.push(consumer.buffered.peek().map(({ start, end }) => [start.asMicros(), end.asMicros()]));
	let waiting = false;
	const read = async () => {
		waiting = true;
		const item = await consumer.next();
		waiting = false;
		log.push(item);
		observe();
		return item;
	};
	let pending: ReturnType<typeof read> | undefined;
	let key = 0n;
	let time = 0;
	try {
		for (const batch of batches) {
			// The ordered reader sees the keys in order, but their bodies race each other.
			const arrivals = batch.map((event) => {
				if (event.loss) {
					hooks.dropTrackGroups(track, key, key + 1n, { reason: "drop" });
					key++;
				}
				const group = hooks.createEmpty(track, key++);
				const at = time;
				time += 40;
				return { event, group, at };
			});
			await clock.advance(Duration.ZERO);
			for (const { event, group, at } of arrivals.sort((a, b) => a.event.order - b.event.order)) {
				const write = (ms: number, payload: Uint8Array) =>
					group.writeFrame({
						timestamp: Time.Timestamp.fromMillis(ms),
						payload: encodeFrame(payload, Duration.millis(ms)),
					});
				for (let i = 0; i < event.frames; i++) write(at + 10 * i, new Uint8Array([i]));
				if (event.end) write(at + 30, new Uint8Array());
				group.finish();
				await clock.advance(Duration.ZERO);
				observe();
			}
			// A video endpoint can be consumed as a duration. Leave the read pending
			// until the next arrival in that case, just as playback would.
			for (const event of batch) {
				if (!event.read || waiting) continue;
				pending = read();
				await clock.advance(Duration.ZERO);
			}
		}
		track.finish();
		track.close();
		await clock.advance(Duration.ZERO);
		await pending;
		while (await read()) {}
		log.push(consumer.finished.peek());
		return log;
	} finally {
		consumer.close();
		close();
		warn.mockRestore();
		installed.close();
	}
}

test.each(["direct", "routed"] as const)(
	"indexed playback matches full scans across late arrivals, losses, empty groups and ends (%s)",
	async (source) => {
		await fc.assert(
			fc.asyncProperty(trace, async (events) => {
				const actual = await replay(events, source);
				const reads = spyOn(Groups.prototype, "readable").mockImplementation(all);
				const ages = spyOn(Groups.prototype, "span").mockImplementation(span);
				const buffers = spyOn(Groups.prototype, "ranges").mockImplementation(ranges);
				try {
					expect(actual).toEqual(await replay(events, source));
				} finally {
					buffers.mockRestore();
					ages.mockRestore();
					reads.mockRestore();
				}
			}),
			{ seed: 0x68616e67, numRuns: 32 },
		);
	},
);
