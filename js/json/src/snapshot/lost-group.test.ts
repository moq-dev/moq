// A snapshot reader whose newest group keeps losing its stream reads it again, rather than waiting
// for a publisher that may not open another for hundreds of updates. Mirrors
// rs/moq-net-tests/tests/integration/lost_snapshot.rs.

import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import * as Moq from "@moq/net";
import { useManualClock } from "../../../net/src/clock.test-util.ts";
import { lossy, type Via } from "../lossy.test-util.ts";
import { Consumer } from "./consumer.ts";
import { Producer } from "./producer.ts";

const manual = useManualClock();

interface Options {
	via: Via;
	read?: "next" | "latest";
	info?: Moq.Track.InfoInit;
	delay?: Duration;
}

async function chain({ via, read = "latest", info, delay }: Options) {
	const clock = manual();
	const run = await lossy(clock, {
		via,
		info,
		open(track) {
			const reader = new Consumer<{ n: number }>({ track, delay });
			return { next: async () => (await reader[read]())?.value.n, close: () => reader.close() };
		},
	});
	const producer = new Producer<{ n: number; pad: string }>({ track: run.track });
	return {
		...run,
		clock,
		producer,
		update(n: number) {
			producer.update({ n, pad: PAD }, Moq.Time.Timestamp.fromMillis(n * 1000));
		},
	};
}

// Keeps every delta written here under the refresh ratio, so a join never asks for a new group.
const PAD = "x".repeat(200);

const upTo = (n: number) => Array.from({ length: n }, (_, i) => i + 1);

for (const via of ["session", "origin", "relay", "relay upstream"] as const) {
	for (const read of ["next", "latest"] as const) {
		test(`a newest group lost over and over is read again: ${read}, ${via}`, async () => {
			const { clock, close, ...run } = await chain({ via, read, info: { compression: "deflate" } });
			for (let n = 1; n <= 8; n++) {
				run.update(n);
				// Its stream carries the update, but loses it on the way.
				if (n > 2) run.lose();
				await clock.advance(Duration.secs(1));
				expect(run.seen).toEqual(upTo(n));
			}
			expect(run.resets()).toBe(6);
			expect(run.track.largest()?.group).toBe(1000n);
			await close();
		});
	}
}

for (const [via, bound] of [
	["session", 9],
	// Three deliveries for the first join and each of eight more.
	["origin", 27],
] as const) {
	test(`a newest group always lost is given up until the next one: ${via}`, async () => {
		const { clock, close, ...run } = await chain({ via });
		run.update(1);
		await clock.advance(Duration.secs(1));
		for (let i = 0; i < 100; i++) {
			run.lose();
			await clock.advance(Duration.millis(10));
		}
		expect(run.resets()).toBe(bound);
		run.update(2);
		await clock.advance(Duration.secs(1));
		expect(run.seen).toEqual([1]);
		run.producer.cut();
		run.update(3);
		await clock.advance(Duration.secs(1));
		expect(run.seen).toEqual([1, 3]);
		await close();
	});
}

test("a delayed reader that joins again never goes back", async () => {
	const { clock, close, ...run } = await chain({
		via: "origin",
		read: "next",
		delay: Duration.secs(5),
		info: { maxAge: null },
	});
	for (let n = 1; n <= 12; n++) {
		if (n <= 4) run.producer.cut();
		run.update(n);
		if (n > 4) run.lose();
		await clock.advance(Duration.secs(1));
		expect(run.seen).toEqual(upTo(n));
	}
	await close();
});

test("a track that ended is not joined again for a group it lost", async () => {
	for (const finish of [true, false]) {
		const track = new Moq.Track.Producer("state", {});
		let joins = 0;
		const reader = new Consumer<{ n: number }>({
			track: {
				subscribe: (options) => {
					joins++;
					return track.subscribe(options);
				},
			},
		});
		const at = Moq.Time.Timestamp.unscaled(0n);
		// Left open, so it ends with the track.
		track.appendGroup({ payload: new TextEncoder().encode('{"n":1}'), timestamp: at });
		expect((await reader.next())?.value).toEqual({ n: 1 });
		if (finish) track.finish();
		track.close();
		const end = reader.next();
		if (finish) expect(await end).toBeUndefined();
		else await expect(end).rejects.toThrow();
		expect(joins).toBe(1);
		reader.close();
	}
});

for (const via of ["session", "origin"] as const) {
	test(`a long-lived group is still read again after many losses: ${via}`, async () => {
		const { clock, close, ...run } = await chain({ via });
		for (let n = 1; n <= 150; n++) {
			run.update(n);
			if (n % 3 !== 0) run.lose();
			await clock.advance(Duration.secs(1));
		}
		expect(run.seen).toEqual(upTo(150));
		// Far more than one allowance of joins survives.
		expect(run.resets()).toBeGreaterThan(90);
		expect(run.track.largest()?.group).toBe(1000n);
		await close();
	});
}

test("a source that cannot be joined again keeps the subscription it has", async () => {
	const payload = (n: number) => new TextEncoder().encode(JSON.stringify({ n }));
	const at = (key: bigint) => Moq.Time.Timestamp.unscaled(key);
	for (const again of ["same", "throws"]) {
		const track = new Moq.Track.Producer("state", {});
		const only = track.subscribe();
		let asks = 0;
		const reader = new Consumer<{ n: number }>({
			track: {
				subscribe: () => {
					if (asks++ > 0 && again === "throws") throw new Error("the broadcast closed");
					return only;
				},
			},
		});
		const group = track.appendGroup({ payload: payload(1), timestamp: at(0n) });
		expect((await reader.next())?.value).toEqual({ n: 1 });
		const next = reader.next();
		group.abort();
		for (let i = 0; i < 10; i++) await yieldNow();
		expect(asks).toBe(2);
		track.appendGroup({ payload: payload(2), timestamp: at(1n) });
		expect((await next)?.value).toEqual({ n: 2 });
		reader.close();
		track.close();
	}
});
