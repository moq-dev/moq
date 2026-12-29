import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { Duration, type Installed, now } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Stats } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Json from "@moq/json";
import { type Connection, Errors as NetError, Origin, Path, Time, Track } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { FakeConnection } from "../../net/src/connection/fake.test-util.ts";
import { Broadcast, type BroadcastProps } from "./broadcast.ts";
import { serveCatalog } from "./catalog.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

// Effects and signal writes coalesce onto microtasks, so a chain of registration -> config -> catalog
// needs a few flushes to settle.
const flush = () => new Promise<void>((resolve) => queueMicrotask(resolve));
async function settle(times = 5): Promise<void> {
	for (let i = 0; i < times; i++) await flush();
}

// Read the current catalog by seeding a fresh subscriber (CatalogProducer seeds each one).
async function readCatalog(broadcast: Broadcast): Promise<Catalog.Root | undefined> {
	const effect = new Effect();
	const track = new Track.Producer("catalog.json", { timescale: Time.Timescale.MILLI });
	serveCatalog(broadcast.catalog, track, effect);
	const catalog = (await new Json.Snapshot.Consumer<Catalog.Root>({ track }).latest())?.value;
	effect.close();
	return catalog;
}

const videoConfig: Catalog.VideoConfig = { codec: "avc1.640028", container: { kind: "legacy" } };
const audioConfig: Catalog.AudioConfig = {
	codec: "opus",
	sampleRate: Catalog.u53(48000),
	numberOfChannels: Catalog.u53(2),
	container: { kind: "legacy" },
};

const parity = (await Bun.file(new URL("../../../rs/hang/fixtures/catalog-parity.json", import.meta.url)).json()) as {
	catalog: unknown;
	refused?: boolean;
}[];

for (const kind of ["video", "audio", "text"] as const) {
	const fixture = parity.find((c) => {
		if (c.refused) return false;
		const entries = Catalog.RootSchema.parse(c.catalog)[kind]?.renditions;
		return entries && ["__proto__", "constructor", "toString"].every((name) => Object.hasOwn(entries, name));
	});
	if (!fixture) throw new Error(`missing shared ${kind} name fixture`);
	const configs = Catalog.RootSchema.parse(fixture.catalog)[kind]?.renditions ?? {};

	test(`shared Rust ${kind} names survive registration and the published catalog`, async () => {
		const origin = new Origin.Producer();
		const broadcast = new Broadcast({ origin, name: Path.from("names.hang") });
		try {
			const register = () =>
				Object.entries(configs).map(([name, config]) => {
					const rendition = broadcast[kind](name);
					rendition.config.set(config);
					expect(() => broadcast[kind](name)).toThrow();
					return rendition;
				});
			const registered = register();
			await settle();
			const entries = (await readCatalog(broadcast))?.[kind]?.renditions ?? {};
			expect(Object.keys(entries).sort()).toEqual(Object.keys(configs).sort());
			expect(entries).toEqual(configs);
			for (const rendition of registered) {
				expect(rendition.track.peek()?.name).toBe(rendition.name);
				rendition.close();
			}
			await settle();
			expect((await readCatalog(broadcast))?.[kind]).toBeUndefined();
			const again = register();
			await settle();
			const restored = (await readCatalog(broadcast))?.[kind]?.renditions ?? {};
			expect(Object.keys(restored).sort()).toEqual(Object.keys(configs).sort());
			expect(restored).toEqual(configs);
			for (const rendition of again) expect(rendition.track.peek()?.name).toBe(rendition.name);

			// A codec change (a format change, for text) replaces each prototype-named track under a fresh name.
			const field = kind === "text" ? "format" : "codec";
			const value = { video: "vp8", audio: "mp4a.40.2", text: "ttml" }[kind];
			const byName = new Map(again.map((rendition) => [rendition.name, rendition]));
			for (const [name, config] of Object.entries(configs)) {
				expect(config[field as keyof typeof config]).not.toBe(value);
				byName.get(name)?.config.set({ ...config, [field]: value });
			}
			await settle();
			const replaced = (await readCatalog(broadcast))?.[kind]?.renditions ?? {};
			expect(Object.keys(replaced).sort()).toEqual(Object.keys(configs).sort());
			for (const rendition of again) {
				const track = `${rendition.name}/1`;
				expect(rendition.track.peek()?.name).toBe(track);
				expect((replaced[rendition.name] as Record<string, unknown> | undefined)?.[field]).toBe(value);
				expect(replaced[rendition.name]?.track).toBe(track);
			}
		} finally {
			broadcast.close();
			origin.close();
		}
	});
}

test("shared Rust stats names survive the publisher's report builder", async () => {
	const fixture = Stats.SnapshotSchema.parse(
		await Bun.file(new URL("../../../rs/hang/fixtures/stats-snapshot.json", import.meta.url)).json(),
	);
	const origin = new Origin.Producer();
	const broadcast = new Broadcast({ origin, name: Path.from("stats-names.hang"), stats: true });
	try {
		for (const [name, stats] of Object.entries(fixture.renditions ?? {})) {
			const rendition = broadcast.video(name);
			rendition.config.set(videoConfig);
			rendition.stats.set(stats);
		}
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected a network producer");
		const consumer = new Json.Snapshot.Consumer<Stats.Snapshot>({
			track: net.track("stats.json"),
			schema: Stats.SnapshotSchema,
		});
		try {
			await settle();
			await clock.advance(Duration.millis(1000));
			const reported = (await consumer.latest())?.value.renditions ?? {};
			expect(Object.keys(reported).sort()).toEqual(Object.keys(fixture.renditions ?? {}).sort());
			expect(reported).toEqual(fixture.renditions ?? {});
		} finally {
			consumer.close();
		}
	} finally {
		broadcast.close();
		origin.close();
	}
});

test("sibling broadcasts on one page advertise the same capture clock", async () => {
	const origin = new Origin.Producer();
	const camera = new Broadcast({ enabled: true, origin, name: Path.from("participant/camera.hang") });
	const screen = new Broadcast({ enabled: true, origin, name: Path.from("participant/screen.hang") });
	try {
		camera.video("video").config.set(videoConfig);
		screen.video("video").config.set(videoConfig);
		await settle();
		const cameraClock = (await readCatalog(camera))?.sync?.clock;
		const screenClock = (await readCatalog(screen))?.sync?.clock;
		if (!cameraClock || !screenClock) throw new Error("siblings must advertise their page clock");
		expect(cameraClock).toEqual(screenClock);
		const captured = 1_000_000;
		expect(Catalog.wallClockTime(cameraClock, captured, 1_000_000)).toEqual(
			Catalog.wallClockTime(screenClock, captured, 1_000_000),
		);
	} finally {
		camera.close();
		screen.close();
		origin.close();
	}
});

test("folds video and audio renditions into the catalog by full track name", async () => {
	const rotation = new Signal(90);
	const broadcast = new Broadcast({
		origin: undefined,
		display: { width: 1920, height: 1080 },
		flip: true,
		rotation,
	});

	broadcast.video("video/hd").config.set(videoConfig);
	broadcast.audio("audio/data").config.set(audioConfig);
	await settle();

	const catalog = await readCatalog(broadcast);
	expect(catalog?.video?.renditions["video/hd"]?.codec).toBe("avc1.640028");
	// The catalog display is the size to render at, so a quarter turn swaps the captured size.
	expect(Number(catalog?.video?.display?.width)).toBe(1080);
	expect(Number(catalog?.video?.display?.height)).toBe(1920);
	expect(catalog?.video?.flip).toBe(true);
	expect(catalog?.video?.rotation).toBe(90);
	expect(catalog?.audio?.renditions["audio/data"]?.codec).toBe("opus");

	rotation.set(270);
	await settle();
	const turned = await readCatalog(broadcast);
	expect(turned?.video?.rotation).toBe(270);
	expect(Number(turned?.video?.display?.width)).toBe(1080);
	expect(Number(turned?.video?.display?.height)).toBe(1920);

	rotation.set(0);
	await settle();
	const upright = await readCatalog(broadcast);
	expect(upright?.video?.rotation).toBeUndefined();
	expect(Number(upright?.video?.display?.width)).toBe(1920);
	expect(Number(upright?.video?.display?.height)).toBe(1080);

	broadcast.close();
});

test("a rendition with an undefined config is omitted from the catalog", async () => {
	const broadcast = new Broadcast({ origin: undefined });

	const hd = broadcast.video("video/hd");
	const sd = broadcast.video("video/sd");
	hd.config.set(videoConfig);
	sd.config.set(videoConfig);
	await settle();

	let catalog = await readCatalog(broadcast);
	expect(Object.keys(catalog?.video?.renditions ?? {})).toEqual(["video/hd", "video/sd"]);

	// Clearing one config drops just that entry.
	sd.config.set(undefined);
	await settle();
	catalog = await readCatalog(broadcast);
	expect(Object.keys(catalog?.video?.renditions ?? {})).toEqual(["video/hd"]);

	// Clearing the last leaves no defined configs, so the whole section is deleted.
	hd.config.set(undefined);
	await settle();
	catalog = await readCatalog(broadcast);
	expect(catalog?.video).toBeUndefined();

	broadcast.close();
});

test("a duplicate track name throws across both kinds", () => {
	const broadcast = new Broadcast({ origin: undefined });

	broadcast.video("video/hd");
	expect(() => broadcast.video("video/hd")).toThrow();
	// The single registry enforces uniqueness across video and audio.
	expect(() => broadcast.audio("video/hd")).toThrow();

	broadcast.close();
});

test("rendition.close() unregisters the name and drops it from the catalog", async () => {
	const broadcast = new Broadcast({ origin: undefined });

	const hd = broadcast.video("video/hd");
	hd.config.set(videoConfig);
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions["video/hd"]).toBeDefined();

	hd.close();
	await settle();
	expect((await readCatalog(broadcast))?.video).toBeUndefined();

	// The name is free to register again.
	expect(() => broadcast.video("video/hd")).not.toThrow();

	broadcast.close();
});

test("out.renditions lists each registered rendition with its config and stats", async () => {
	const broadcast = new Broadcast({ origin: undefined });
	const renditions = broadcast.out.renditions;
	if (!renditions) throw new Error("expected out.renditions");
	const seen: string[][] = [];
	const effect = new Effect();
	effect.run((inner) => {
		seen.push([...inner.get(renditions).keys()]);
	});

	const hd = broadcast.video("video/hd");
	const audio = broadcast.audio("audio");
	await settle();
	expect(seen.at(-1)).toEqual(["video/hd", "audio"]);

	const info = renditions.peek().get("video/hd");
	expect(info?.kind).toBe("video");
	if (info?.kind !== "video") throw new Error("expected video");
	expect(info.config.peek()).toBeUndefined();
	hd.config.set(videoConfig);
	hd.stats.set({ frames: 3, bytes: 300 });
	// The view reads what the producer writes.
	expect(info.config.peek()?.codec).toBe(videoConfig.codec);
	expect(info.stats.peek()).toEqual({ frames: 3, bytes: 300 });

	hd.close();
	await settle();
	expect(seen.at(-1)).toEqual(["audio"]);

	audio.close();
	await settle();
	expect(seen.at(-1)).toEqual([]);

	effect.close();
	broadcast.close();
});

test("hands the producer to the rendition without a subscriber and clears it when the track closes", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("test.hang") });
	await settle();

	const rendition = broadcast.video("video");
	await settle();

	// Encoding needs no subscriber, so its groups wait in the cache for a late one.
	const track = rendition.track.peek();
	expect(track).toBeDefined();

	// Closing the producer (encoder error / teardown) clears the signal, with no lingering effect watching it.
	track?.finish();
	track?.close();
	await settle();
	expect(rendition.track.peek()).toBeUndefined();

	broadcast.close();
});

// The audio encoder ends its epoch whenever its track changes, so another rendition's rename must
// not take the track away even for a microtask.
test("renaming one rendition leaves the others' producers in place", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("test.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	const audio = broadcast.audio("audio");
	audio.config.set(audioConfig);
	await settle();

	const track = audio.track.peek();
	expect(track).toBeDefined();
	const seen: unknown[] = [];
	const dispose = audio.track.subscribe((value) => seen.push(value));

	video.config.set({ ...videoConfig, codec: "vp8" });
	await settle();
	expect(video.track.peek()?.name).toBe("video/1");
	expect(seen).toEqual([]);
	expect(audio.track.peek()).toBe(track);

	dispose();
	broadcast.close();
});

test("on demand hands the producer to the rendition only while a subscriber is attached", async () => {
	const broadcast = new Broadcast({
		enabled: true,
		origin: new Origin.Producer(),
		name: Path.from("test.hang"),
		onDemand: "all",
	});
	await settle();

	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");

	const rendition = broadcast.video("video");
	await settle();
	expect(rendition.track.peek()).toBeUndefined();

	const subscriber = net.track("video").subscribe();
	await settle();
	const track = rendition.track.peek();
	expect(track).toBeDefined();

	// The last subscriber leaving takes it back, but the broadcast keeps the track open for the next one.
	subscriber.close();
	await settle();
	expect(rendition.track.peek()).toBeUndefined();
	expect(track?.closed.peek()).toBeUndefined();

	const again = net.track("video").subscribe();
	await settle();
	expect(rendition.track.peek()).toBe(track);

	again.close();
	broadcast.close();
});

test("serves the catalog through a shared static track", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("test.hang") });
	broadcast.video("video").config.set(videoConfig);
	await settle();

	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");

	const reader = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
	const catalog = (await reader.latest())?.value;
	expect(catalog?.video?.renditions.video?.codec).toBe("avc1.640028");

	// Dropping the subscriber closes the served track; the broadcast keeps running for the next viewer.
	reader.close();
	await settle();
	expect(broadcast.out.active.peek()).toBe(net);

	broadcast.close();
});

// Regression: the catalog was served from the moment the origin existed, so the snapshots published
// while renditions resolved stayed on the track and a subscriber could start from a partial one.
test("serves no catalog until announced, so the first snapshot is the one at announce time", async () => {
	const announce = new Signal(false);
	const broadcast = new Broadcast({
		enabled: true,
		origin: new Origin.Producer(),
		name: Path.from("test.hang"),
		announce,
	});
	await settle();

	// Renditions resolve in separate ticks while unannounced.
	broadcast.video("video").config.set(videoConfig);
	await settle();
	broadcast.audio("audio").config.set(audioConfig);
	await settle();

	announce.set(true);
	await settle();

	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");

	const subscriber = net.track(Broadcast.CATALOG_TRACK).subscribe({ ranges: [{}] });
	const group = await subscriber.ordered().nextGroup();
	// Reaching back over every group, the oldest is also the newest: nothing was published before it.
	expect(group?.start).toBe((await subscriber.largest())?.group);
	const catalog = (await group
		?.readFrame()
		.then((frame) => frame && JSON.parse(new TextDecoder().decode(frame.payload)))) as Catalog.Root;
	expect(Object.keys(catalog.video?.renditions ?? {})).toEqual(["video"]);
	expect(Object.keys(catalog.audio?.renditions ?? {})).toEqual(["audio"]);

	broadcast.close();
});

// Regression: a re-announce re-created the catalog track, restarting its group sequence under the
// same identity, so a resumed viewer mistook the new catalog for the old one. Turning the announce off
// withdraws the route at once and keeps it, broadcast and identity, for the next announce.
test("a re-announce continues the catalog's group sequence", async () => {
	const announce = new Signal(true);
	const broadcast = new Broadcast({
		enabled: true,
		origin: new Origin.Producer(),
		name: Path.from("test.hang"),
		announce,
	});
	broadcast.video("video").config.set(videoConfig);
	await settle();

	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");
	const announced = broadcast.in.origin.peek()?.follow(broadcast.name.peek());
	const first = net.track(Broadcast.CATALOG_TRACK).subscribe().ordered();
	const start = (await first.nextGroup())?.start;
	if (start === undefined) throw new Error("expected the first catalog");
	const identity = announced?.active.peek()?.identity;
	expect(identity).toBeDefined();

	announce.set(false);
	await settle();
	expect(announced?.active.peek()).toBeUndefined();
	broadcast.audio("audio").config.set(audioConfig);
	await settle();
	announce.set(true);
	await settle();

	// The follower continues the same identity, the same track keeps serving, and its newest group
	// is past the first.
	expect(announced?.active.peek()?.identity).toBe(identity);
	expect(broadcast.out.active.peek()).toBe(net);
	const group = await first.nextGroup();
	expect(group?.start).toBeGreaterThan(start);
	const catalog = (await group
		?.readFrame()
		.then((frame) => frame && JSON.parse(new TextDecoder().decode(frame.payload)))) as Catalog.Root;
	expect(Object.keys(catalog.audio?.renditions ?? {})).toEqual(["audio"]);

	first.close();
	announced?.close();
	broadcast.close();
});

// Regression: any rendition change re-created every rendition's track, so the next append restarted
// a live track's group sequence.
test("a rendition keeps its track across rendition changes", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("test.hang") });
	const video = broadcast.video("video");
	await settle();

	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");
	const subscriber = net.track("video").subscribe();
	await settle();
	const track = video.track.peek();
	if (!track) throw new Error("expected the demanded track");
	track.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).finish();

	// Registering another rendition leaves this one's track alone.
	const audio = broadcast.audio("audio");
	await settle();
	expect(video.track.peek()).toBe(track);

	// So does closing a rendition and registering its name again.
	video.close();
	await settle();
	const again = broadcast.video("video");
	await settle();
	expect(again.track.peek()).toBe(track);
	expect(track.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(1) }).start).toBe(1n);

	// The name keeps its kind.
	again.close();
	expect(() => broadcast.audio("video")).toThrow("registered as video");

	audio.close();
	subscriber.close();
	broadcast.close();
});

// A publisher that stops ends its content: closing the broadcast finishes the catalog and every
// rendition track before taking the broadcast offline, so a reader such as a recorder drains to
// their end rather than reading an abort.
test("closing the broadcast finishes its catalog and renditions", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("test.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();

	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");
	const catalog = net.track(Broadcast.CATALOG_TRACK).subscribe();
	const media = net.track("video").subscribe();
	await settle();
	const track = video.track.peek();
	if (!track) throw new Error("expected the demanded track");
	track.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).finish();
	await settle();

	broadcast.close();
	expect((await catalog.finished()).group).toBeGreaterThan(0n);
	expect(await media.finished()).toEqual({ group: 1n, frame: 0 });

	catalog.close();
	media.close();
});

test("a rendition name may change kind on a new network broadcast", async () => {
	const name = new Signal(Path.from("one.hang"));
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name });
	const video = broadcast.video("x");
	await settle();
	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");
	const subscriber = net.track("x").subscribe();
	await settle();
	video.close();
	expect(() => broadcast.audio("x")).toThrow("registered as video");

	// A new network broadcast holds no track for the name, so any kind may take it.
	name.set(Path.from("two.hang"));
	await settle();
	expect(() => broadcast.audio("x")).not.toThrow();

	subscriber.close();
	broadcast.close();
});

// A replacement encoder gets a fresh track name while its catalog ID and broadcast stay stable.
test("replacing a closed rendition track keeps the broadcast and publishes a fresh track name", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("test.hang") });
	const video = broadcast.video("video");
	await settle();

	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");
	const first = net.track("video").subscribe();
	await settle();
	const track = video.track.peek();
	if (!track) throw new Error("expected the demanded track");

	// The encoder wrote, then failed.
	track.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).finish();
	track.close();
	video.close();
	await settle();

	const again = broadcast.video("video");
	again.config.set(videoConfig);
	await settle();
	const next = broadcast.out.active.peek();
	expect(next).toBeDefined();
	expect(next).toBe(net);
	if (!next) throw new Error("expected the network producer");

	// The replacement starts its sequences over under the new track name.
	const config = (await readCatalog(broadcast))?.video?.renditions.video;
	if (!config?.track) throw new Error("expected replacement track in catalog");
	expect(config.track).not.toBe("video");
	const second = next.track(config.track).subscribe();
	await settle();
	const replacement = again.track.peek();
	expect(replacement).toBeDefined();
	expect(replacement).not.toBe(track);
	expect(replacement?.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).start).toBe(
		0n,
	);

	first.close();
	second.close();
	broadcast.close();
});

test("changing maxAge publishes a new network broadcast", async () => {
	const maxAge = new Signal<Duration | null | undefined>(Duration.millis(1000));
	const broadcast = new Broadcast({
		enabled: true,
		origin: new Origin.Producer(),
		name: Path.from("test.hang"),
		maxAge,
	});
	broadcast.video("video");
	await settle();
	const before = broadcast.out.active.peek();

	// A track's retention is fixed at creation, so the tracks move to a fresh broadcast.
	maxAge.set(Duration.millis(2000));
	await settle();
	const after = broadcast.out.active.peek();
	expect(after).toBeDefined();
	expect(after).not.toBe(before);
	expect((await after?.track("video").info())?.maxAge).toEqual(Duration.millis(2000));

	// Omitted is the media max age, and null is no publisher limit.
	maxAge.set(undefined);
	await settle();
	expect((await broadcast.out.active.peek()?.track("video").info())?.maxAge).toEqual(Container.MAX_AGE);
	maxAge.set(null);
	await settle();
	expect((await broadcast.out.active.peek()?.track("video").info())?.maxAge).toBeNull();

	broadcast.close();
});

test("the catalog track stays fresh as long as the media", async () => {
	// A viewer holding each catalog update until its timestamp plays as far behind as the media.
	for (const [maxAge, expected] of [
		[undefined, Container.MAX_AGE],
		[Duration.secs(5), Duration.secs(5)],
		[null, null],
	] as const) {
		const broadcast = new Broadcast({
			enabled: true,
			origin: new Origin.Producer(),
			name: Path.from("test.hang"),
			maxAge,
		});
		await settle();
		const info = await broadcast.out.active.peek()?.track(Broadcast.CATALOG_TRACK).info();
		expect(info?.maxAge).toEqual(expected);
		broadcast.close();
	}
});

test("keeps the current catalog snapshot for a reconnecting viewer", async () => {
	try {
		const broadcast = new Broadcast({
			enabled: true,
			origin: new Origin.Producer(),
			name: Path.from("test.hang"),
		});
		broadcast.video("video").config.set(videoConfig);
		await settle();

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected a network producer once connected");

		const first = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		expect((await first.latest())?.value.video).toBeDefined();
		first.close();

		// A reconnect past the idle cache window must still receive the live track's newest
		// snapshot instead of waiting forever for an edit that may never come.
		await clock.advance(Duration.millis(60_000));
		const second = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		expect((await second.latest())?.value.video).toBeDefined();
		second.close();

		broadcast.close();
	} finally {
	}
});

test("registering a sibling after an encoder failure keeps the network broadcast", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("failure.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();
	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected network broadcast");
	const subscriber = net.track("video").subscribe();
	try {
		await settle();
		const track = video.track.peek();
		if (!track) throw new Error("expected demanded video track");
		track.close();
		await settle();
		broadcast.audio("audio/new").config.set(audioConfig);
		await settle();
		expect(broadcast.out.active.peek()).toBe(net);
	} finally {
		subscriber.close();
		broadcast.close();
	}
});

// A name always means the same content, so a served rendition whose decoder identity changes moves to
// a fresh track name under the same catalog ID and identity, ending the old track on its old identity.
// Fields a decoder needn't reinitialize for update the served track in place.
test("a served decoder identity change moves the rendition to a fresh track name", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("identity.hang") });
	const video = broadcast.video("video");
	const sized = {
		...videoConfig,
		codedWidth: Catalog.u53(1280),
		codedHeight: Catalog.u53(720),
		bitrate: Catalog.u53(1_000_000),
		framerate: 30,
	};
	video.config.set(sized);
	await settle();

	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");
	const announced = broadcast.in.origin.peek()?.follow(broadcast.name.peek());
	const identity = announced?.active.peek()?.identity;
	const catalog = new Json.Snapshot.Consumer<Catalog.Root>({
		track: net.track(Broadcast.CATALOG_TRACK),
	});
	const first = net.track("video").subscribe();
	try {
		expect((await catalog.latest())?.value.video?.renditions.video?.track).toBeUndefined();
		await settle();
		const track = video.track.peek();
		if (!track) throw new Error("expected the demanded track");
		track.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).finish();

		// Bitrate, frame rate, and coded size move either way on the served track.
		for (const update of [
			{ bitrate: Catalog.u53(250_000), framerate: 15 },
			{ codedWidth: Catalog.u53(1920), codedHeight: Catalog.u53(1080), bitrate: Catalog.u53(4_000_000) },
			{ codedWidth: Catalog.u53(640), codedHeight: Catalog.u53(360) },
		]) {
			video.config.set({ ...sized, ...update });
			await settle();
			const config = (await catalog.latest())?.value.video?.renditions.video;
			expect(config).toMatchObject(update);
			expect(config?.track).toBeUndefined();
			expect(video.track.peek()).toBe(track);
		}

		// A codec change is a new identity.
		video.config.set({ ...sized, codec: "vp8" });
		await settle();
		const config = (await catalog.latest())?.value.video?.renditions.video;
		expect(config?.track).toBe("video/1");
		expect(config?.codec).toBe("vp8");
		expect(track.closed.peek()).toBeNull();
		// The replacement is handed over at once, with or without a subscriber.
		expect(video.track.peek()?.name).toBe("video/1");
		expect(broadcast.out.active.peek()).toBe(net);
		expect(announced?.active.peek()?.identity).toBe(identity);

		const second = net.track("video/1").subscribe();
		await settle();
		const replacement = video.track.peek();
		expect(replacement?.name).toBe("video/1");
		expect(
			replacement?.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).start,
		).toBe(0n);

		// So is a display aspect change, which moves it again rather than redefining the second name.
		video.config.set({
			...sized,
			codec: "vp8",
			displayAspectWidth: Catalog.u53(4),
			displayAspectHeight: Catalog.u53(3),
		});
		await settle();
		expect((await catalog.latest())?.value.video?.renditions.video?.track).toBe("video/2");
		expect(replacement?.closed.peek()).toBeNull();
		second.close();
	} finally {
		first.close();
		announced?.close();
		broadcast.close();
	}
});

// The counter skips every name this broadcast already uses, including an application's own sections.
test("a minted track name skips names already in the catalog", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("collide.hang") });
	broadcast.audio("video/1").config.set(audioConfig);
	broadcast.catalog.mutate((catalog) => {
		catalog.json = { tracks: { meta: { mode: "stream", track: "video/2" } } };
		catalog.thumbnail = {
			renditions: {
				preview: { mime: "image/png", width: Catalog.u53(320), height: Catalog.u53(180), track: "video/3" },
			},
		};
	});
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();

	video.config.set({ ...videoConfig, codec: "vp8" });
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/4");

	broadcast.close();
});

// A removed rendition keeps its network track, so its name stays taken even if it never had a config.
test("a minted track name skips a removed rendition's track", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("removed.hang") });
	const removed = broadcast.video("video/1");
	await settle();
	removed.close();
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();

	video.config.set({ ...videoConfig, codec: "vp8" });
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/2");
	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");
	const subscriber = net.track("video/2").subscribe();
	await settle();
	expect(video.track.peek()?.name).toBe("video/2");

	subscriber.close();
	broadcast.close();
});

// A minted name belongs to its rendition's media, so registering it as an ID fails loud.
test("registering a replacement track's name throws", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("owned.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();
	video.config.set({ ...videoConfig, codec: "vp8" });
	await settle();
	video.config.set({ ...videoConfig, codec: "vp9" });
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/2");

	// Both the current replacement and a retired one stay owned.
	expect(() => broadcast.video("video/2")).toThrow("replacement track");
	expect(() => broadcast.video("video/1")).toThrow("replacement track");
	// A sibling still registers and serves.
	broadcast.audio("audio").config.set(audioConfig);
	await settle();
	expect((await readCatalog(broadcast))?.audio?.renditions.audio?.codec).toBe("opus");

	broadcast.close();
});

// A replacement minted before its rendition ever had a config is never served, but still owns its name.
test("a replacement track name is never reused, even one never served", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("unserved.hang") });
	let video = broadcast.video("video");
	await settle();
	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");

	// Fail the rendition on its current track, then register a replacement for it.
	const fail = async (name: string) => {
		const sub = net.track(name).subscribe();
		await settle();
		video.track.peek()?.close();
		video.close();
		await settle();
		sub.close();
		video = broadcast.video("video");
		await settle();
	};
	await fail("video");
	await fail("video/1");
	await fail("video/2");
	expect(net.track("video/3").subscribe()).toBeDefined();
	expect(() => broadcast.video("video/1")).toThrow("replacement track");

	video.config.set(videoConfig);
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/3");

	broadcast.close();
});

test("a rendition config pointing at another track is refused", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("remote.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();

	// A remote reference would send viewers to media this publisher never writes.
	video.config.set({
		...videoConfig,
		codec: "vp8",
		broadcast: "source" as Catalog.RelativeBroadcast,
		track: "video",
	});
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.codec).toBe(videoConfig.codec);

	video.config.set({ ...videoConfig, codec: "vp8" });
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.codec).toBe("vp8");

	broadcast.close();
});

// The served identity is a snapshot, so a producer mutating a container it shares can't rewrite it.
test("mutating a shared container still takes a fresh track name", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("shared.hang") });
	const video = broadcast.video("video");
	const container = { kind: "cmaf" as const, init: "AAAA" };
	video.config.set({ ...videoConfig, container });
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBeUndefined();

	container.init = "BBBB";
	video.config.set({ ...videoConfig, container, bitrate: Catalog.u53(1_000_000) });
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/1");

	broadcast.close();
});

test("a name returning with a different identity takes a fresh track name", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("returning.hang") });
	let audio = broadcast.audio("audio");
	audio.config.set(audioConfig);
	await settle();
	expect((await readCatalog(broadcast))?.audio?.renditions.audio?.track).toBeUndefined();

	// The same identity returns to its track, even at a lower bitrate.
	audio.close();
	await settle();
	audio = broadcast.audio("audio");
	audio.config.set({ ...audioConfig, bitrate: Catalog.u53(32_000) });
	await settle();
	expect((await readCatalog(broadcast))?.audio?.renditions.audio?.track).toBeUndefined();

	audio.close();
	await settle();
	audio = broadcast.audio("audio");
	audio.config.set({ ...audioConfig, numberOfChannels: Catalog.u53(1) });
	await settle();
	expect((await readCatalog(broadcast))?.audio?.renditions.audio?.track).toBe("audio/1");

	broadcast.close();
});

// Regression: identity was fixed only at the first announce, but an eager encoder caches groups
// before then. A codec change while unannounced kept the name, so a late subscriber or a fetch read
// the old codec's groups under the new catalog config.
test("identity changes before the first announce take a fresh track name", async () => {
	const announce = new Signal(false);
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("unserved.hang"), announce });
	const video = broadcast.video("video");
	video.config.set({ ...videoConfig, bitrate: Catalog.u53(1_000_000) });
	await settle();
	// The encoder writes before anyone can find the broadcast.
	const cached = video.track.peek();
	if (!cached) throw new Error("expected the track to be handed over before the first announce");
	cached.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).finish();

	// Everything except identity still updates the track in place.
	video.config.set({ ...videoConfig, bitrate: Catalog.u53(500_000) });
	await settle();
	expect(video.track.peek()).toBe(cached);

	video.config.set({ ...videoConfig, codec: "vp8", bitrate: Catalog.u53(500_000) });
	await settle();
	expect(cached.closed.peek()).toBeDefined();

	announce.set(true);
	await settle();
	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer once connected");
	const catalog = new Json.Snapshot.Consumer<Catalog.Root>({
		track: net.track(Broadcast.CATALOG_TRACK),
	});
	const config = (await catalog.latest())?.value.video?.renditions.video;
	expect(config?.codec).toBe("vp8");
	expect(config?.bitrate).toBe(Catalog.u53(500_000));
	expect(config?.track).toBe("video/1");

	// The replacement starts empty, so no group from the old codec reads under the new config.
	const replacement = video.track.peek();
	expect(replacement?.name).toBe("video/1");
	expect(replacement?.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).start).toBe(
		0n,
	);

	broadcast.close();
});

test("stats names a track in the catalog and reports each listed rendition while subscribed", async () => {
	const stats = new Signal(false);
	const probe = new Signal({ rtt: Duration.millis(12.7) });
	const broadcast = new Broadcast({
		enabled: true,
		origin: new Origin.Producer(),
		name: Path.from("test.hang"),
		stats,
		probe,
		transport: "websocket",
		sample: {
			at: now(),
			bytesSent: 2_000,
			bytesLost: 0,
			packetsLost: 0,
			estimatedSendRate: 1234.5,
			creditStalls: 3,
			creditStalled: Duration.millis(27.9),
		},
	});
	try {
		const video = broadcast.video("video");
		video.config.set(videoConfig);
		video.stats.set({ frames: 3, bytes: 300, keyframes: 1, skipped: 2, bitrate: 1_000_000 });
		// A rendition without a config is not in the catalog, so it is not reported either.
		broadcast.audio("audio").stats.set({ frames: 1 });
		await settle();
		expect((await readCatalog(broadcast))?.stats).toBeUndefined();

		stats.set(true);
		await settle();
		expect((await readCatalog(broadcast))?.stats).toEqual({ track: "stats.json" });

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected a network producer once connected");
		const consumer = new Json.Snapshot.Consumer<Stats.Snapshot>({
			track: net.track("stats.json"),
			schema: Stats.SnapshotSchema,
		});
		await settle();
		await clock.advance(Duration.millis(1000));
		// Sub-millisecond durations are floored on the wire.
		expect((await consumer.latest())?.value as unknown).toEqual({
			transport: {
				uptime: Duration.secs(1),
				age: Duration.secs(1),
				rtt: Duration.millis(12),
				sentBytes: 2_000,
				transport: "websocket",
				creditStalls: 3,
				creditStalled: Duration.millis(27),
				lostBytes: 0,
				lostPackets: 0,
				rate: 1234,
			},
			renditions: { video: { frames: 3, bytes: 300, keyframes: 1, skipped: 2, bitrate: 1_000_000 } },
		});
		consumer.close();

		stats.set(false);
		await settle();
		expect((await readCatalog(broadcast))?.stats).toBeUndefined();
	} finally {
		broadcast.close();
	}
});

test("an unsubscribed stats track writes nothing", async () => {
	const broadcast = new Broadcast({
		enabled: true,
		origin: new Origin.Producer(),
		name: Path.from("test.hang"),
		stats: true,
	});
	try {
		const video = broadcast.video("video");
		video.config.set(videoConfig);
		video.stats.set({ frames: 1 });
		await settle();
		await clock.advance(Duration.millis(3000));

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected a network producer once connected");
		const subscriber = net.track("stats.json").subscribe();
		await settle();
		await clock.advance(Duration.millis(1000));
		// Nothing was written while nobody subscribed, so the first report opens the first group.
		expect((await subscriber.recvGroup())?.start).toBe(0n);
		subscriber.close();
	} finally {
		broadcast.close();
	}
});

test("echoPath solicits feedback in the catalog unless it walks above the root", async () => {
	const echoPath = new Signal<Path.Relative | undefined>(Path.normalizeRelative("viewers"));
	const name = new Signal(Path.from("room/live.hang"));
	const broadcast = new Broadcast({ origin: undefined, name, echoPath });
	try {
		await settle();
		expect((await readCatalog(broadcast))?.echo as unknown).toEqual({ path: "viewers" });

		// From `room/live.hang`, `../../viewers` walks above the root, which every viewer refuses.
		echoPath.set(Path.normalizeRelative("../../viewers"));
		await settle();
		expect((await readCatalog(broadcast))?.echo).toBeUndefined();

		// A deeper name brings the same path back within the root.
		name.set(Path.from("org/room/live.hang"));
		await settle();
		expect((await readCatalog(broadcast))?.echo as unknown).toEqual({ path: "../../viewers" });

		echoPath.set(undefined);
		await settle();
		expect((await readCatalog(broadcast))?.echo).toBeUndefined();
	} finally {
		broadcast.close();
	}
});

test("the catalog declares the longest group as the join interval once it lists media", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("join.hang") });
	const video = broadcast.video("video/hd");
	video.join.set(Duration.millis(2000));
	const audio = broadcast.audio("audio/data");
	audio.join.set(Duration.millis(20));
	broadcast.text("captions/en").config.set({ format: "vtt", container: { kind: "legacy" } } as Catalog.TextConfig);
	await settle();

	// Nothing but text is listed, so no interval is declared yet, while the clock already is.
	const before = await readCatalog(broadcast);
	expect(before?.sync?.interval).toBeUndefined();
	expect(before?.sync?.clock).toBeDefined();

	// Audio lists first, yet the video registered beside it has the longer group, which wins.
	audio.config.set(audioConfig);
	await settle();
	const catalog = await readCatalog(broadcast);
	expect(catalog?.sync?.interval).toEqual(Catalog.u53(2000));
	expect(catalog?.sync?.clock).toEqual(before?.sync?.clock);
	expect(catalog?.audio?.renditions["audio/data"]).not.toHaveProperty("hls");

	// No record tracks reserve a name any more.
	expect(() => broadcast.audio("video/hd.hls")).not.toThrow();
	broadcast.close();
});

test("the join interval stays fixed for the network broadcast", async () => {
	const name = new Signal(Path.from("fixed.hang"));
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name });
	const video = broadcast.video("video");
	video.join.set(Duration.millis(2000));
	video.config.set(videoConfig);
	await settle();
	expect((await readCatalog(broadcast))?.sync?.interval).toBe(Catalog.u53(2000));

	// A longer GOP, from a config change or a later rendition, leaves the declared grid alone.
	video.join.set(Duration.millis(4000));
	const later = broadcast.video("video/later");
	later.join.set(Duration.millis(6000.5));
	later.config.set(videoConfig);
	await settle();
	expect((await readCatalog(broadcast))?.sync?.interval).toBe(Catalog.u53(2000));

	// A new network broadcast declares again, rounding up to whole milliseconds.
	name.set(Path.from("renamed.hang"));
	await settle();
	expect((await readCatalog(broadcast))?.sync?.interval).toBe(Catalog.u53(6001));
	broadcast.close();
});

test("an audio-only broadcast declares its join, and no join declares nothing", async () => {
	const broadcast = new Broadcast({ enabled: true, origin: new Origin.Producer(), name: Path.from("audio.hang") });
	const audio = broadcast.audio("audio");
	audio.join.set(Duration.millis(0));
	audio.config.set(audioConfig);
	await settle();
	// A zero join is no positive spacing, so nothing is promised.
	expect((await readCatalog(broadcast))?.sync?.interval).toBeUndefined();

	// A later listing tries again once a duration is known.
	audio.join.set(Duration.millis(20));
	await settle();
	expect((await readCatalog(broadcast))?.sync?.interval).toBe(Catalog.u53(20));
	broadcast.close();
});

// An HLS export reads the media tracks directly, so on demand it needs the interval before anything
// is encoded, and its subscription to the media is what starts the encode.
test("an on-demand rendition declares the interval before encoding, and a media subscriber starts it", async () => {
	const broadcast = new Broadcast({
		enabled: true,
		origin: new Origin.Producer(),
		name: Path.from("ondemand.hang"),
		onDemand: "all",
	});
	const video = broadcast.video("video");
	video.join.set(Duration.millis(2000));
	video.config.set(videoConfig);
	await settle();
	const net = broadcast.out.active.peek();
	if (!net) throw new Error("expected a network producer");

	expect(video.track.peek()).toBeUndefined();
	const catalog = await readCatalog(broadcast);
	expect(catalog?.sync?.interval).toBe(Catalog.u53(2000));
	expect(catalog?.video?.renditions.video).not.toHaveProperty("hls");

	const media = net.track("video").subscribe();
	await settle();
	expect(video.track.peek()).toBeDefined();
	media.close();
	await settle();
	expect(video.track.peek()).toBeUndefined();
	broadcast.close();
});

// Identity follows hang's `same_identity`: interlacing reinitializes a video decoder.
test("an interlacing change takes a fresh track name", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("interlaced.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();
	video.config.set({ ...videoConfig, interlaced: true });
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/1");
	expect(video.track.peek()?.name).toBe("video/1");

	broadcast.close();
});

// Names belong to one network broadcast, so a new one serves each rendition under its ID again.
test("a new network broadcast starts every track name over", async () => {
	const name = new Signal(Path.from("one.hang"));
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();
	video.config.set({ ...videoConfig, codec: "vp8" });
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/1");
	expect(() => broadcast.video("video/1")).toThrow("replacement track");

	name.set(Path.from("two.hang"));
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBeUndefined();
	expect(video.track.peek()?.name).toBe("video");
	expect(
		video.track.peek()?.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) }).start,
	).toBe(0n);
	expect(() => broadcast.video("video/1").close()).not.toThrow();

	broadcast.close();
});

// A fold that throws publishes nothing, so it must not move a track the catalog still lists.
test("a refused catalog fold renames no track", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("refused.hang") });
	const video = broadcast.video("video");
	const audio = broadcast.audio("audio");
	video.config.set(videoConfig);
	await settle();
	const track = video.track.peek();

	video.config.set({ ...videoConfig, codec: "vp8" });
	audio.config.set({ ...audioConfig, track: "elsewhere" });
	await settle();
	expect(video.track.peek()).toBe(track);
	expect(track?.closed.peek()).toBeUndefined();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.codec).toBe(videoConfig.codec);

	// Once the fold succeeds, the new identity moves to a fresh name.
	audio.config.set(audioConfig);
	await settle();
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/1");
	expect(video.track.peek()?.name).toBe("video/1");

	broadcast.close();
});

// A failure keeps the rendition down, even across a sibling's registration, until it clears. The
// rendition then recovers under a fresh track name, so its group sequence can start over.
test("a failed rendition stays down until its failure clears", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("failed.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();
	const track = video.track.peek();
	const slot = video.slot.peek();
	if (!track || !slot) throw new Error("expected a served rendition");

	const failure = new Error("encoder failed");
	slot.error.set(failure);
	await settle();
	expect(broadcast.out.error.peek()).toBe(failure);
	expect(broadcast.out.renditions.peek().get("video")?.error.peek()).toBe(failure);
	expect(track.closed.peek()).toBeInstanceOf(NetError.Dropped);
	expect(video.track.peek()).toBeUndefined();
	broadcast.audio("audio").config.set(audioConfig);
	await settle();
	expect(video.track.peek()).toBeUndefined();
	// Only the failed rendition reports it.
	expect(broadcast.out.renditions.peek().get("audio")?.error.peek()).toBeUndefined();

	slot.error.set(undefined);
	await settle();
	expect(broadcast.out.error.peek()).toBeUndefined();
	expect(video.track.peek()?.name).toBe("video/1");
	expect((await readCatalog(broadcast))?.video?.renditions.video?.track).toBe("video/1");

	broadcast.close();
});

// A producer may close its track unfinished itself, which fails the rendition's slot the same way.
test("closing a rendition's track unfinished fails its slot", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("closed.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();
	video.track.peek()?.close();
	await settle();
	expect(video.slot.peek()?.error.peek()).toBeInstanceOf(NetError.Dropped);
	expect(broadcast.out.error.peek()).toBeInstanceOf(NetError.Dropped);

	// Unregistering the failed rendition leaves nothing wrong with the broadcast.
	video.close();
	await settle();
	expect(broadcast.out.error.peek()).toBeUndefined();

	broadcast.close();
});

// What a producer keeps for a rendition belongs to one network broadcast, so a new one starts it over.
test("a new network broadcast starts each rendition's slot over", async () => {
	const name = new Signal(Path.from("one.hang"));
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();
	const first = video.slot.peek();
	if (!first) throw new Error("expected a slot");
	first.bitrate = 1_000_000;
	first.error.set(new Error("encoder failed"));
	await settle();
	expect(video.track.peek()).toBeUndefined();

	name.set(Path.from("two.hang"));
	await settle();
	const second = video.slot.peek();
	expect(second).toBeDefined();
	expect(second).not.toBe(first);
	expect(second?.bitrate).toBe(0);
	expect(second?.error.peek()).toBeUndefined();
	expect(video.track.peek()?.name).toBe("video");
	expect(video.track.peek()?.closed.peek()).toBeUndefined();

	broadcast.close();
});

// Renaming a track for a new identity drains the old track via `slot.drain` before finishing and
// closing it, bounded by `Container.DELAY_MAX`, while handing out the replacement track right away.
test("a renamed track waits for slot.drain before closing", async () => {
	const broadcast = new Broadcast({ origin: new Origin.Producer(), name: Path.from("drain-rename.hang") });
	const video = broadcast.video("video");
	video.config.set(videoConfig);
	await settle();

	const first = video.track.peek();
	const slot = video.slot.peek();
	if (!first || !slot) throw new Error("expected a served rendition");

	const draining = Promise.withResolvers<void>();
	const drained: Track.Producer[] = [];
	slot.drain = (ending, taken) => {
		if (ending !== first || taken) return;
		drained.push(ending);
		return draining.promise;
	};

	video.config.set({ ...videoConfig, codec: "vp8" });
	await settle();

	expect(drained).toEqual([first]);
	expect(video.track.peek()?.name).toBe("video/1");
	expect(first.closed.peek()).toBeUndefined();

	draining.resolve();
	await settle();
	expect(first.closed.peek()).toBeNull();

	// A stuck drain still retires the old track after `Container.DELAY_MAX`.
	const second = video.track.peek();
	if (!second) throw new Error("expected replacement track");
	slot.drain = (ending, taken) => {
		if (ending !== second || taken) return;
		return new Promise(() => {});
	};

	video.config.set({ ...videoConfig, codec: "vp9" });
	await settle();
	expect(video.track.peek()?.name).toBe("video/2");
	expect(second.closed.peek()).toBeUndefined();

	await clock.advance(Container.DELAY_MAX);
	await settle();
	expect(second.closed.peek()).toBeNull();

	broadcast.close();
});

test("a connection supplies the origin, bandwidth, and measurements, and follows a swap", async () => {
	using first = new FakeConnection();
	using second = new FakeConnection();
	const connection = new Signal<Connection | undefined>(first);
	const broadcast = new Broadcast({ connection, name: Path.from("wired.hang") });
	try {
		await settle();
		for (const current of [first, second]) {
			connection.set(current);
			await settle();
			expect(broadcast.in.origin.peek()).toBe(current.origin.peek());
			expect(broadcast.in.bandwidth.peek()).toBe(current.allocator.peek());
			expect(broadcast.in.transport.peek()).toBe(current.transport.peek());
			const request = current.origin.peek()?.request(Path.from("wired.hang"));
			await settle();
			expect(request?.active.peek()).toBeDefined();
			request?.close();
		}
		connection.set(undefined);
		await settle();
		expect(broadcast.in.origin.peek()).toBeUndefined();
		expect(broadcast.out.active.peek()).toBeUndefined();
	} finally {
		broadcast.close();
	}
	// Borrowed: closing the broadcast leaves both connections usable.
	expect(first.closed.peek()).toBeUndefined();
	expect(second.closed.peek()).toBeUndefined();
});

// Observing a connection's probe asks its relay for PROBE updates.
test("a connection's probe is observed only while the stats track is watched", async () => {
	using connection = new FakeConnection();
	const probe = spyOn(connection.probe, "subscribe");
	const broadcast = new Broadcast({ connection, name: Path.from("probed.hang"), stats: true });
	try {
		await settle();
		expect(probe).not.toHaveBeenCalled();
		const stats = broadcast.out.active.peek()?.track("stats.json").subscribe();
		await settle();
		expect(probe).toHaveBeenCalled();
		stats?.close();
	} finally {
		broadcast.close();
		probe.mockRestore();
	}
});

test("a destination names a connection or an origin, never both or neither", () => {
	using connection = new FakeConnection();
	const origin = new Origin.Producer();
	const refused = [{}, { connection, origin }, { connection, bandwidth: connection.allocator }] as unknown[];
	for (const props of refused) expect(() => new Broadcast(props as BroadcastProps)).toThrow(TypeError);
	origin.close();
});

test("a shared control is written from either side and outlives the broadcast", async () => {
	const origin = new Origin.Producer();
	const enabled = new Signal(false);
	const broadcast = new Broadcast({ origin, enabled, name: Path.from("shared.hang") });
	expect(broadcast.enabled).toBe(enabled);
	await settle();
	expect(broadcast.out.active.peek()).toBeUndefined();
	enabled.set(true);
	await settle();
	expect(broadcast.out.active.peek()).toBeDefined();
	broadcast.name.set(Path.from("renamed.hang"));
	await settle();
	const request = origin.request(Path.from("renamed.hang"));
	await settle();
	expect(request.active.peek()).toBeDefined();
	request.close();
	broadcast.close();

	const seen: boolean[] = [];
	const dispose = enabled.subscribe((value) => seen.push(value));
	enabled.set(false);
	await settle();
	expect(seen).toEqual([false]);
	dispose();
	origin.close();
});

test("a name the origin refuses is reported until it is corrected", async () => {
	const error = spyOn(console, "error").mockImplementation(() => {});
	const origin = new Origin.Producer();
	origin.close();
	const live = new Origin.Producer();
	const current = new Signal<Origin.Table | undefined>(origin);
	const broadcast = new Broadcast({ origin: current, name: Path.from("refused.hang") });
	try {
		await settle();
		expect(broadcast.out.error.peek()?.message).toContain("closed");
		current.set(live);
		await settle();
		expect(broadcast.out.error.peek()).toBeUndefined();
		expect(broadcast.out.active.peek()).toBeDefined();
	} finally {
		broadcast.close();
		live.close();
		error.mockRestore();
	}
});
