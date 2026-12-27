import { expect, spyOn, test } from "bun:test";
import { Duration, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Echo as Schema } from "@moq/hang";
import type * as Catalog from "@moq/hang/catalog";
import * as Json from "@moq/json";
import { Origin, Path } from "@moq/net";
import { Signal } from "@moq/signals";
import { Broadcast } from "./broadcast.ts";
import { checkName, Echo } from "./echo.ts";
import type { Received } from "./feedback.ts";
import { waitFor } from "./wait-for.test-util.ts";

// A watched broadcast whose catalog the test sets directly.
function watched(origin: Origin.Producer, name: string, catalog: Signal<Catalog.Root | undefined>): Broadcast {
	return new Broadcast({ origin, name: Path.from(name), follow: false, catalogFormat: "manual", catalog });
}

// A decoder that reports `received` for the catalog at `path`, and nothing for any other.
function source(path: string, received: Record<string, Received>) {
	return { feedback: (base: Path.Valid) => (base === path ? received : {}) };
}

// The feedback broadcasts announced on `origin`, by path.
function announced(origin: Origin.Producer): Set<string> {
	const paths = new Set<string>();
	const listing = origin.announced();
	void (async () => {
		for (;;) {
			const entry = await listing.next();
			if (!entry) break;
			if (entry.kind === "absent") paths.delete(entry.prefix);
			else paths.add(entry.prefix);
		}
	})();
	return paths;
}

// Read the newest feedback report published at `path`.
async function read(origin: Origin.Producer, path: string, clock: Manual): Promise<Schema.Snapshot | undefined> {
	const request = origin.request(Path.from(path));
	const broadcast = await waitFor(request.active, (value) => value !== undefined);
	if (!broadcast) throw new Error(`no feedback at ${path}`);
	const consumer = new Json.Snapshot.Consumer<Schema.Snapshot>({
		track: broadcast.track(Schema.TRACK),
		schema: Schema.SnapshotSchema,
	});
	await clock.advance(Duration.millis(1000));
	const value = (await consumer.latest())?.value;
	consumer.close();
	request.close();
	return value;
}

test("refuses a name that is not one visible path segment", () => {
	for (const name of ["", "a/b", ".", "..", "*", "**", ".hidden", "a\\b", "alice\\"]) {
		expect(() => checkName(name)).toThrow();
	}
	expect(checkName("alice")).toBe("alice");
	expect(checkName("a\\\\b")).toBe("a\\\\b");
});

test("publishes feedback where the catalog solicits it and follows the solicitation", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const origin = new Origin.Producer();
	const paths = announced(origin);
	const catalog = new Signal<Catalog.Root | undefined>({});
	const broadcast = watched(origin, "room/live.hang", catalog);
	const echo = new Echo({
		broadcast,
		origin,
		name: "alice",
		probe: { rtt: Duration.millis(20), estimatedRecvRate: 3_000_000 },
		// A viewer reports the rate it receives at, and not its own uplink's.
		transport: "websocket",
		sample: {
			at: now(),
			bytesSent: 12,
			estimatedSendRate: 9_000_000,
			packetsLost: 0,
			creditStalls: 0,
			creditStalled: Duration.millis(0),
		},
		sources: [
			source("room/live.hang", { video: { frames: 2, bytes: 20 } }),
			source("room/live.hang", { audio: { underruns: 1 } }),
		],
	});
	try {
		// Without an echo solicitation, the reporter should publish nothing.
		await yieldNow();
		// Nothing is solicited, so nothing is published.
		expect([...paths]).toEqual([]);

		catalog.set({ echo: { path: "viewers" } } as Catalog.Root);
		await waitFor(
			() => [...paths],
			(value) => value.join(",") === "room/viewers/alice.echo",
		);
		expect([...paths]).toEqual(["room/viewers/alice.echo"]);
		expect((await read(origin, "room/viewers/alice.echo", clock)) as unknown).toEqual({
			transport: {
				uptime: Duration.secs(1),
				age: Duration.secs(1),
				rtt: Duration.millis(20),
				rate: 3_000_000,
				lostPackets: 0,
				transport: "websocket",
				creditStalls: 0,
				creditStalled: Duration.millis(0),
			},
			renditions: { video: { frames: 2, bytes: 20 }, audio: { underruns: 1 } },
		});

		// A moved path retracts the broadcast it replaces.
		catalog.set({ echo: { path: "live/viewers" } } as Catalog.Root);
		await waitFor(
			() => [...paths],
			(value) => value.join(",") === "room/live/viewers/alice.echo",
		);
		expect([...paths]).toEqual(["room/live/viewers/alice.echo"]);

		// A removed section retracts it.
		catalog.set({});
		await waitFor(
			() => paths.size,
			(value) => value === 0,
		);
		expect([...paths]).toEqual([]);
	} finally {
		echo.close();
		broadcast.close();
		origin.close();
		installed.close();
	}
});

test("a rendition named __proto__ keeps its counters in the published report", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const origin = new Origin.Producer();
	const catalog = new Signal<Catalog.Root | undefined>({ echo: { path: "viewers" } } as Catalog.Root);
	const broadcast = watched(origin, "room/live.hang", catalog);
	const echo = new Echo({
		broadcast,
		origin,
		name: "alice",
		sources: [
			// JSON.parse keeps `__proto__` as an own key, as a decoder's report does.
			source("room/live.hang", JSON.parse('{"__proto__":{"frames":1}}') as Record<string, Received>),
			source("room/live.hang", { video: { frames: 2 } }),
		],
	});
	try {
		const renditions = (await read(origin, "room/viewers/alice.echo", clock))?.renditions ?? {};
		expect(Object.keys(renditions).sort()).toEqual(["__proto__", "video"]);
		expect(Object.hasOwn(renditions, "__proto__")).toBe(true);
	} finally {
		echo.close();
		broadcast.close();
		origin.close();
		installed.close();
	}
});

test("a second reporter at a feedback path in use publishes nothing until the holder leaves", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const origin = new Origin.Producer();
	const paths = announced(origin);
	const catalog = new Signal<Catalog.Root | undefined>({ echo: { path: "viewers" } } as Catalog.Root);
	const first = watched(origin, "room/live.hang", catalog);
	const second = watched(origin, "room/live.hang", catalog);
	const enabled = new Signal(true);
	const warnings = spyOn(console, "warn").mockImplementation(() => {});
	const reporters = [
		new Echo({
			broadcast: first,
			origin,
			name: "alice",
			sources: [source("room/live.hang", { video: { frames: 1 } })],
		}),
		new Echo({
			broadcast: second,
			origin,
			enabled,
			name: "alice",
			sources: [source("room/live.hang", { video: { frames: 10 } })],
		}),
	];
	try {
		await waitFor(
			() => [...paths],
			(value) => value.join(",") === "room/viewers/alice.echo",
		);
		expect([...paths]).toEqual(["room/viewers/alice.echo"]);
		// Only the first reporter's own counts, never a sum.
		expect((await read(origin, "room/viewers/alice.echo", clock)) as unknown).toEqual({
			transport: { uptime: Duration.secs(1) },
			renditions: { video: { frames: 1 } },
		});

		// The refused one leaving changes nothing.
		enabled.set(false);
		// Disabling a reporter that never claimed the path should leave the route alone.
		await yieldNow();
		expect([...paths]).toEqual(["room/viewers/alice.echo"]);
		expect((await read(origin, "room/viewers/alice.echo", clock))?.renditions?.video.frames as unknown).toBe(1);

		// The holder leaving frees the path for a waiting reporter, which takes it over.
		warnings.mockClear();
		enabled.set(true);
		await waitFor(
			() => warnings.mock.calls,
			(calls) => calls.some(([message]) => String(message).startsWith("feedback path already in use")),
		);
		reporters[0].close();
		expect((await read(origin, "room/viewers/alice.echo", clock))?.renditions?.video.frames as unknown).toBe(10);
		expect([...paths]).toEqual(["room/viewers/alice.echo"]);
	} finally {
		warnings.mockRestore();
		for (const reporter of reporters) reporter.close();
		first.close();
		second.close();
		origin.close();
		installed.close();
	}
});

test("an empty echo path keeps one viewer's feedback for two broadcasts apart", async () => {
	const installed = new Manual().install();
	const origin = new Origin.Producer();
	const paths = announced(origin);
	const catalog = new Signal<Catalog.Root | undefined>({ echo: { path: "" } } as Catalog.Root);
	const camera = watched(origin, "alice/camera.hang", catalog);
	const screen = watched(origin, "alice/screen.hang", catalog);
	const reporters = [
		new Echo({ broadcast: camera, origin, name: "bob", sources: [] }),
		new Echo({ broadcast: screen, origin, name: "bob", sources: [] }),
	];
	try {
		const expected = "alice/camera.hang/bob.echo,alice/screen.hang/bob.echo";
		await waitFor(
			() => [...paths].sort(),
			(value) => value.join(",") === expected,
		);
		expect([...paths].sort().join(",")).toBe(expected);
	} finally {
		for (const reporter of reporters) reporter.close();
		camera.close();
		screen.close();
		origin.close();
		installed.close();
	}
});

test("a reporter for another catalog at a path in use publishes nothing", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const origin = new Origin.Producer();
	const paths = announced(origin);
	const catalog = new Signal<Catalog.Root | undefined>({ echo: { path: "viewers" } } as Catalog.Root);
	const a = watched(origin, "room/a.hang", catalog);
	const b = watched(origin, "room/b.hang", catalog);
	const reporters = [
		new Echo({ broadcast: a, origin, name: "alice", sources: [source("room/a.hang", { video: { frames: 2 } })] }),
		new Echo({ broadcast: b, origin, name: "alice", sources: [source("room/b.hang", { video: { frames: 100 } })] }),
	];
	try {
		await waitFor(
			() => [...paths],
			(value) => value.join(",") === "room/viewers/alice.echo",
		);
		expect([...paths]).toEqual(["room/viewers/alice.echo"]);
		// Only the first catalog's counts, never a sum across catalogs.
		expect((await read(origin, "room/viewers/alice.echo", clock)) as unknown).toEqual({
			transport: { uptime: Duration.secs(1) },
			renditions: { video: { frames: 2 } },
		});
	} finally {
		for (const reporter of reporters) reporter.close();
		a.close();
		b.close();
		origin.close();
		installed.close();
	}
});
