// {@link Producer.atOrAfter} against the append it answers for. Mirrors the Rust
// `track/at_or_after_tests.rs`, which replays the same fixture and checks the same property.
import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as fc from "fast-check";
import { TimestampMismatch } from "./error.ts";
import { Timescale, Timestamp } from "./time.ts";
import { Producer } from "./track.ts";

type Op = {
	// The frames of a group appended, or created in any order, at the first.
	append?: number[];
	create?: number[];
	// The exclusive end either group finishes at.
	end?: number;
	drop?: [number, number];
	skip?: [number, number];
};

const fixture = new URL("../../../rs/moq-net/fixtures/at-or-after.json", import.meta.url);
const cases = (await Bun.file(fixture).json()) as {
	name: string;
	timescale: number;
	ops: Op[];
	at: [number, number];
	expected: [number, number];
}[];

let clock: Installed;
let warn: ReturnType<typeof spyOn>;
let debug: ReturnType<typeof spyOn>;
beforeEach(() => {
	clock = new Manual().install();
	warn = spyOn(console, "warn").mockImplementation(() => {});
	debug = spyOn(console, "debug").mockImplementation(() => {});
});
afterEach(() => {
	warn.mockRestore();
	debug.mockRestore();
	clock.close();
});

const timed = (units = 1000) => new Producer("test", { timescale: Timescale(units) });
const frame = (tick: number, units = 1000) => ({
	payload: new Uint8Array([1]),
	timestamp: new Timestamp(tick, Timescale(units)),
});

// Apply `op`. A step the track refuses changes nothing.
function apply(track: Producer, op: Op, units = 1000): void {
	const requests = track.requests();
	if (op.drop) requests.dropGroups(BigInt(op.drop[0]), BigInt(op.drop[1]));
	if (op.skip) requests.skipGroups(BigInt(op.skip[0]), BigInt(op.skip[1]));
	const frames = op.append ?? op.create;
	if (!frames) return;
	try {
		const first = frame(frames[0], units);
		const group = op.append ? track.appendGroup(first) : requests.createGroup(first);
		for (const tick of frames.slice(1)) group.writeFrame(frame(tick, units));
		if (op.end !== undefined) group.finishAt(BigInt(op.end));
	} catch {
		// Refused, as the fixture's steps never are.
	}
}

test.each(cases.map((c) => [c.name, c] as const))("%s", (_name, { timescale, ops, at, expected }) => {
	const track = timed(timescale);
	for (const op of ops) apply(track, op, timescale);
	const got = track.atOrAfter(new Timestamp(at[0], Timescale(at[1])));
	expect([got.value, Number(got.scale)]).toEqual(expected);
	track.appendGroup({ payload: new Uint8Array(), timestamp: got });
});

test("the next append takes it, and refuses every tick it moved past", () => {
	const group = fc
		.tuple(
			fc.nat(60),
			fc.array(fc.nat(3), { maxLength: 3 }),
			fc.option(fc.nat(8), { nil: undefined }),
			fc.constantFrom("append", "append", "create"),
		)
		.map(([start, steps, past, kind]): Op => {
			const frames = [start];
			for (const step of steps) frames.push(frames[frames.length - 1] + step);
			return { [kind]: frames, end: past === undefined ? undefined : frames[frames.length - 1] + past };
		});
	const run = fc
		.tuple(fc.nat(70), fc.integer({ min: 1, max: 12 }), fc.constantFrom("drop", "skip"))
		.map(([start, length, kind]): Op => ({ [kind]: [start, start + length] }));
	const ops = fc.array(fc.oneof({ weight: 3, arbitrary: group }, { weight: 1, arbitrary: run }), { maxLength: 12 });
	void fc.assert(
		fc.property(ops, fc.nat(80_000), (ops, micros) => {
			const track = timed();
			for (const op of ops) apply(track, op);
			const at = Timestamp.fromMicros(micros);
			const got = track.atOrAfter(at);
			const read = Math.floor(micros / 1000);
			const tick = got === at ? read : got.value;
			for (let refused = read; refused < tick; refused++)
				expect(() => track.appendGroup(frame(refused))).toThrow();
			track.appendGroup({ payload: new Uint8Array(), timestamp: got });
		}),
		{ numRuns: 500 },
	);
});

test("an untimed track, or a mismatched time, is refused", () => {
	const untimed = new Producer("test", {});
	expect(() => untimed.atOrAfter(Timestamp.unscaled(3n))).toThrow(TimestampMismatch);
	expect(() => untimed.atOrAfter(Timestamp.fromMillis(3))).toThrow(TimestampMismatch);
	expect(() => timed().atOrAfter(Timestamp.unscaled(3n))).toThrow(TimestampMismatch);
});

test("a track at its last tick has nothing after it", () => {
	const track = timed();
	track.appendGroup(frame(Number.MAX_SAFE_INTEGER));
	expect(() => track.atOrAfter(Timestamp.fromMillis(5))).toThrow(TimestampMismatch);
});

test("only the first move warns", () => {
	const track = timed();
	const at = Timestamp.fromMillis(5);
	expect(track.atOrAfter(at)).toBe(at);
	expect(warn).not.toHaveBeenCalled();
	track.appendGroup(frame(5));
	track.atOrAfter(at);
	track.atOrAfter(at);
	expect(warn).toHaveBeenCalledTimes(1);
	expect(warn.mock.calls[0][0]).toContain('track "test"');
	expect(debug).toHaveBeenCalledTimes(1);
});

test("a refused append names the newest start and the fix", () => {
	const track = timed();
	track.appendGroup(frame(5)).writeFrame(frame(9));
	for (const tick of [5, 7]) {
		const refused = () => track.appendGroup(frame(tick));
		expect(refused).toThrow(TimestampMismatch);
		expect(refused).toThrow(/starts at 5: atOrAfter\(\) moves a clock's timestamp to 10/);
	}

	const untimed = new Producer("keys", {});
	untimed.appendGroup({ payload: new Uint8Array(), timestamp: Timestamp.unscaled(5n) });
	expect(() => untimed.appendGroup({ payload: new Uint8Array(), timestamp: Timestamp.unscaled(5n) })).toThrow(
		/the next free key is 6/,
	);
});
