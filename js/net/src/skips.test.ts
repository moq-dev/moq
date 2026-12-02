import { afterEach, expect, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Skips } from "./skips.ts";

const installs: Installed[] = [];
afterEach(() => {
	for (const installed of installs.splice(0).reverse()) installed.close();
});

test("runs coalesce and answer what lies inside them", () => {
	const skips = new Skips();
	skips.learn([
		{ start: 1n, end: 3n },
		{ start: 5n, end: 6n },
	]);
	skips.learn([{ start: 3n, end: 5n }]);
	expect(skips.skippedIn(0n, 10n)).toEqual([{ start: 1n, end: 6n }]);
	expect(skips.holeEnd(2n)).toBe(6n);
	expect(skips.skippedBelow(6n)).toBe(5n);
	expect(skips.held({ start: 0n, end: 10n })).toEqual({ start: 1n, end: 6n });
});

test("a reader folds in only what changed", () => {
	const skips = new Skips();
	skips.learn([{ start: 1n, end: 3n }]);
	expect(skips.since(0, false, 0n, 10n)).toEqual([{ start: 1n, end: 3n }]);
	const seen = skips.revision;
	expect(skips.since(seen, false, 0n, 10n)).toEqual([]);
	skips.learn([{ start: 7n, end: 9n }]);
	expect(skips.since(seen, false, 0n, 8n)).toEqual([{ start: 7n, end: 8n }]);
	expect(skips.since(seen, true, 0n, 10n)).toEqual([
		{ start: 1n, end: 3n },
		{ start: 7n, end: 9n },
	]);
});

test("learning known runs wakes nobody", () => {
	const skips = new Skips();
	skips.learn([{ start: 1n, end: 5n }]);
	const before = skips.changed.peek();
	skips.learn([{ start: 2n, end: 4n }]);
	expect(skips.changed.peek()).toBe(before);
	skips.learn([{ start: 6n, end: 7n }]);
	expect(skips.changed.peek()).not.toBe(before);
});

// Without a byte budget, sparse skips are bounded by the idle window: a run older than it and a
// quarter is forgotten, unknown again, as the next one is learned.
test("a run older than the idle window is forgotten", async () => {
	const clock = new Manual();
	installs.push(clock.install());
	const skips = new Skips(Duration.secs(30));
	skips.learn([{ start: 0n, end: 1n }]);
	await clock.advance(Duration.secs(38));
	skips.learn([{ start: 2n, end: 3n }]);
	expect(skips.holeEnd(0n)).toBeUndefined();
	expect(skips.holeEnd(2n)).toBe(3n);
});

test("a harvest merges into the kept runs, leaving the runs it misses as they were", () => {
	const skips = new Skips();
	skips.learn([
		{ start: 1n, end: 3n },
		{ start: 5n, end: 7n },
		{ start: 10n, end: 12n },
		{ start: 20n, end: 21n },
	]);
	const seen = skips.revision;
	// Unsorted: one bridging two kept runs, one inside a kept run, one touching a kept run's end.
	skips.learn([
		{ start: 21n, end: 22n },
		{ start: 10n, end: 11n },
		{ start: 3n, end: 5n },
	]);
	expect(skips.skippedIn(0n, 30n)).toEqual([
		{ start: 1n, end: 7n },
		{ start: 10n, end: 12n },
		{ start: 20n, end: 22n },
	]);
	expect(skips.since(seen, false, 0n, 30n)).toEqual([
		{ start: 1n, end: 7n },
		{ start: 20n, end: 22n },
	]);
});

// A read forgets the runs past the idle window too, so a record nothing harvests into again does
// not hold them for as long as its track lives.
test("a read forgets runs older than the idle window", async () => {
	const clock = new Manual();
	installs.push(clock.install());
	const skips = new Skips(Duration.secs(30));
	skips.learn([{ start: 0n, end: 1n }]);
	await clock.advance(Duration.secs(38));
	expect(skips.since(0, true, 0n, 10n)).toEqual([]);
	expect(skips.holeEnd(0n)).toBeUndefined();
});

// Runs learned within one quarter of the window share a deadline, so staggered harvests expire in
// one walk rather than one walk per run.
test("runs learned within a quarter of the window are forgotten together", async () => {
	const clock = new Manual();
	installs.push(clock.install());
	const skips = new Skips(Duration.secs(40));
	skips.learn([{ start: 0n, end: 1n }]);
	await clock.advance(Duration.secs(5));
	skips.learn([{ start: 2n, end: 3n }]);
	// Past the first run's window, but not its quarter's deadline.
	await clock.advance(Duration.secs(40));
	expect(skips.since(0, true, 0n, 10n)).toEqual([
		{ start: 0n, end: 1n },
		{ start: 2n, end: 3n },
	]);
	await clock.advance(Duration.secs(6));
	expect(skips.since(0, true, 0n, 10n)).toEqual([]);
});
