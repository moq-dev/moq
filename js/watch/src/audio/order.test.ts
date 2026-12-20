import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Order } from "./order.ts";

type Read = { group: bigint; frame: { timestamp: Duration } };
const read = (group: bigint, timestamp: number): Read => ({ group, frame: { timestamp: Duration.micros(timestamp) } });
// Bounds in microseconds; each frame plays `duration` (none by default, so the span runs start to start).
const hold = (floor: number, maxDelay: number, duration = 0) => ({
	bounds: () => ({ floor, maxDelay }),
	duration: () => duration,
});
const timestamps = (reads: Read[]) => reads.map(({ frame }) => frame.timestamp.asMicros());

describe("Order", () => {
	let clock: Manual;
	let installed: { close(): void };
	beforeEach(() => {
		clock = new Manual();
		installed = clock.install();
	});
	afterEach(() => installed.close());

	// One frame per group, as a voice reply publishes, still holds until the head spans the floor.
	it("releases a held head sorted once it spans the floor", () => {
		const order = new Order<Read>(hold(60, 1000));
		for (const t of [20, 0, 40]) expect(order.push(read(BigInt(t / 20), t))).toEqual([]);
		expect(timestamps(order.push(read(3n, 60)))).toEqual([0, 20, 40, 60]);
		expect(timestamps(order.push(read(4n, 80)))).toEqual([80]);
	});

	// Five 20 ms packets hold 100 ms of audio, which is the floor, so a publisher pausing there does
	// not leave them held until it writes again.
	it("counts the last packet's duration toward the floor", () => {
		const order = new Order<Read>(hold(100, 1000, 20));
		for (const t of [0, 20, 40, 60]) expect(order.push(read(BigInt(t / 20), t))).toEqual([]);
		expect(timestamps(order.push(read(4n, 80)))).toEqual([0, 20, 40, 60, 80]);
	});

	// A head arriving newest-first, as before lite-07 or from a relay serving a live audience too, is
	// released sorted once it spans the floor however it arrived.
	it("releases a reversed head sorted at the floor", () => {
		const order = new Order<Read>(hold(60, 1000));
		for (const t of [60, 40, 20]) expect(order.push(read(BigInt(t / 20), t))).toEqual([]);
		expect(timestamps(order.push(read(0n, 0)))).toEqual([0, 20, 40, 60]);
	});

	// With no floor, playback starts on the first frame, so there is nothing to hold for.
	it("holds nothing with a zero floor", () => {
		const order = new Order<Read>(hold(0, 1000));
		expect(timestamps(order.push(read(0n, 0)))).toEqual([0]);
		expect(timestamps(order.push(read(1n, 20)))).toEqual([20]);
	});

	// The newest frame still to decode covers the hold, wherever it waits: in a head arriving
	// newest-first, the frame just read is often the oldest.
	it("reports the newest frame held or released", () => {
		const order = new Order<Read>(hold(60, 1000));
		expect(order.newest([])).toBeUndefined();
		for (const t of [60, 40, 20]) expect(order.newest(order.push(read(BigInt(t / 20), t)))).toBe(60);
		expect(order.newest(order.push(read(0n, 0)))).toBe(60);
		expect(order.newest([])).toBeUndefined();
	});

	it("releases the head as it stands on a flush", () => {
		const order = new Order<Read>(hold(100, 1000));
		order.push(read(1n, 20));
		order.push(read(0n, 0));
		expect(timestamps(order.flush())).toEqual([0, 20]);
		expect(order.flush()).toEqual([]);
	});

	it("admits a frame only if it is no older than one already admitted", () => {
		const order = new Order<Read>(hold(20, 1000));
		order.push(read(1n, 20));
		const released = order.push(read(2n, 40));
		expect(released.every((r) => order.admit(r))).toBe(true);
		expect(order.push(read(0n, 0))).toEqual([read(0n, 0)]);
		expect(order.admit(read(0n, 0))).toBe(false);

		// A reset decoder restamps from its next input, so older frames are welcome again.
		order.reset();
		expect(order.admit(read(0n, 0))).toBe(true);
	});

	// A rise in the delay while the head arrives must not release it at the old floor.
	it("reads its bounds as the head arrives", () => {
		let floor = 20;
		const order = new Order<Read>({ bounds: () => ({ floor, maxDelay: 1000 }), duration: () => 0 });
		expect(order.push(read(5n, 20))).toEqual([]);
		floor = 100;
		expect(order.push(read(6n, 60))).toEqual([]);
		expect(order.push(read(4n, 0))).toEqual([]);
		expect(timestamps(order.push(read(7n, 100)))).toEqual([0, 20, 60, 100]);
	});

	// A publisher repeating one timestamp never advances the span or runs past the floor, so only the
	// time the head has waited releases it, however many frames arrived meanwhile.
	it("releases a head once it has waited the max delay", () => {
		const order = new Order<Read>(hold(100, 1000));
		for (let i = 0; i < 100; i++) expect(order.push(read(5n, 20))).toEqual([]);
		clock.jump(Duration.micros(999));
		expect(order.push(read(5n, 20))).toEqual([]);
		clock.jump(Duration.micros(1));
		expect(order.push(read(5n, 20))).toHaveLength(102);
		expect(timestamps(order.push(read(5n, 20)))).toEqual([20]);
	});

	it("holds nothing live", () => {
		const order = new Order<Read>(undefined);
		expect(timestamps(order.push(read(1n, 20)))).toEqual([20]);
		expect(order.admit(read(1n, 20))).toBe(true);
		expect(timestamps(order.push(read(0n, 0)))).toEqual([0]);
		expect(order.admit(read(0n, 0))).toBe(false);
	});
});
