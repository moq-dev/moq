import { describe, expect, test } from "bun:test";
import { applyKeys, canShift, changed, hasInput, moveToward, REST, takeoverState } from "./input.ts";
import type { DriveState } from "./schemas.ts";

const coast: DriveState = { steering: 0, gear: "forward", throttle: 0, brake: 0 };

test("takeover coasts with measured steering and direction", () => {
	const measured: DriveState = { steering: -0.4, throttle: 0.6, brake: 0.2, gear: "reverse" };
	expect(takeoverState(measured)).toEqual({ ...measured, throttle: 0, brake: 0 });
	expect(takeoverState(undefined)).toEqual(coast);
});

describe("applyKeys", () => {
	test("steers quickly and centers without a key", () => {
		const turn = applyKeys(coast, new Set(["arrowleft"]), 0.25);
		expect(turn.steering).toBeCloseTo(-0.6);
		expect(applyKeys(turn, new Set(), 0.1).steering).toBeCloseTo(-0.3);
		expect(applyKeys(turn, new Set(["a", "d"]), 1)).toEqual(coast);
		expect(applyKeys(turn, new Set(["d"]), 1).steering).toBe(1);
	});

	for (const [key, from, to] of [
		["w", "reverse", "forward"],
		["arrowup", "reverse", "forward"],
		["s", "forward", "reverse"],
		["arrowdown", "forward", "reverse"],
	] as const) {
		test(`${key} brakes against measured motion and then accelerates in the new direction`, () => {
			const rolling = { ...coast, throttle: 1, gear: from };
			const held = new Set([key]);
			const braking = applyKeys(rolling, held, 0.2, { speed: 0.51, gear: from });
			expect(braking).toEqual({ ...rolling, throttle: 0, brake: 1 });
			const shifted = applyKeys(braking, held, 0.1, { speed: 0.5, gear: from });
			expect(shifted).toEqual({ ...coast, gear: to, throttle: 0.25 });
			expect(applyKeys(shifted, held, 1).throttle).toBe(1);
			expect(applyKeys(REST, held, 1).gear).toBe(to);
		});
	}

	test("Space overrides acceleration, and releasing the pedals coasts", () => {
		const full = applyKeys(coast, new Set(["w"]), 1);
		const braking = applyKeys(full, new Set(["w", " "]), 0.1);
		expect(braking.throttle).toBe(0);
		expect(braking.brake).toBeGreaterThan(0);
		expect(applyKeys(braking, new Set(), 0.2)).toEqual(coast);
		expect(applyKeys(full, new Set(), 0.1).throttle).toBeCloseTo(0.75);
		expect(applyKeys(full, new Set(["s", "w"]), 1)).toEqual({ ...coast, brake: 1 });
	});
});

describe("moveToward", () => {
	test("does not overshoot", () => {
		expect(moveToward(0.9, 1, 0.5)).toBe(1);
		expect(moveToward(0.1, 0, 0.5)).toBe(0);
	});
});

describe("changed", () => {
	test("ignores sub-epsilon wiggle", () => {
		expect(changed({ ...REST }, { steering: 0.005, throttle: 0, brake: 1 })).toBe(false);
		expect(changed({ ...REST }, { steering: 0.05, throttle: 0, brake: 1 })).toBe(true);
	});
});

describe("canShift", () => {
	test("requires released throttle and any amount of brake", () => {
		expect(canShift({ throttle: 0, brake: 0.001 })).toBe(true);
		expect(canShift({ throttle: 0.01, brake: 1 })).toBe(true);
		expect(canShift({ throttle: 0.02, brake: 1 })).toBe(false);
		expect(canShift({ throttle: 0, brake: 0 })).toBe(false);
	});
});

test("steady input keeps the driver active even at the end of the slew", () => {
	const keys = new Set<string>();
	expect(hasInput(keys, coast)).toBe(false);
	for (const patch of [{ steering: -1 }, { throttle: 1 }, { brake: 1 }]) {
		expect(hasInput(keys, { ...coast, ...patch })).toBe(true);
	}
	expect(hasInput(new Set([" "]))).toBe(true);
});
