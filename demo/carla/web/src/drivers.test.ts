import { expect, test } from "bun:test";
import { chips, normalize, partition } from "./drivers.ts";
import { TruckStatusSchema } from "./schemas.ts";

const accepted = { steering: -1, throttle: 1, brake: 0, gear: "forward" } as const;
const status = { accepted, sequence: 2, driver: "first", estopped: false, media_pipeline: {} };

test("an omitted driver map falls back to the single driver but an empty map wins", () => {
	const legacy = normalize(TruckStatusSchema.parse(status));
	expect(legacy.shared).toBe(false);
	expect(legacy.drivers).toEqual({ first: { ...accepted, sequence: 2 } });
	expect(normalize(TruckStatusSchema.parse({ ...status, driver: undefined })).drivers).toEqual({});
	const shared = normalize(TruckStatusSchema.parse({ ...status, drivers: {} }));
	expect(shared.shared).toBe(true);
	expect(shared.drivers).toEqual({});
});

test("separate the local echo and keep unambiguous colors across membership changes", () => {
	const second = { ...accepted, sequence: 5 };
	const drivers = { first: accepted, second, third: { ...accepted, steering: 0 } };
	const parsed = normalize(TruckStatusSchema.parse({ ...status, drivers }));
	const { self, others, count } = partition(parsed.drivers, "second");
	expect(count).toBe(3);
	expect(self).toEqual(second);
	expect(others.map((d) => d.state)).toEqual([drivers.first, drivers.third]);
	expect(others[1].color).toBe(partition({ third: drivers.third }).others[0].color);
	for (const driver of others) expect(["#ffffff", "#50c8ff"]).not.toContain(driver.color);
});

test("input chips show steering, direction and overlapping pedals", () => {
	expect(chips(accepted)).toEqual(["W", "A"]);
	expect(chips({ ...accepted, steering: 1, gear: "reverse", brake: 0.5 })).toEqual(["S", "D", "BRAKE", "REV"]);
	expect(chips({ ...accepted, steering: 0, throttle: 0, gear: "reverse" })).toEqual(["REV"]);
	expect(chips({ ...accepted, steering: 0, throttle: 0 })).toEqual([]);
});

test("colliding IDs get distinct colors even when one is local to another viewer", () => {
	const drivers = { a: accepted, q: accepted };
	const all = partition(drivers);
	expect(all.others[0].color).not.toBe(all.others[1].color);
	expect(partition(drivers, "a").others[0].color).toBe(all.others[1].color);
});
