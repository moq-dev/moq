import { expect, test } from "bun:test";
import { Duration, Wall } from "@moq/clock";
import { Path } from "@moq/net";
import * as z from "zod/mini";
import { MOQ_EPOCH_UNIX_MILLIS } from "./catalog/clock";
import * as Echo from "./echo";
import { toWire as wire } from "./snapshot";
import * as Stats from "./stats";

for (const [name, roundTrip] of [
	[
		"../../../rs/hang/fixtures/stats-snapshot.json",
		(input: unknown) => Stats.toJSON(Stats.SnapshotSchema.parse(input)),
	],
	["../../../rs/hang/fixtures/echo-snapshot.json", (input: unknown) => Echo.toJSON(Echo.SnapshotSchema.parse(input))],
	["../../../rs/hang/fixtures/stats-zero.json", (input: unknown) => Stats.toJSON(Stats.SnapshotSchema.parse(input))],
	["../../../rs/hang/fixtures/echo-zero.json", (input: unknown) => Echo.toJSON(Echo.SnapshotSchema.parse(input))],
] as const) {
	test(`shared Rust fixture ${name} round trips through JS`, async () => {
		const input = await Bun.file(new URL(name, import.meta.url)).json();
		expect(JSON.parse(JSON.stringify(roundTrip(input)))).toEqual(input);
	});
}

test("transport names round trip and unknown names leave other measurements intact", () => {
	for (const transport of ["quic", "webtransport", "websocket", "tcp", "tls", "unix"]) {
		const input = { transport: { transport } };
		expect(Stats.toJSON(Stats.SnapshotSchema.parse(input))).toEqual(input);
	}
	for (const schema of [Stats.SnapshotSchema, Echo.SnapshotSchema]) {
		const legacy = { transport: { rate: 123 } };
		expect(wire(schema.parse(legacy))).toEqual(legacy);
		const report = schema.parse({ transport: { transport: "future", creditStalls: 2, creditStalled: 35 } });
		expect(report.transport?.transport).toBeUndefined();
		expect(report.transport?.creditStalled).toEqual(Duration.millis(35));
		expect(wire(report)).toEqual({ transport: { creditStalls: 2, creditStalled: 35 } });
		expect(() => schema.parse({ transport: { transport: 1 } })).toThrow();
	}
});

test("missing rendition counters mean zero while parsing preserves omission", () => {
	const input = { renditions: { reset: {} } };
	const stats = Stats.SnapshotSchema.parse(input);
	const echo = Echo.SnapshotSchema.parse(input);
	expect(stats).toEqual(input);
	expect(echo).toEqual(input);
	expect(stats.renditions?.reset.frames ?? 0).toBe(0);
	expect(echo.renditions?.reset.stalled ?? 0).toBe(0);
	expect(stats.renditions?.reset.bitrate).toBeUndefined();
	expect(stats.transport).toBeUndefined();
	expect(Object.hasOwn(stats, "transport")).toBe(false);
	expect(Object.hasOwn(stats.renditions?.reset ?? {}, "frames")).toBe(false);
	expect(Object.hasOwn(stats.renditions?.reset ?? {}, "bitrate")).toBe(false);
	expect(Object.hasOwn(echo.renditions?.reset ?? {}, "arrival")).toBe(false);
	expect(Stats.SnapshotSchema.parse({})).toEqual({});
	expect(Echo.SnapshotSchema.parse({})).toEqual({});
});

test("rendition IDs are any string, and a malformed one refuses the snapshot", () => {
	const kept = JSON.parse('{"renditions":{"":{},"__proto__":{"frames":1},"constructor":{}}}');
	for (const schema of [Stats.SnapshotSchema, Echo.SnapshotSchema]) {
		const renditions = schema.parse(kept).renditions ?? {};
		expect(Object.keys(renditions)).toEqual(["", "__proto__", "constructor"]);
		expect(Object.hasOwn(renditions, "__proto__")).toBe(true);
		expect(() => schema.parse(JSON.parse('{"renditions":{"ok":{},"__proto__":{"frames":-1}}}'))).toThrow();
	}
});

test("optional null measurements mean unavailable rather than measured zero", () => {
	expect(
		wire(
			Stats.SnapshotSchema.parse({
				transport: {
					rtt: null,
					rate: null,
					lostBytes: null,
					lostPackets: null,
					sentBytes: null,
					creditStalls: null,
					creditStalled: null,
					transport: null,
					uptime: null,
					age: null,
				},
				renditions: { hd: { bitrate: null } },
			}),
		),
	).toEqual({ transport: {}, renditions: { hd: {} } });
	expect(wire(Echo.RenditionSchema.parse({ arrival: null }))).toEqual({});
});

test("ingest measurements are optional and checked", () => {
	const fields = ["rtt", "lostPackets", "retransmittedPackets", "droppedPackets", "buffer"];
	const absent = Object.fromEntries(fields.map((field) => [field, null]));
	expect(wire(Stats.SnapshotSchema.parse({ ingest: absent }))).toEqual({ ingest: {} });
	expect(Object.hasOwn(Stats.SnapshotSchema.parse({}), "ingest")).toBe(false);
	expect(Stats.IngestSchema.parse({ rtt: 20, buffer: 480 })).toEqual({
		rtt: Duration.millis(20),
		buffer: Duration.millis(480),
	});
	expect(
		JSON.parse(JSON.stringify(Stats.toJSON({ ingest: { rtt: Duration.millis(20.9), buffer: undefined } }))),
	).toEqual({ ingest: { rtt: 20 } });
	for (const field of fields)
		for (const value of [-1, 0.5, Number.MAX_SAFE_INTEGER + 1, "1"])
			expect(() => Stats.SnapshotSchema.parse({ ingest: { [field]: value } })).toThrow();
});

test("unknown track fields are ignored and flattened snapshot extensions survive", () => {
	expect(Stats.RenditionSchema.parse({ future: 42 })).toEqual({});
	expect(Echo.RenditionSchema.parse({ future: 42 })).toEqual({});
	const input = { mpegts: { packets: 42 } };
	expect(Stats.SnapshotSchema.parse(input)).toEqual(input);
	expect(Echo.SnapshotSchema.parse(input)).toEqual(input);
	// A reader validates its own section from the parsed snapshot.
	const sections = z.object({ mpegts: z.object({ packets: z.number() }) });
	expect(sections.parse(Echo.SnapshotSchema.parse(input))).toEqual(input);
});

test("shared invalid counters refuse instead of rounding", async () => {
	const cases = (await Bun.file(
		new URL("../../../rs/hang/fixtures/snapshot-invalid.json", import.meta.url),
	).json()) as unknown[];
	for (const value of cases) expect(() => Stats.RenditionSchema.parse(value)).toThrow();
	for (const value of [
		{ stalled: -1 },
		{ arrival: { timestamp: Number.MAX_SAFE_INTEGER + 1, wall: 0 } },
		{ arrival: { timestamp: 0, wall: -1 } },
		{ arrival: {} },
		{ arrival: { timestamp: 0 } },
		{ arrival: { wall: 0 } },
		{ frames: null },
		{ frames: Number.NaN },
	])
		expect(() => Echo.RenditionSchema.parse(value)).toThrow();
	for (const field of ["creditStalls", "creditStalled"])
		for (const value of [-1, 0.5, Number.MAX_SAFE_INTEGER + 1, "1"])
			expect(() => Stats.TransportSchema.parse({ [field]: value })).toThrow();
	for (const value of [{ rtt: -1 }, { rate: 0.5 }, { lostBytes: Number.MAX_SAFE_INTEGER + 1 }])
		expect(() => Stats.TransportSchema.parse(value)).toThrow();
});

test("durations and walls parse as clock values", () => {
	const stats = Stats.TransportSchema.parse({ rtt: 20, age: 5 });
	expect(stats.rtt).toEqual(Duration.millis(20));
	expect(stats.age).toEqual(Duration.millis(5));
	const echo = Echo.RenditionSchema.parse({ stalled: 1500, arrival: { timestamp: 33, wall: 1000 } });
	expect(echo.stalled).toEqual(Duration.millis(1500));
	expect(echo.arrival?.timestamp).toEqual(Duration.millis(33));
	expect(echo.arrival?.wall).toEqual(Wall.unixMillis(MOQ_EPOCH_UNIX_MILLIS + 1000));
});

test("a fractional clock value serializes as whole milliseconds that read back", () => {
	const wall = Wall.unixMillis(MOQ_EPOCH_UNIX_MILLIS + 1000.5);
	const snapshot = {
		renditions: { video: { stalled: Duration.millis(2.5), arrival: { timestamp: Duration.millis(33.7), wall } } },
	};
	const json = JSON.parse(JSON.stringify(Echo.toJSON(snapshot)));
	expect(json).toEqual({ renditions: { video: { stalled: 2, arrival: { timestamp: 33, wall: 1000 } } } });
	expect(Echo.SnapshotSchema.parse(json).renditions?.video.arrival?.wall).toEqual(
		Wall.unixMillis(MOQ_EPOCH_UNIX_MILLIS + 1000),
	);
});

test("writing a report keeps an extension's own JSON encoding", () => {
	class Stamp {
		toJSON(): string {
			return "stamp";
		}
	}
	expect(JSON.stringify(wire({ renditions: {}, note: { at: new Stamp() } }))).toBe(
		'{"renditions":{},"note":{"at":"stamp"}}',
	);
});

test("feedback discovery agrees with the Rust fixed track and final path suffix", () => {
	expect({ track: Echo.TRACK, suffix: Echo.SUFFIX }).toEqual({ track: "feedback.json", suffix: ".echo" });
	expect(Echo.isEcho(Path.from("room/alice.echo"))).toBe(true);
	expect(Echo.isEcho(Path.from("room.echo/alice"))).toBe(false);
	expect(Echo.isEcho(Path.from("room/alice.echoes"))).toBe(false);
});

test("a rendition's version field is an unknown field, not a catalog entry version", () => {
	// A catalog map would skip the first entry and refuse the second; Rust ignores both versions.
	const input = { renditions: { hd: { version: 99, frames: 3 }, sd: { version: "x", frames: 1 } } };
	for (const schema of [Stats.SnapshotSchema, Echo.SnapshotSchema])
		expect(wire(schema.parse(input).renditions)).toEqual({
			hd: { frames: 3 },
			sd: { frames: 1 },
		});
});
