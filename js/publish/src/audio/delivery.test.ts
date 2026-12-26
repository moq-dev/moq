import { describe, expect, test } from "bun:test";
import { Duration, Instant } from "@moq/clock";
import { Delivery } from "./delivery.ts";

const at = (ms: number) => Instant.ZERO.saturatingAdd(Duration.millis(ms));

// Read 10 ms blocks stamped from `origin` at the times `read` gives, all in milliseconds.
function lateness(count: number, read: (i: number) => number, stamp: (i: number) => number): number[] {
	const delivery = new Delivery();
	return Array.from(
		{ length: count },
		(_, i) => delivery.late({ at: at(read(i)), timestamp: stamp(i) * 1_000 }) / 1_000,
	);
}

describe("Delivery", () => {
	test("a prompt block is never late, whatever origin its timestamps count from", () => {
		for (const origin of [0, 5_000, 1_600_000_000]) {
			const late = lateness(
				500,
				(i) => 1_000 + i * 10,
				(i) => origin + i * 10,
			);
			expect(Math.max(...late)).toBeCloseTo(0, 3);
		}
	});

	test("a stalled page's backlog is late by how long each block waited", () => {
		// Blocks 200 to 699 all wait for a page stalled for five seconds.
		const late = lateness(
			900,
			(i) => (i >= 200 && i < 700 ? 7_000 : i * 10),
			(i) => i * 10,
		);
		expect(late[200]).toBeCloseTo(5_000, 3);
		expect(late[450]).toBeCloseTo(2_500, 3);
		expect(late[700]).toBeCloseTo(0, 3);
	});

	test("a slow first read is forgotten once a block arrives promptly", () => {
		const late = lateness(
			10,
			(i) => (i === 0 ? 30 : i * 10),
			(i) => i * 10,
		);
		expect(late[5]).toBeCloseTo(0, 3);
	});

	test("a path that lengthens for good stops reading as late", () => {
		const late = lateness(
			600,
			(i) => i * 10 + (i >= 200 ? 40 : 0),
			(i) => i * 10,
		);
		expect(late[200]).toBeCloseTo(40, 3);
		expect(late[599]).toBeCloseTo(0, 3);
	});

	test("a clock drifting for an hour never reads as late", () => {
		const late = lateness(
			360_000,
			(i) => i * 10,
			(i) => i * 10 * (1 - 300e-6),
		);
		expect(Math.max(...late)).toBeLessThan(1);
	});

	test("a timestamp that restarts or never advances measures nothing", () => {
		const restarted = lateness(
			100,
			(i) => i * 10,
			(i) => (i < 50 ? 60_000 + i * 10 : i * 10),
		);
		expect(Math.max(...restarted)).toBeCloseTo(0, 3);
		const stuck = lateness(
			100,
			(i) => i * 10,
			() => 0,
		);
		expect(Math.max(...stuck)).toBe(0);
	});

	test("a backlog tells a stalled page from a paused source", () => {
		const arrival = (read: number, stamp: number) => ({ at: at(read), timestamp: stamp * 1_000 });
		const live = () => {
			const delivery = new Delivery();
			// The page was busy when the track opened, so the first blocks waited.
			const opening = [arrival(30, 0), arrival(30, 10), arrival(30, 20), arrival(30, 30)];
			expect(delivery.doubts(opening[0])).toBe(true);
			expect(delivery.settle(opening)).toEqual([30_000, 20_000, 10_000, 0]);
			expect(delivery.doubts(arrival(40, 40))).toBe(false);
			expect(delivery.late(arrival(40, 40))).toBe(0);
			return delivery;
		};

		const stalled = [arrival(250, 50), arrival(250, 150), arrival(250, 250)];
		const page = live();
		expect(page.doubts(stalled[0])).toBe(true);
		expect(page.settle(stalled)).toEqual([200_000, 100_000, 0]);

		// These timestamps count samples, so they stood still while nothing came.
		const source = live();
		const resumed = arrival(4_050, 50);
		expect(source.doubts(resumed)).toBe(true);
		expect(source.settle([resumed])).toEqual([0]);
		expect(source.late(arrival(4_060, 60))).toBe(0);
	});
});
