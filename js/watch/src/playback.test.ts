import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration, now, sleepUntil, yieldNow } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { JOIN, Legacy, MAX_AGE } from "@moq/hang/container";
import { Snapshot } from "@moq/json";
import { Auth, Connection, Identity, Origin, Path, Time } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import type { Frame, RateStep } from "../../../test/audio-quality/clients/js/src/schema.ts";
import { video } from "../../../test/audio-quality/clients/js/src/video.ts";
import recorded from "../../../test/audio-quality/traces/relay-mic-stall.json";
import { Reload } from "../../net/src/connection/reload.ts";
import { fixture } from "../../net/src/fixture.test-util.ts";
import { ALPN_07 } from "../../net/src/lite/version.ts";
import { createMockTransportPair, type MockTransport } from "../../net/src/mock.ts";
import { wireOf } from "../../net/src/wire.ts";
import { QUANTUM } from "./audio/replay.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { Echo } from "./echo.ts";
import { browser, DECODE, mediaOf, type Output, PACKET, QUANTUM_MS, RATE } from "./playback.test-util.ts";
import { Player, type PlayerState } from "./player.ts";
import { type Delay, STRETCH } from "./sync.ts";
import type * as Video from "./video/index.ts";
import * as playhead from "./video/playhead.ts";
import { waitFor } from "./wait-for.test-util.ts";
import { stubGlobals } from "./webcodecs.test-util.ts";

const LINK = 2; // one-way mock transport delay, in ms
const FRAME = 40;
const GOP = 1000;
const REFRESH = 1000 / 60;
const DELAY = FRAME;
const START = 2 * PACKET;
const AUDIO = 100_000;
const LADDER = [
	{ name: "hd", height: 1080, bitrate: 4_000_000, framerate: 1000 / FRAME },
	{ name: "sd", height: 360, bitrate: 800_000, framerate: 1000 / FRAME },
];
const TOP = LADDER[0].bitrate / 0.8 + AUDIO;
const NAME = Path.from("live.hang");

function publish(
	server: Origin.Producer,
	publisher: number,
	{ timed = true, warmup, join, echo }: { timed?: boolean; warmup?: number; join?: Duration; echo?: string } = {},
) {
	const route = server.route(NAME, { identity: { id: Identity.parse(`feed-${publisher}`), epoch: 0n } });
	const { broadcast } = route;
	const media = (name: string) =>
		defined(broadcast.createTrack(name, { timescale: timed ? Time.Timescale.MICRO : undefined, maxAge: MAX_AGE }));
	const mic = media("mic");
	const audio = new Legacy.Producer(mic, new Legacy.Format("audio"));
	const pictures = LADDER.map(({ name, height }) => ({
		track: new Legacy.Producer(media(name), new Legacy.Format("video")),
		height,
	}));
	const catalog = new Snapshot.Producer<Catalog.Root>({
		track: defined(broadcast.createTrack(Catalog.TRACK)),
		deltas: false,
	});
	const root = (window: { start?: number; end?: number } = {}): Catalog.Root => ({
		...(echo ? { echo: { path: Path.normalizeRelative(echo) } } : {}),
		video: {
			renditions: Object.fromEntries(
				LADDER.map(({ name, height, bitrate, framerate }) => [
					name,
					Catalog.VideoConfigSchema.parse({
						codec: "avc1.640028",
						container: { kind: "legacy" },
						codedHeight: height,
						codedWidth: (height * 16) / 9,
						bitrate,
						framerate,
						jitter: name === "hd" ? FRAME : 2 * FRAME,
						...window,
					}),
				]),
			),
		},
		audio: {
			renditions: {
				mic: Catalog.AudioConfigSchema.parse({
					codec: "opus",
					container: { kind: "legacy" },
					sampleRate: RATE,
					numberOfChannels: 1,
					bitrate: AUDIO,
					warmup,
					...window,
				}),
			},
		},
	});
	catalog.update(root(), Time.Timestamp.unscaled(0n));
	return {
		pruneAudio(before: Duration) {
			const requests = mic.requests();
			requests.dropGroups(0n, BigInt(before.asMicros()));
			requests.close();
		},
		marker(at: Duration) {
			audio.discontinuity(at);
			for (const { track } of pictures) track.discontinuity(at);
		},
		// With a `window`, the finished renditions stay listed with it.
		finish(window?: { start: number; end: number }) {
			if (window) catalog.update(root(window), Time.Timestamp.unscaled(1n));
			audio.finish();
			for (const { track } of pictures) track.finish();
			catalog.finish();
		},
		write(timestamp: number, sound: boolean, picture: boolean) {
			const pts = Duration.millis(timestamp);
			if (sound) audio.encode(new Uint8Array([0xf8]), pts, !join || timestamp % join.asMillis() === 0); // 20 ms Opus TOC
			if (!picture) return;
			const key = timestamp % GOP === 0;
			for (const { track, height } of pictures)
				track.encode(new Uint8Array([height / 10, publisher, Number(key)]), pts, key);
		},
		close() {
			route.close();
			audio.close();
			for (const { track } of pictures) track.close();
			catalog.close();
		},
	};
}

test("a view-only token withholds Echo without redialing or dropping video", async () => {
	const { scope, clock, during } = fixture();
	clock.jump(Duration.secs(1));
	const url = new URL("https://relay.example/");
	const relay = new Origin.Producer();
	scope.defer(() => relay.close());
	const viewer = new Origin.Producer();
	scope.defer(() => viewer.close());
	const publication = publish(relay, 0, { echo: "viewers" });
	scope.defer(() => publication.close());
	const auth = new Auth.Handle();
	const credential = auth.add("view-only");
	const link = createMockTransportPair(ALPN_07);
	const [server, client] = await during(
		Promise.all([
			Connection.accept({ transport: link.server, url, publish: relay.consume(), consume: relay }),
			Connection.connect({ transport: link.client, url, consume: viewer, publish: viewer.consume(), auth }),
		]),
	);
	scope.defer(() => {
		client.abort();
		server.abort();
	});
	const requests = server.auth.requests();
	const grant = { publish: new Path.Prefixes(), subscribe: new Path.Prefixes([Path.Prefix.parse("")]) };
	void (async () => {
		for (;;) {
			const request = await requests.next();
			if (!request) return;
			request.accept(grant);
		}
	})();
	await during(credential.answered);
	const device = scope.use(browser(undefined));
	const player = new Player({
		origin: viewer,
		name: NAME,
		catalogFormat: "hang",
		delay: Duration.millis(FRAME),
		video: { canvas: device.canvas, visible: "always", backend: "2d" },
	});
	scope.defer(() => player.close());
	const echo = new Echo({ broadcast: player.broadcast, origin: viewer, name: "alice", sources: [] });
	scope.defer(() => echo.close());
	const echoes = new Set<string>();
	const listing = relay.announced();
	void (async () => {
		for (;;) {
			const event = await listing.next();
			if (!event) return;
			if (event.kind === "absent") echoes.delete(event.prefix);
			else echoes.add(event.prefix);
		}
	})();
	await during(waitFor(player.broadcast.out.catalog, (catalog) => catalog !== undefined));
	for (let timestamp = 1000; timestamp < 1200; timestamp += FRAME) {
		publication.write(timestamp, true, true);
	}
	for (let i = 0; i < 20 && (player.video.out.stats.peek()?.frames ?? 0) < 5; i++)
		await clock.advance(Duration.millis(FRAME));
	expect(player.video.out.stats.peek()?.frames).toBe(5);
	for (let i = 0; i < 5; i++) await during(yieldNow());
	expect([...echoes].filter((path) => path.endsWith("/alice.echo"))).toEqual([]);
	expect(client.closed.peek()).toBeUndefined();
});

for (const kind of ["sealed", "growing", "local", "windowed"]) {
	const sealed = kind !== "growing";
	test(`DVR plays a ${kind} recording from its retained opening through a switch`, async () => {
		const { scope, clock, during, advance } = fixture();
		clock.jump(Duration.secs(1));
		const origin = new Origin.Producer();
		scope.defer(() => origin.close());
		const source = kind === "local" ? origin : new Origin.Producer();
		if (source !== origin) scope.defer(() => source.close());
		// The retained opening is a regular group boundary, and a group per packet costs a stream each.
		const recording = publish(source, 1, { join: JOIN });
		scope.defer(() => recording.close());
		const device = scope.use(browser(undefined));
		if (source !== origin) {
			const url = new URL("https://relay.example/");
			const link = createMockTransportPair(ALPN_07);
			scope.defer(() => link.server.close());
			const sessions = await during(
				Promise.all([
					Connection.accept({ transport: link.server, url, publish: source.consume() }),
					Connection.connect({ transport: link.client, url, consume: origin }),
				]),
			);
			for (const session of sessions) scope.defer(() => session.abort());
		}
		const first = 3 * GOP;
		const end = first + 3 * GOP;
		const write = (from: number, to: number) => {
			for (let pts = from; pts < to; pts += PACKET) recording.write(pts, true, pts % FRAME === 0);
		};
		write(first, end - GOP);
		if (sealed) {
			write(end - GOP, end);
			recording.finish(kind === "windowed" ? { start: first, end } : undefined);
		}

		const target = new Signal<Video.Target | undefined>({ name: "hd" });
		const paused = new Signal(false);
		const player = new Player({
			origin,
			name: NAME,
			catalogFormat: "hang",
			mode: "dvr",
			paused,
			delay: kind === "local" ? "auto" : Duration.millis(DELAY),
			lookahead: kind === "local" ? Duration.ZERO : Duration.millis(460),
			video: { canvas: device.canvas, visible: "always", backend: "2d", target },
		});
		scope.defer(() => player.close());
		await advance(Duration.millis(DECODE));
		expect(device.refresh()?.timestamp).toBe(first * 1000);
		expect(player.sync.now()?.asMillis()).toBe(first);
		expect(player.video.out.ended.peek()).toBe(false);
		expect(player.video.out.stats.peek()?.frames).toBeLessThan((end - first) / FRAME);
		expect(player.audio.out.ended.peek()).toBe(false);
		const audible: number[] = [];
		const pictures = new Map<number, number>();
		for (let i = 0; i * QUANTUM_MS < end - first + FRAME; i++) {
			const elapsed = i * QUANTUM_MS;
			if (device.quantum()?.some((sample) => sample !== 0)) audible.push(elapsed);
			const picture = device.refresh();
			if (picture) pictures.set(picture.timestamp / 1000, picture.displayHeight);
			if (elapsed > 0 && elapsed % GOP === 0) {
				expect(player.audio.out.timestamp.peek()?.asMillis()).toBe(first + elapsed);
				expect(picture?.timestamp).toBe(Math.min(first + elapsed, end - FRAME) * 1000);
			}
			if (elapsed === GOP + 5 * FRAME) {
				target.set({ name: "sd" });
				if (!sealed) {
					write(end - GOP, end);
					recording.finish();
				}
			}
			if (elapsed === GOP + 15 * FRAME) {
				paused.set(true);
				await advance(Duration.ZERO);
				const position = player.sync.now();
				const frames = player.video.out.stats.peek()?.frames;
				const stalls = player.video.out.stats.peek()?.stalls;
				await advance(Duration.secs(10));
				expect(player.sync.now()).toEqual(position);
				expect(player.video.out.stats.peek()?.frames).toBe(frames);
				expect(player.video.out.stalled.peek()).toBe(false);
				expect(player.video.out.stats.peek()?.stalls).toBe(stalls);
				paused.set(false);
			}
			await advance(Duration.millis(QUANTUM_MS));
		}
		expect([...pictures.keys()]).toEqual(
			Array.from({ length: (end - first) / FRAME }, (_, i) => first + i * FRAME),
		);
		expect(pictures.get(first)).toBe(1080);
		expect(pictures.get(end - FRAME)).toBe(360);
		expect(audible[0]).toBeLessThan(FRAME);
		expect(audible.at(-1)).toBeGreaterThan(end - first - FRAME);
		expect(player.audio.out.stats.peek()?.skips).toBe(0);
		expect(player.video.out.ended.peek()).toBe(true);
		expect(player.audio.out.ended.peek()).toBe(true);
		expect(player.broadcast.out.status.peek()).toBe("offline");
	});
}

test("a live broadcast that finishes with its windows plays through and holds its last picture", async () => {
	const { scope, clock, advance } = fixture();
	clock.jump(Duration.secs(1));
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const publication = publish(origin, 1);
	scope.defer(() => publication.close());
	const device = scope.use(browser(undefined));
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: "hang",
		delay: Duration.millis(4 * FRAME),
		video: { canvas: device.canvas, visible: "always", backend: "2d", target: { name: "hd" } },
	});
	scope.defer(() => player.close());
	const end = 2 * GOP;
	const pictures: number[] = [];
	const watch = async (until: number) => {
		for (let at = now(); now().since(at).asMillis() < until; ) {
			const picture = device.refresh();
			if (picture && pictures.at(-1) !== picture.timestamp) pictures.push(picture.timestamp);
			await advance(Duration.millis(QUANTUM_MS));
			device.quantum();
		}
	};
	for (let pts = GOP; pts < end; pts += PACKET) {
		publication.write(pts, true, pts % FRAME === 0);
		await watch(PACKET);
	}
	const playback = player.video.source.playback.peek();
	publication.finish({ start: GOP, end });
	await watch(QUANTUM_MS);
	// The catalog closing the windows restarts nothing.
	expect(player.video.source.playback.peek()).toEqual(playback);
	await watch(GOP);
	expect(pictures).toEqual(Array.from({ length: GOP / FRAME }, (_, i) => (GOP + i * FRAME) * 1000));
	expect(player.video.out.frame.peek()?.timestamp).toBe((end - FRAME) * 1000);
	expect(player.video.out.ended.peek()).toBe(true);
	expect(player.audio.out.ended.peek()).toBe(true);
	expect(player.broadcast.out.status.peek()).toBe("offline");
});

test.each(["marker", "warmup"])("DVR starts across a sparse opening with %s", async (opening) => {
	const { scope, clock, advance } = fixture();
	clock.jump(Duration.secs(1));
	const device = scope.use(browser(undefined));
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const pruned = opening === "warmup";
	const recording = publish(origin, 1, { warmup: pruned ? 80 : undefined });
	scope.defer(() => recording.close());
	if (pruned) recording.pruneAudio(Duration.millis(GOP));
	else recording.marker(Duration.millis(100));
	recording.write(GOP, true, true);
	if (pruned) {
		// Only the latest 20 ms remains before the mute,
		// so the decoder trims the entire retained opening for its 80 ms warmup.
		recording.marker(Duration.millis(GOP + PACKET));
	}
	recording.write(5 * GOP, true, true);
	recording.finish();
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: "hang",
		mode: "dvr",
		delay: Duration.millis(100),
		lookahead: Duration.millis(400),
		video: { canvas: device.canvas, visible: "always", backend: "2d" },
	});
	scope.defer(() => player.close());
	await advance(Duration.millis(DECODE));
	expect(player.sync.now()?.asMillis()).toBe(GOP);
	expect(device.refresh()?.timestamp).toBe(GOP * 1000);
	let firstSound: number | undefined;
	for (let i = 0; i * QUANTUM_MS < 4 * GOP + FRAME; i++) {
		if (device.quantum()?.some((sample) => sample !== 0)) firstSound ??= i * QUANTUM_MS;
		await advance(Duration.millis(QUANTUM_MS));
	}
	// The fake device reports the end of each quantum before the manual
	// clock advances. Audio resumes one quantum after the new picture.
	if (pruned) expect(firstSound).toBe(4 * GOP + QUANTUM_MS);
	expect(device.refresh()?.timestamp).toBe(5 * GOP * 1000);
	expect(player.video.out.ended.peek()).toBe(true);
	expect(player.audio.out.ended.peek()).toBe(true);
});

test("DVR video plays to the end when the browser refuses an AudioContext", async () => {
	const { scope, clock, advance } = fixture();
	clock.jump(Duration.secs(1));
	const device = scope.use(browser(undefined));
	const refused = new DOMException("no audio device", "NotSupportedError");
	scope.use(
		stubGlobals({
			AudioContext: class {
				constructor() {
					throw refused;
				}
			},
		}),
	);
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const recording = publish(origin, 1);
	scope.defer(() => recording.close());
	for (let at = GOP; at < 2 * GOP; at += PACKET) recording.write(at, true, at % FRAME === 0);
	recording.finish();
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: "hang",
		mode: "dvr",
		delay: Duration.millis(100),
		lookahead: Duration.millis(400),
		video: { canvas: device.canvas, visible: "always", backend: "2d" },
	});
	scope.defer(() => player.close());
	for (let i = 0; i * QUANTUM_MS < GOP + 200; i++) {
		device.refresh();
		await advance(Duration.millis(QUANTUM_MS));
	}
	expect(player.audio.out.error.peek()).toBe(refused);
	expect(device.refresh()?.timestamp).toBe((2 * GOP - FRAME) * 1000);
	expect(player.video.out.ended.peek()).toBe(true);
	expect(player.broadcast.out.status.peek()).toBe("offline");
});

test("paused DVR keeps the first audible packet across a mute with delayed decoder output", async () => {
	const { scope, clock, advance } = fixture();
	clock.jump(Duration.secs(1));
	const device = scope.use(browser(undefined, Duration.millis(DECODE)));
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const recording = publish(origin, 1, { warmup: 80 });
	scope.defer(() => recording.close());
	recording.pruneAudio(Duration.millis(GOP));
	// Four packets prime the decoder. Only the fifth plays before the mute.
	for (let at = GOP; at < GOP + 5 * PACKET; at += PACKET) recording.write(at, true, at === GOP);
	recording.marker(Duration.millis(GOP + 5 * PACKET));
	recording.write(5 * GOP, true, true);
	recording.finish();
	const paused = new Signal(true);
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: "hang",
		mode: "dvr",
		paused,
		delay: Duration.millis(100),
		lookahead: Duration.millis(400),
		video: { canvas: device.canvas, visible: "always", backend: "2d" },
	});
	scope.defer(() => player.close());
	await advance(Duration.secs(10));
	expect(player.sync.now()?.asMillis()).toBe(GOP);
	expect(player.audio.out.stats.peek()?.frames).toBe(5);
	paused.set(false);
	await advance(Duration.ZERO);
	const audible: number[] = [];
	for (let i = 0; i * QUANTUM_MS < 4 * GOP + FRAME; i++) {
		if (device.quantum()?.some((sample) => sample !== 0)) audible.push(i * QUANTUM_MS);
		await advance(Duration.millis(QUANTUM_MS));
	}
	expect(audible[0]).toBe(80);
	expect(audible.at(-1)).toBeGreaterThan(4 * GOP);
	expect(player.audio.out.ended.peek()).toBe(true);
});

test("switching from DVR to live retries untimed renditions", async () => {
	const { scope, advance } = fixture();
	const device = scope.use(browser(undefined));
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const recording = publish(origin, 1, { timed: false });
	scope.defer(() => recording.close());
	const mode = new Signal<"live" | "dvr">("dvr");
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: "hang",
		mode,
		video: { canvas: device.canvas, visible: "always", backend: "2d" },
	});
	scope.defer(() => player.close());
	await advance(Duration.ZERO);
	expect(player.audio.out.error.peek()).toBeDefined();
	expect(player.video.out.error.peek()).toBeDefined();
	mode.set("live");
	await advance(Duration.ZERO);
	expect(player.audio.out.error.peek()).toBeUndefined();
	expect(player.video.out.error.peek()).toBeUndefined();
});

type Arrival = { at: number; timestamp: number; sound: boolean; picture: boolean };
type Display = { at: number; timestamp?: number; state: PlayerState; stalled: boolean };
type Scenario = {
	duration: number;
	latency?: Duration;
	/** How much media, in ms, is already published when the viewer dials. Otherwise the publisher starts after it. */
	warm?: number;
	arrivals?: Arrival[];
	schedule?: RateStep[];
	animationHold?: { from: number; to: number };
	early?: boolean;
	fault?: "goaway" | "drop" | "restart";
	delay?: Delay;
	/** The output device, and what it changes to and when. */
	output?: Output & { change?: { at: number; latency: number } };
	/** Muted until this long after the start. */
	unmute?: number;
};
const FAULT = START + GOP + 5 * FRAME;
const RESTART = FAULT + GOP;

function paced(duration: number): Arrival[] {
	return Array.from({ length: Math.ceil(duration / PACKET) }, (_, i) => {
		const timestamp = i * PACKET;
		return { at: timestamp, timestamp, sound: true, picture: timestamp % FRAME === 0 };
	});
}

async function replay({
	duration,
	latency,
	warm = 0,
	arrivals = paced(duration),
	schedule = [],
	fault,
	early,
	animationHold,
	delay = Duration.millis(DELAY),
	output = { latency: 0, stamped: true },
	unmute,
}: Scenario) {
	const { scope, clock, during, advance } = fixture();
	clock.jump(Duration.secs(1)); // A performanceTime of zero means the speaker has no position yet.
	const server = new Origin.Producer();
	scope.defer(() => server.close());
	let publication: ReturnType<typeof publish> | undefined;
	scope.defer(() => publication?.close());
	if (warm) {
		publication = publish(server, 0, { join: JOIN });
		for (const { timestamp, sound, picture } of paced(warm)) {
			publication.write(timestamp, sound, picture);
			await advance(Duration.millis(PACKET));
		}
	}
	const start = now();
	const elapsed = () => now().since(start).asMillis();
	const url = new URL("https://relay.example/");
	const origin = new Origin.Producer();
	const sessions: Connection.Session[] = [];
	const failures: unknown[] = [];
	const links: MockTransport[] = [];
	const source = server.consume();
	scope.defer(() => origin.close());
	scope.defer(() => {
		for (const session of sessions) session.abort();
		for (const link of links) link.close();
	});
	const device = scope.use(
		browser(
			function Dial() {
				const { server, client } = createMockTransportPair(ALPN_07, {
					latency,
					stats: { estimatedSendRate: 2 * TOP },
				});
				if ((fault === "drop" || early) && links.length) server.hold();
				links.push(server);
				void Connection.accept({ transport: server, url, publish: source }).then(
					(session) => {
						if (scope.disposed) session.abort();
						else sessions.push(session);
					},
					(error: unknown) => failures.push(error),
				);
				return client;
			},
			undefined,
			output,
		),
	);
	const muted = new Signal(unmute !== undefined);
	const reload = new Reload({
		url,
		consume: origin,
		websocket: false,
		backoff: { initial: Duration.ZERO },
	});
	scope.defer(() => reload.close());
	// A second full-size viewer shares the PROBE bandwidth equally.
	const neighbor = scope.use(reload.viewers.watch(TOP));
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: "hang",
		delay,
		viewers: reload.viewers,
		video: { canvas: device.canvas, backend: "2d", visible: "always" },
		audio: { muted },
	});
	scope.defer(() => player.close());
	const signals = new Effect();
	scope.defer(() => signals.close());
	const stamps: { connected?: number; catalog?: number; group?: number } = {};
	signals.watch(reload.status, (status) => {
		if (status === "connected") stamps.connected ??= elapsed();
	});
	signals.watch(player.broadcast.out.catalog, (catalog) => {
		if (catalog) stamps.catalog ??= elapsed();
	});
	signals.watch(player.video.out.stats, (stats) => {
		if (stats?.arrival) stamps.group ??= elapsed();
	});

	const frames: (Frame & { publisher: number })[] = [];
	const display: Display[] = [];
	const audible: Span[] = [];
	// When each quantum sounds at the speaker, and the media in it.
	const heard: { at: number; timestamp: number }[] = [];
	const grants: number[] = [];
	const jitter: number[] = [];
	signals.watch(player.video.out.jitter, (delay) => {
		if (delay) jitter.push(delay.asMillis());
	});
	const to = START + duration;
	// Give the worklet, screen and network independent deadlines. Manual drains all the
	// work a deadline wakes before advancing to the next one, including deliveries at
	// identical timestamps. Only one timer per periodic source needs to be armed.
	const until = (at: number) => sleepUntil(start.saturatingAdd(Duration.millis(at)), { signal: signals.abort });
	async function periodic(period: number, tick: (at: number) => void) {
		for (let i = 1; i * period <= to; i++) {
			await until(i * period);
			tick(elapsed());
		}
	}
	const paint = (at: number) => {
		if (!animationHold || at < animationHold.from || at >= animationHold.to) device.refresh();
		const picture = device.painted;
		const timestamp = picture && picture.timestamp / 1000;
		const last = frames.at(-1);
		if (picture && (last?.timestamp !== timestamp || last?.publisher !== picture.publisher)) {
			frames.push({
				at,
				timestamp: picture.timestamp / 1000,
				publisher: picture.publisher,
				height: picture.displayHeight,
				audio: player.audio.out.timestamp.peek()?.asMillis(),
			});
		}
		display.push({ at, timestamp, state: player.out.state.peek(), stalled: player.video.out.stalled.peek() });
		const grant = neighbor.peek();
		if (grant !== undefined && grants.at(-1) !== grant) grants.push(grant);
	};
	const send = async () => {
		if (warm) {
			for (const { at, timestamp, sound, picture } of arrivals) {
				await until(at);
				publication?.write(warm + timestamp, sound, picture);
			}
			return;
		}
		// Leave one packet for the handshake, another for discovery, catalog and subscriptions.
		await until(PACKET);
		// Arrival traces are already timed at the subscriber. Exercise transport for
		// startup, PROBE and failover, without sending a recording over a second link.
		// Use the publisher's normal audio join interval: a group per packet costs
		// most of a long replay and exercises nothing more of the player.
		publication = publish(latency || fault || schedule.length ? server : origin, 0, { join: JOIN });
		for (const { at, timestamp, sound, picture } of arrivals) {
			await until(START + at);
			const pts = fault === "restart" && START + at >= RESTART ? START + at - RESTART : timestamp;
			publication?.write(pts, sound, picture);
		}
	};
	const disrupt = async () => {
		if (!fault) return;
		await until(FAULT);
		if (early) {
			if (fault === "goaway") wireOf(sessions[0]).leave();
			else sessions[0].abort();
			await until(FAULT + FRAME);
			sessions[0].abort();
			await until(FAULT + 2 * FRAME);
			links[1].release();
			return;
		}
		if (fault === "goaway") {
			wireOf(sessions[0]).leave();
			// Give the replacement a GOP to take over, then take the old relay
			// away. An open replacement alone does not prove it carries media.
			await until(RESTART);
			expect(sessions).toHaveLength(2);
			sessions[0].abort();
		} else if (fault === "drop") {
			sessions[0].abort();
			await until(RESTART);
			links[1].release();
		} else {
			publication?.close();
			publication = undefined;
			await until(RESTART);
			publication = publish(server, 1, { join: JOIN });
		}
	};
	// Finish advancing before teardown even if an individual driver fails.
	const drivers = Promise.allSettled([
		periodic(QUANTUM_MS, (at) => {
			const pcm = device.quantum();
			if (!pcm) return;
			record(audible, samples(at), pcm);
			if (pcm[0] !== 0) heard.push({ at: at + output.latency + (output.base ?? 0), timestamp: mediaOf(pcm[0]) });
		}),
		...(output.change ? [output.change] : []).map(async ({ at, latency }) => {
			await until(at);
			output.latency = latency;
		}),
		...(unmute === undefined ? [] : [unmute]).map(async (at) => {
			await until(at);
			muted.set(false);
		}),
		periodic(REFRESH, paint),
		disrupt(),
		send(),
		...schedule.slice(1).map(async ({ at, bps }) => {
			await until(at);
			links[0].stats.estimatedSendRate = 2 * bps;
		}),
		clock.advance(Duration.millis(to)),
	]);
	for (const result of await during(drivers)) if (result.status === "rejected") throw result.reason;
	expect(failures).toEqual([]);
	expect(sessions.length).toBe(links.length);
	if (early) {
		expect(device.draws.at(-1)).toBeGreaterThan(2 * GOP * 1000);
		const painted = device.draws.filter((timestamp, index) => index === 0 || timestamp !== device.draws[index - 1]);
		expect(painted.every((timestamp, index) => index === 0 || timestamp > painted[index - 1])).toBe(true);
		expect(device.inputs[1]?.[1]).toBe((GOP + FRAME) * 1000);
		expect(device.inputs[1]?.[0]).toBe(GOP * 1000);
	}
	if (fault === "goaway") expect(sessions[0].closed.peek()).toBeDefined();
	if (schedule.length) expect(reload.viewers.target.peek()).toBe(2 * TOP);
	expect(player.renderer.out.error.peek()).toBeUndefined();
	expect(player.video.out.error.peek()).toBeUndefined();
	expect(player.audio.out.error.peek()).toBeUndefined();
	expect(device.readings).toBeGreaterThan(0);
	// Repainting old frames in a loop must not count as progress. Only a new
	// publisher can rewind this timeline.
	for (const [index, frame] of frames.entries()) {
		const previous = frames[index - 1];
		if (previous?.publisher === frame.publisher && frame.timestamp <= previous.timestamp)
			throw new Error(`picture rewound from ${previous.timestamp} to ${frame.timestamp} ms at ${frame.at} ms`);
	}
	const stages = {
		...stamps,
		submitted: device.submitted?.since(start).asMillis(),
		decoded: device.decoded?.since(start).asMillis(),
		rendered: frames[0]?.at,
	};
	return {
		frames,
		display,
		audible,
		heard,
		grants,
		jitter,
		stages,
		sessions: sessions.length,
		to,
		schedule,
		ladder: LADDER,
		audioBitrate: AUDIO,
	};
}

type Row = Awaited<ReturnType<typeof replay>>;

// The initial poster can stand for the playout delay plus a frame. Grade movement once
// its successor is due, including any silence/freeze at the trailing edge of the window.
const PLAYING = START + DELAY + FRAME + REFRESH + LINK;
const BUFFERING = 500; // Video.Decoder promises the viewer a warning after half a second.

function startup({ stages }: Row) {
	const connect = defined(stages.connected);
	const catalog = defined(stages.catalog) - connect;
	const arrival = defined(stages.group) - defined(stages.catalog);
	// Measure the codec independently. The sum will miss any idle time between
	// receiving the first group and actually submitting it to the decoder.
	const decode = defined(stages.decoded) - defined(stages.submitted);
	const paint = defined(stages.rendered) - defined(stages.decoded);
	expect(decode).toBe(DECODE);
	expect(Math.min(connect, catalog, arrival, paint)).toBeGreaterThanOrEqual(0);
	// Handshake, then announcement, catalog request and reply, then the first push.
	expect(connect).toBeLessThanOrEqual(2 * LINK);
	expect(connect + catalog).toBeLessThanOrEqual(PACKET + 3 * LINK);
	expect(connect + catalog + arrival).toBeLessThanOrEqual(START + LINK);
	expect(paint).toBeLessThanOrEqual(REFRESH);
	const total = connect + catalog + arrival + decode + paint;
	expect(total).toBe(stages.rendered);
	expect(total).toBeLessThanOrEqual(START + LINK + DECODE + REFRESH);
}

function steady(row: Row, from: number, to: number) {
	const { video_freezes_total, video_skew_ms } = video({ ...row, from, to });
	expect(video_freezes_total).toBe(0);
	// Audio reports every five quanta, and we sample the canvas on refresh. Neither
	// quantization should move the two playheads a whole video frame apart.
	expect(video_skew_ms.length).toBeGreaterThan(0);
	expect(video_skew_ms.length).toBe(row.frames.filter((f) => f.at >= from && f.at <= to).length);
	expect(Math.max(...video_skew_ms.map(Math.abs))).toBeLessThanOrEqual(FRAME);
	continuous(row, from, to);
}

// Half-open sample ranges avoid rounding the packet boundary in milliseconds.
type Span = { start: number; end: number };
const samples = (ms: number) => Math.round((ms * RATE) / 1000);

function record(audible: Span[], at: number, output: Float32Array) {
	// A packet spans several quanta, so only the edges can contribute to a packet-sized gap.
	const first = output.findIndex((value) => value !== 0);
	if (first < 0) return;
	const last = output.findLastIndex((value) => value !== 0);
	audible.push({ start: at + first, end: at + last + 1 });
}

function continuous({ audible }: Pick<Row, "audible">, from: number, to: number) {
	let cursor = samples(from);
	const stop = samples(to);
	let longest = 0;
	for (const { start, end } of audible) {
		if (end <= cursor) continue;
		if (start >= stop) break;
		longest = Math.max(longest, start - cursor);
		cursor = end;
	}
	expect(cursor).toBeGreaterThan(samples(from));
	expect(Math.max(longest, stop - cursor)).toBeLessThan(samples(PACKET));
}

test("a packet of silence fails at every quantum alignment", () => {
	function gap(offset: number, length: number) {
		const pcm = new Float32Array(2 * samples(PACKET)).fill(1);
		pcm.fill(0, offset, offset + length);
		const audible: Span[] = [];
		for (let at = 0; at < pcm.length; at += QUANTUM) record(audible, at, pcm.subarray(at, at + QUANTUM));
		continuous({ audible }, 0, 2 * PACKET);
	}
	for (let offset = 0; offset < QUANTUM; offset++) {
		gap(offset, samples(PACKET) - 1);
		expect(() => gap(offset, samples(PACKET))).toThrow();
	}
});

function neverFrozenSilently(display: Display[]) {
	let last: Display | undefined;
	for (const sample of display) {
		if (sample.timestamp !== undefined && last?.timestamp !== sample.timestamp) last = sample;
		if (!last || sample.at - last.at < BUFFERING) continue;
		if (sample.state.kind !== "playing") continue;
		throw new Error(`silent freeze at ${sample.at} ms since ${last.at} ms`);
	}
	expect(display.at(-1)).toMatchObject({
		stalled: false,
		state: { kind: "playing", live: true },
	});
}

test("a cold viewer paints the first keyframe without waiting for audio", async () => {
	const duration = GOP;
	const arrivals = paced(duration);
	for (const frame of arrivals) frame.sound = frame.at >= STRETCH.asMillis();
	const row = await replay({ duration, arrivals, latency: Duration.millis(LINK) });
	startup(row);
	expect(row.frames[0].at).toBeLessThan((row.audible[0].start * 1000) / RATE);
	const from = START + STRETCH.asMillis() + DELAY + FRAME;
	steady(row, from, row.to);
	// Catch a missed refresh and extra audio lag independently.
	expect(() => startup({ ...row, stages: { ...row.stages, rendered: row.frames[0].at + REFRESH } })).toThrow();
	const late = row.frames.map((f) => ({ ...f, audio: f.timestamp - 2 * FRAME }));
	expect(() => steady({ ...row, frames: late }, from, row.to)).toThrow();
});

test("a viewer of an already-live stream starts in an exact number of round trips", async () => {
	// Far above a refresh and a decode, so neither can hide a round trip.
	const rtt = 100;
	const { stages } = await replay({ duration: GOP / 2, warm: GOP + GOP / 2, latency: Duration.millis(rtt / 2) });
	expect(stages.connected).toBe(rtt);
	// The server announces once the client grants its credential, a round trip in. The catalog
	// subscribe waits for that announcement, then takes a round trip of its own.
	expect(stages.catalog).toBe(2.5 * rtt);
	expect(stages.group).toBe(3.5 * rtt);
	// The open group's keyframe is decoded on arrival, then painted at the next refresh.
	expect(stages.submitted).toBe(3.5 * rtt);
	expect(stages.decoded).toBe(3.5 * rtt + DECODE);
	expect(stages.rendered).toBeCloseTo(Math.ceil((3.5 * rtt + DECODE) / REFRESH) * REFRESH, 3);
});

test("the canvas stays in sync while the browser withholds animation callbacks", async () => {
	// Chromium can keep running media tasks and canvas reads between long animation frames.
	const row = await replay({ duration: 3 * GOP, animationHold: { from: GOP, to: 2 * GOP } });
	steady(row, PLAYING, row.to);
});

const staircase = [
	{ at: 0, bps: TOP },
	// One viewer could keep HD on this link. Two competing viewers cannot.
	{ at: GOP + GOP / 4, bps: 3_000_000 },
	{ at: 2 * GOP + GOP / 2, bps: TOP },
];

function downgrade(metrics: ReturnType<typeof video>) {
	expect(metrics.video_downgrade_ms_max).toBeLessThanOrEqual(GOP);
}

test("the shared PROBE grant takes the picture down and back up once per step", async () => {
	const row = await replay({ duration: 4 * GOP, schedule: staircase });
	expect(row.jitter).toEqual([FRAME, 2 * FRAME, FRAME]);
	expect(row.grants).toEqual(staircase.map(({ bps }) => bps));
	const metrics = video({ ...row, from: PLAYING });
	downgrade(metrics);
	expect(metrics.video_upgrade_ms_max).toBeLessThanOrEqual(GOP);
	expect(metrics.video_reversals_max).toBe(0);
	expect(metrics.video_switches_total).toBe(2);
	expect(row.frames.at(-1)?.height).toBe(LADDER[0].height);
	steady(row, PLAYING, row.to);
	neverFrozenSilently(row.display);
});

test("a selector change without a caught-up decoder fails the downgrade budget", async () => {
	const handoff = spyOn(playhead, "caughtUp").mockReturnValue(false);
	onTestFinished(() => {
		handoff.mockRestore();
	});
	const schedule = staircase.slice(0, 2);
	const row = await replay({ duration: 2 * GOP + GOP / 2, schedule });
	expect(handoff).toHaveBeenCalled();
	expect(row.grants).toEqual(schedule.map(({ bps }) => bps));
	const metrics = video({ ...row, from: PLAYING });
	expect(metrics.video_downgrade_ms_max).toBeGreaterThan(GOP);
	expect(() => downgrade(metrics)).toThrow();
});

// The microphone recording has a 1.5 s outage at 15 s, then drains at twice real time
// until 18 s. Replay its FIFO delivery times from one GOP before the outage. A packet
// reordered ahead of its predecessor waits for it. Every other packet also carries video.
function recording() {
	const begin = 15_000 - GOP;
	const frames = recorded.arrivals.filter(([at]) => at >= begin && at < 21_500).sort((a, b) => a[1] - b[1]);
	let previous = 0;
	return frames.map(([at, pts]) => {
		const timestamp = Math.round(pts - frames[0][1]);
		previous = Math.max(previous, at - begin);
		return { at: previous, timestamp, picture: timestamp % FRAME === 0, sound: true };
	});
}

// A blocked FIFO holds one stretch window of packets, then tail-drops until
// the path reopens at the next keyframe. Deliver its backlog before live media.
function queue() {
	const blocked = GOP;
	const clear = blocked + GOP;
	return paced(clear + 2 * GOP + 4 * FRAME)
		.filter(({ at }) => at < blocked + STRETCH.asMillis() || at >= clear)
		.map((arrival) => (arrival.at < blocked ? arrival : { ...arrival, at: Math.max(clear, arrival.at) }));
}

for (const [name, arrivals, outage, congestion] of [
	["recorded", recording(), 1500, 3000],
	["tail drop", queue(), GOP, GOP],
] as const) {
	test(`${name} bufferbloat freezes once, drains and returns to lip sync`, async () => {
		const blocked = START + GOP;
		const clear = blocked + congestion;
		const row = await replay({ duration: defined(arrivals.at(-1)).at + PACKET, arrivals });
		const metrics = video({
			...row,
			from: PLAYING,
			schedule: [
				{ at: blocked, bps: 0 },
				{ at: clear, bps: TOP },
			],
		});
		expect(metrics.video_freezes_total).toBe(1);
		expect(metrics.video_freeze_ms_max).toBeLessThanOrEqual(outage + FRAME + REFRESH);
		expect(metrics.video_recover_ms_max).toBeLessThanOrEqual(DELAY + FRAME + REFRESH);
		steady(row, PLAYING, blocked);
		// The tracks follow the clock independently. Allow the blocked interval to cost
		// its media, then one refill. The stretch can spend 200 ms at 10% plus the
		// 500 ms trough and gain windows converging before the final steady GOP.
		const resumed = (defined(row.audible.find(({ start }) => start >= samples(clear))).start * 1000) / RATE;
		expect(resumed).toBeLessThanOrEqual(clear + DELAY + PACKET);
		continuous(row, resumed, row.to);
		steady(row, clear + (congestion === GOP ? DELAY + FRAME : STRETCH.asMillis() / 0.1 + 1000), row.to);
		neverFrozenSilently(row.display);
	});
}

test.each(["goaway", "drop", "restart"] as const)("%s recovers on the same player", async (fault) => {
	const row = await replay({ duration: 3 * GOP + GOP / 2, fault });
	const metrics = video({ ...row, from: PLAYING });
	expect(row.sessions).toBe(fault === "restart" ? 1 : 2);
	steady(row, PLAYING, FAULT);
	if (fault === "goaway") {
		// The picture and audio keep moving even after the predecessor exits.
		steady(row, PLAYING, row.to);
	} else {
		const during = row.display.filter(({ at }) => at >= FAULT + BUFFERING && at < RESTART);
		expect(during.length).toBeGreaterThan(0);
		expect(during.every(({ state }) => state.kind === (fault === "restart" ? "offline" : "connecting"))).toBe(true);
		// The outage itself, one GOP to get a keyframe, and a playout/paint.
		expect(metrics.video_freeze_ms_max).toBeLessThanOrEqual(RESTART - FAULT + GOP + DELAY + REFRESH);
		const resumed = row.frames.filter((frame) => frame.at >= RESTART);
		if (fault === "restart") {
			expect(resumed[0]?.timestamp).toBe(0);
			expect(resumed.every((frame) => frame.publisher === 1)).toBe(true);
		} else {
			expect(resumed[0]?.timestamp).toBeGreaterThanOrEqual(FAULT - START);
		}
		steady(row, RESTART + GOP, row.to);
	}
	neverFrozenSilently(row.display);
});

test("a video-only stall trips the freeze budget and a stuck live UI fails NeverFrozenSilently", async () => {
	const duration = 3 * GOP;
	const arrivals = paced(duration);
	for (const frame of arrivals) {
		if (frame.at >= GOP && frame.at < 2 * GOP) frame.picture = false;
	}
	const row = await replay({ duration, arrivals });
	expect(video({ ...row, from: PLAYING }).video_freezes_total).toBe(1);
	expect(() => steady(row, PLAYING, row.to)).toThrow();
	const frozen = row.display.filter(
		({ at }) => at > START + GOP + DELAY + BUFFERING + REFRESH && at < START + 2 * GOP,
	);
	expect(frozen.length).toBeGreaterThan(0);
	expect(
		frozen.every(({ stalled, state }) => stalled && state.kind === "buffering" && state.cause === "network"),
	).toBe(true);
	neverFrozenSilently(row.display);
	const stuck = row.display.map((sample) => ({
		...sample,
		state: { kind: "playing", live: true, audioBlocked: false } as const,
	}));
	expect(() => neverFrozenSilently(stuck)).toThrow();
});

test.each(["goaway", "drop"] as const)("%s mid-GOP recovery", async (fault) => {
	await replay({ duration: 2 * GOP + GOP / 2, fault, early: true });
});

// How far the speaker trails each picture as it goes up, in ms, by the media in the sample sounding then.
function lipSync({ frames, heard }: Pick<Row, "frames" | "heard">, from: number, to: number): number[] {
	return frames
		.filter(({ at }) => at >= from && at <= to)
		.map(({ at, timestamp }) => {
			const sounding = defined(heard.findLast((sample) => sample.at <= at));
			expect(at - sounding.at).toBeLessThan(PACKET);
			return timestamp - sounding.timestamp;
		});
}

// A sample is known to its packet, and a picture to its frame and the refresh it waited for.
const IN_SYNC = PACKET + FRAME + REFRESH;
// Past the opening picture, which stands until the measured delay fills.
const OPENED = START + GOP;
// Straddles STRETCH (200 ms) relative to the 20 ms speaker baseline: 180 ms eases, 280 ms jumps and catches up.
const BLUETOOTH = [200, 300];
// Safari's output position leaves the device latency out. See `AudioBuffer`.
const ENGINES = [
	["Chrome", true],
	["Safari", false],
] as const;

for (const [engine, stamped] of ENGINES) {
	test.each(BLUETOOTH.flatMap((latency) => [0, 10].map((base) => [latency, base])))(
		`${engine}: a cold unmute onto a %i ms Bluetooth output, %i ms a callback, never freezes the picture`,
		async (latency, base) => {
			const unmute = START + 2 * GOP;
			const row = await replay({
				duration: latency === 200 ? 6 * GOP : 7 * GOP,
				delay: "auto",
				unmute,
				// The headset sleeps while nothing plays.
				output: { latency: 0, stamped, base, change: { at: unmute, latency } },
			});
			if (!row) return;
			const metrics = video({ ...row, from: OPENED });
			expect(metrics.video_freezes_total).toBe(0);
			// The picture eases back by the whole latency at 90% speed, then the two play together.
			const settled = unmute + (latency + 2 * FRAME) / 0.1;
			expect(Math.max(...lipSync(row, settled, row.to).map(Math.abs))).toBeLessThanOrEqual(IN_SYNC);
			// It never waited longer than the output needs.
			expect(Math.min(...row.heard.map(({ at }) => at))).toBeGreaterThanOrEqual(unmute + latency);
		},
	);

	test.each(BLUETOOTH)(
		`${engine}: playing audio moved to a %i ms Bluetooth output takes the picture with it`,
		async (latency) => {
			const change = START + GOP + 10 * FRAME;
			const row = await replay({
				duration: 4 * GOP,
				delay: "auto",
				output: { latency: 20, stamped, change: { at: change, latency } },
			});
			if (!row) return;
			const before = lipSync(row, OPENED, change - FRAME);
			expect(Math.max(...before.map(Math.abs))).toBeLessThanOrEqual(IN_SYNC);
			// Video holds once for the time the sound itself is late, rather than drifting out of sync.
			const metrics = video({ ...row, from: OPENED });
			expect(metrics.video_freezes_total).toBe(1);
			expect(metrics.video_freeze_ms_max).toBeLessThanOrEqual(latency + FRAME + REFRESH);
			const after = lipSync(row, change + 2 * latency, row.to);
			expect(Math.max(...after.map(Math.abs))).toBeLessThanOrEqual(IN_SYNC);
		},
	);

	test.each(BLUETOOTH)(
		`${engine}: playing audio moved off a %i ms Bluetooth output brings the picture forward with it`,
		async (latency) => {
			const speaker = 20;
			const change = START + GOP + 10 * FRAME;
			const row = await replay({
				duration: 9 * GOP,
				delay: "auto",
				output: { latency, stamped, change: { at: change, latency: speaker } },
			});
			if (!row) return;
			const before = lipSync(row, OPENED, change - FRAME);
			expect(Math.max(...before.map(Math.abs))).toBeLessThanOrEqual(IN_SYNC);
			expect(video({ ...row, from: OPENED }).video_freezes_total).toBe(0);
			// Playback closes on the live edge by what the new output saves.
			const trail = (at: number) => at - defined(row.frames.findLast((frame) => frame.at <= at)).timestamp;
			expect(trail(change) - trail(row.to)).toBeGreaterThanOrEqual(latency - speaker - FRAME);
			// The delay holds the old latency for five seconds. Within the stretch bound the sound and the
			// picture then speed up as one, so they never part. Past it the picture jumps and the sound
			// catches up at 110% speed.
			const eased = latency - speaker <= STRETCH.asMillis();
			const after = lipSync(row, change + (eased ? 2 * GOP : 7 * GOP), row.to);
			expect(Math.max(...after.map(Math.abs))).toBeLessThanOrEqual(IN_SYNC);
		},
	);
}

test("a network rise under Bluetooth eases the picture and the speaker back together", async () => {
	const rise = START + 2 * GOP;
	// Within the cushion a clean path holds, so the speaker stretches through the rise, not run dry.
	const burst = 80;
	const row = await replay({
		duration: 7 * GOP,
		delay: "auto",
		output: { latency: 250, stamped: true },
		// The path starts delivering in bursts, so the estimate rises and nothing about the device does.
		arrivals: paced(7 * GOP)
			.map((arrival) =>
				arrival.at < rise ? arrival : { ...arrival, at: rise + Math.ceil((arrival.at - rise) / burst) * burst },
			)
			.filter(({ at }) => at < 7 * GOP),
	});
	if (!row) return;
	expect(video({ ...row, from: OPENED }).video_freezes_total).toBe(0);
	// Playback did trail the live edge by more for it.
	const trail = (at: number) => at - defined(row.frames.findLast((frame) => frame.at <= at)).timestamp;
	expect(trail(row.to) - trail(rise)).toBeGreaterThanOrEqual(FRAME);
	const skew = lipSync(row, OPENED, row.to);
	expect(Math.max(...skew.map(Math.abs))).toBeLessThanOrEqual(IN_SYNC);
});
