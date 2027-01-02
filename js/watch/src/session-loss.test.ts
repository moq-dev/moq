import { expect, test } from "bun:test";
import { Duration, sleepUntil, yieldNow } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { JOIN, Legacy } from "@moq/hang/container";
import { Snapshot } from "@moq/json";
import { Connection, Identity, Origin, Path, Time } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { Reload } from "../../net/src/connection/reload.ts";
import { fixture } from "../../net/src/fixture.test-util.ts";
import { ALPN_06, ALPN_07 } from "../../net/src/lite/version.ts";
import { createMockTransportPair, type MockTransport } from "../../net/src/mock.ts";
import { defined } from "./defined.test-util.ts";
import { browser, mediaOf, PACKET, QUANTUM_MS, RATE } from "./playback.test-util.ts";
import { Player } from "./player.ts";
import type { Mode } from "./sync.ts";
import type { Visible } from "./video/renderer.ts";

const FRAME = 40;
const GOP = 1000;
const REFRESH = 1000 / 60;
const DELAY = FRAME;
const AUDIO_BITRATE = 100_000;
const VIDEO_BITRATE = 800_000;
const NAME = Path.from("live.hang");
const ECHO_NAME = Path.from("viewer.hang");
const LEVEL_CYCLE = 10_000; // mediaOf repeats every 500 packets (10 s)

function publish(
	server: Origin.Producer,
	publisher: number,
	{
		name = NAME,
		maxAge = Duration.secs(40),
		join = JOIN,
		rotation,
		flip,
		catalogDelay,
	}: {
		name?: Path.Valid;
		maxAge?: Duration;
		join?: Duration;
		rotation?: number;
		flip?: boolean;
		catalogDelay?: number;
	} = {},
) {
	const route = server.route(name, { identity: { id: Identity.parse(`feed-${publisher}`), epoch: 0n } });
	const { broadcast } = route;
	const media = (trackName: string) =>
		defined(broadcast.createTrack(trackName, { timescale: Time.Timescale.MICRO, maxAge }));
	const mic = media("mic");
	const cam = media("sd");
	const audio = new Legacy.Producer(mic, new Legacy.Format("audio"));
	const video = new Legacy.Producer(cam, new Legacy.Format("video"));
	const catalog = new Snapshot.Producer<Catalog.Root>({
		track: defined(broadcast.createTrack(Catalog.TRACK)),
		deltas: false,
	});
	catalog.update(
		{
			video: {
				...(rotation !== undefined ? { rotation } : {}),
				...(flip !== undefined ? { flip } : {}),
				renditions: {
					sd: Catalog.VideoConfigSchema.parse({
						codec: "avc1.640028",
						container: { kind: "legacy" },
						codedHeight: 360,
						codedWidth: 640,
						bitrate: VIDEO_BITRATE,
						framerate: 1000 / FRAME,
						jitter: FRAME,
						...(catalogDelay !== undefined ? { delay: catalogDelay } : {}),
					}),
				},
			},
			audio: {
				renditions: {
					mic: Catalog.AudioConfigSchema.parse({
						codec: "opus",
						container: { kind: "legacy" },
						sampleRate: RATE,
						numberOfChannels: 1,
						bitrate: AUDIO_BITRATE,
						...(catalogDelay !== undefined ? { delay: catalogDelay } : {}),
					}),
				},
			},
		},
		Time.Timestamp.unscaled(0n),
	);

	return {
		write(timestamp: number, sound = true, picture = timestamp % FRAME === 0) {
			const pts = Duration.millis(timestamp);
			if (sound) audio.encode(new Uint8Array([0xf8]), pts, timestamp % join.asMillis() === 0);
			if (!picture) return;
			const key = timestamp % GOP === 0;
			video.encode(new Uint8Array([36, publisher, Number(key)]), pts, key);
		},
		finish() {
			audio.finish();
			video.finish();
			catalog.finish();
		},
		close() {
			route.close();
			audio.close();
			video.close();
			catalog.close();
		},
	};
}

interface SessionHarness {
	server: Origin.Producer;
	origin: Origin.Producer;
	reload: Reload;
	player: Player;
	device: ReturnType<typeof browser>;
	muted: Signal<boolean>;
	visible: Signal<Visible>;
	mode: Signal<Mode>;
	name: Signal<Path.Valid>;
	published: Set<string>;
	suspendCount: () => number;
	setOnline: (online: boolean) => void;
	dropSession: () => void;
	sessionCount: () => number;
	runFor: (
		ms: number,
		opts?: { onTick?: (elapsedMs: number) => void },
	) => Promise<{
		audible: { at: number; media: number }[];
		silent: number[];
		pictures: { at: number; timestamp: number; publisher: number }[];
		statuses: string[];
	}>;
	nowMs: () => number;
}

function createHarness(
	scope: ReturnType<typeof fixture>["scope"],
	clock: ReturnType<typeof fixture>["clock"],
	{
		alpn = ALPN_07,
		lookahead = Duration.secs(15),
		delay = Duration.millis(DELAY),
		mode: initialMode = "live",
		publishAlong = false,
	}: {
		alpn?: string;
		lookahead?: Duration;
		delay?: Duration | "auto";
		mode?: Mode;
		publishAlong?: boolean;
	} = {},
): SessionHarness {
	clock.jump(Duration.secs(1));
	const url = new URL("https://relay.example/");
	const server = new Origin.Producer();
	scope.defer(() => server.close());
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const clientPub = publishAlong ? new Origin.Producer() : undefined;
	if (clientPub) scope.defer(() => clientPub.close());

	let online = true;
	const sessions: Awaited<ReturnType<typeof Connection.accept>>[] = [];
	const transports: MockTransport[] = [];
	let sessionCounter = 0;

	function FakeWebTransport() {
		if (!online) {
			const rejected = Promise.reject(new Error("transport offline"));
			rejected.catch(() => {});
			return {
				ready: rejected,
				closed: rejected,
				close() {},
			};
		}
		const pair = createMockTransportPair(alpn);
		transports.push(pair.server, pair.client);
		sessionCounter++;
		void Connection.accept({
			transport: pair.server,
			url,
			publish: server.consume(),
			consume: publishAlong ? server : undefined,
		}).then(
			(session) => {
				sessions.push(session);
				scope.defer(() => session.abort());
			},
			() => {},
		);
		return pair.client;
	}

	const device = scope.use(browser(FakeWebTransport));
	let suspends = 0;
	const Ctx = AudioContext;
	const origSuspend = Ctx.prototype.suspend;
	Ctx.prototype.suspend = function (this: AudioContext) {
		suspends++;
		return origSuspend.call(this);
	};
	scope.defer(() => {
		Ctx.prototype.suspend = origSuspend;
	});
	scope.defer(() => {
		for (const transport of transports) transport.close();
	});

	const reload = new Reload({
		url,
		consume: origin,
		publish: clientPub?.consume(),
		websocket: false,
		backoff: { initial: Duration.millis(100), max: Duration.millis(200) },
	});
	scope.defer(() => reload.close());

	const muted = new Signal(false);
	const visible = new Signal<Visible>("always");
	const mode = new Signal<Mode>(initialMode);
	const name = new Signal<Path.Valid>(NAME);
	const player = new Player({
		origin,
		name,
		catalogFormat: "hang",
		mode,
		delay,
		lookahead,
		video: { canvas: device.canvas, visible, backend: "2d" },
		audio: { muted },
	});
	scope.defer(() => player.close());

	const published = new Set<string>();
	if (clientPub) {
		const localRoute = clientPub.route(ECHO_NAME, { identity: { id: Identity.parse("local-pub"), epoch: 0n } });
		scope.defer(() => localRoute.close());
		const listing = server.announced();
		const watch = new Effect();
		scope.defer(() => watch.close());
		scope.defer(() => listing.close());
		watch.spawn(async () => {
			for (;;) {
				const event = await listing.next();
				if (!event) return;
				if (event.kind === "absent") published.delete(event.prefix);
				else published.add(event.prefix);
			}
		});
	}

	let elapsedMs = 0;
	const originInstant = clock.now();

	async function runFor(ms: number, opts?: { onTick?: (elapsedMs: number) => void }) {
		const startAt = elapsedMs;
		const endAt = startAt + ms;
		const signals = new Effect();
		const audible: { at: number; media: number }[] = [];
		const silent: number[] = [];
		const pictures: { at: number; timestamp: number; publisher: number }[] = [];
		const statuses: string[] = [];

		signals.watch(player.broadcast.out.status, (s) => {
			if (statuses.at(-1) !== s) statuses.push(s);
		});

		const until = (at: number) =>
			sleepUntil(originInstant.saturatingAdd(Duration.millis(at)), { signal: signals.abort });

		const audioTask = (async () => {
			for (let q = Math.floor(startAt / QUANTUM_MS) + 1; q * QUANTUM_MS <= endAt; q++) {
				const at = q * QUANTUM_MS;
				await until(at);
				const samples = device.quantum();
				if (!samples) {
					silent.push(at);
					continue;
				}
				const sample = samples.find((s) => s !== 0);
				if (sample === undefined) silent.push(at);
				else audible.push({ at, media: mediaOf(sample) });
			}
		})();

		const videoTask = (async () => {
			for (let f = Math.floor(startAt / REFRESH) + 1; f * REFRESH <= endAt; f++) {
				const at = f * REFRESH;
				await until(at);
				device.refresh();
				const painted = device.painted;
				if (painted) {
					const ts = painted.timestamp / 1000;
					const last = pictures.at(-1);
					if (!last || last.timestamp !== ts || last.publisher !== painted.publisher) {
						pictures.push({ at, timestamp: ts, publisher: painted.publisher });
					}
				}
			}
		})();

		const tickTask = opts?.onTick
			? (async () => {
					for (let t = startAt + PACKET; t <= endAt; t += PACKET) {
						await until(t);
						opts.onTick?.(t);
					}
				})()
			: Promise.resolve();

		await clock.advance(Duration.millis(ms));
		signals.close();
		await Promise.all([audioTask, videoTask, tickTask]);
		elapsedMs = endAt;
		return { audible, silent, pictures, statuses };
	}

	return {
		server,
		origin,
		reload,
		player,
		device,
		muted,
		visible,
		mode,
		name,
		published,
		suspendCount: () => suspends,
		setOnline: (value: boolean) => {
			online = value;
		},
		dropSession: () => {
			for (const s of sessions.splice(0)) s.abort();
		},
		sessionCount: () => sessionCounter,
		runFor,
		nowMs: () => elapsedMs,
	};
}

/** Assert audio advances monotonically forward without gaps or replays (wrapping modulo LEVEL_CYCLE). */
function expectMonotonicAudio(audible: { at: number; media: number }[]) {
	expect(audible.length).toBeGreaterThan(0);
	for (let i = 1; i < audible.length; i++) {
		const prev = audible[i - 1].media;
		const cur = audible[i].media;
		const step = (cur - prev + LEVEL_CYCLE) % LEVEL_CYCLE;
		// Each 2.67 ms quantum stays in the current 20 ms packet or steps forward (at most 2 packets under WSOLA stretch).
		// Any replay or rewind wraps around to > LEVEL_CYCLE / 2 and fails immediately.
		expect(step === 0 || step === PACKET || step === 2 * PACKET).toBe(true);
	}
}

/** Assert video timestamps advance forward without replays (allowing a slice boundary to hold the current frame). */
function expectMonotonicVideo(pictures: { at: number; timestamp: number; publisher: number }[]) {
	const deduped = pictures.filter((p, i) => i === 0 || p.timestamp !== pictures[i - 1].timestamp);
	expect(deduped.length).toBeGreaterThan(0);
	for (let i = 1; i < deduped.length; i++) {
		expect(deduped[i].timestamp).toBeGreaterThan(deduped[i - 1].timestamp);
	}
}

for (const { outageSec, lookaheadSec, publishAlong } of [
	{ outageSec: 5, lookaheadSec: 15, publishAlong: false },
	{ outageSec: 10, lookaheadSec: 15, publishAlong: false },
	{ outageSec: 12, lookaheadSec: 15, publishAlong: false },
	{ outageSec: 5, lookaheadSec: 15, publishAlong: true },
]) {
	const kind = publishAlong ? "publish+listen" : "listen-only";
	test(`rides out a ${outageSec}s session loss (${kind}) draining lookahead without silence, suspend, or replay`, async () => {
		const { scope, clock, during } = fixture();
		const h = createHarness(scope, clock, {
			lookahead: Duration.secs(lookaheadSec),
			publishAlong,
		});
		const pub = publish(h.server, 1);
		scope.defer(() => pub.close());

		// Pre-fill lookahead + startup buffer on the server so the player joins with full lookahead.
		const prefillMs = (lookaheadSec + 2) * 1000;
		for (let pts = 0; pts < prefillMs; pts += PACKET) pub.write(pts);
		let nextPts = prefillMs;

		const liveStream = (elapsedMs: number) => {
			// Keep writing live media at real-time pace so the server always stays ahead.
			const target = prefillMs + elapsedMs;
			while (nextPts <= target) {
				pub.write(nextPts);
				nextPts += PACKET;
			}
		};

		// Warm up for 1 s so playback and full lookahead are established.
		const before = await h.runFor(1000, { onTick: liveStream });
		expect(h.player.broadcast.out.status.peek()).toBe("live");
		expect(before.audible.length).toBeGreaterThan(100);
		expect(before.pictures.length).toBeGreaterThan(10);

		const suspendsBefore = h.suspendCount();
		const underrunsBefore = h.player.audio.out.stats.peek()?.underruns ?? 0;

		// Drop the session and keep transport offline for `outageSec` seconds.
		h.setOnline(false);
		h.dropSession();

		const outage = await h.runFor(outageSec * 1000, { onTick: liveStream });

		// Status must reflect connecting while buffered lookahead drains seamlessly.
		expect(h.player.broadcast.out.status.peek()).toBe("connecting");
		expect(outage.silent).toEqual([]);
		expect(h.suspendCount()).toBe(suspendsBefore);
		expect(h.player.audio.out.stats.peek()?.underruns ?? 0).toBe(underrunsBefore);
		expect(h.player.audio.out.error.peek()).toBeUndefined();
		expect(h.player.video.out.error.peek()).toBeUndefined();
		expect(h.device.painted).toBeDefined();
		expectMonotonicAudio(outage.audible);
		expectMonotonicVideo(outage.pictures);
		expect(outage.pictures.length).toBeGreaterThanOrEqual(outageSec * 20);

		// Reconnect with the same broadcast identity and continue streaming.
		const sessionsBefore = h.sessionCount();
		h.setOnline(true);
		const after = await h.runFor(3000, { onTick: liveStream });

		expect(h.sessionCount()).toBeGreaterThan(sessionsBefore);
		expect(h.player.broadcast.out.status.peek()).toBe("live");
		expect(after.silent).toEqual([]);
		expect(h.suspendCount()).toBe(suspendsBefore);
		expect(h.player.audio.out.stats.peek()?.underruns ?? 0).toBe(underrunsBefore);
		expect(h.player.audio.out.error.peek()).toBeUndefined();
		expect(h.player.video.out.error.peek()).toBeUndefined();

		// Combined outage + post-reconnect stream must be strictly monotonic with zero replays.
		expectMonotonicAudio([...outage.audible, ...after.audible]);
		expectMonotonicVideo([...outage.pictures, ...after.pictures]);
		expect(defined(after.pictures.at(-1)).timestamp).toBeGreaterThan(
			defined(outage.pictures.at(-1)).timestamp + 2000,
		);

		if (publishAlong) {
			// Verify the co-hosted local broadcast re-announced on the server after reconnect.
			expect(h.published.has(ECHO_NAME)).toBe(true);
		}
		await during(yieldNow());
	});
}

test("resumes cleanly from playhead without replay after an outage longer than lookahead exhausts the buffer", async () => {
	const { scope, clock } = fixture();
	const lookaheadSec = 4;
	const outageSec = 7;
	const h = createHarness(scope, clock, { lookahead: Duration.secs(lookaheadSec) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());

	const prefillMs = (lookaheadSec + 1) * 1000;
	for (let pts = 0; pts < prefillMs; pts += PACKET) pub.write(pts);
	let nextPts = prefillMs;
	const liveStream = (elapsedMs: number) => {
		const target = prefillMs + elapsedMs;
		while (nextPts <= target) {
			pub.write(nextPts);
			nextPts += PACKET;
		}
	};

	await h.runFor(1000, { onTick: liveStream });
	expect(h.player.broadcast.out.status.peek()).toBe("live");
	const suspendsBefore = h.suspendCount();

	// Drop session for longer than lookahead: first ~3 s drain seamlessly, then buffer exhausts.
	h.setOnline(false);
	h.dropSession();

	const firstPart = await h.runFor(2500, { onTick: liveStream });
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");
	expect(firstPart.silent).toEqual([]);
	expect(h.suspendCount()).toBe(suspendsBefore);

	const restOfOutage = await h.runFor((outageSec - 2.5) * 1000, { onTick: liveStream });
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");
	expect(restOfOutage.silent.length).toBeGreaterThan(0);
	expect(h.player.audio.out.error.peek()).toBeUndefined();
	expect(h.player.video.out.error.peek()).toBeUndefined();

	const lastVideoBeforeReconnect = defined([...firstPart.pictures, ...restOfOutage.pictures].at(-1)).timestamp;

	// Reconnect with the same identity; playback resumes forward without replaying already-heard media.
	h.setOnline(true);
	const after = await h.runFor(3000, { onTick: liveStream });
	expect(h.player.broadcast.out.status.peek()).toBe("live");
	expect(h.player.audio.out.error.peek()).toBeUndefined();
	expect(h.player.video.out.error.peek()).toBeUndefined();
	expect(after.audible.length).toBeGreaterThan(200);
	expect(after.pictures.length).toBeGreaterThan(20);
	// Every newly painted picture after reconnect must be strictly past the last picture already shown.
	const newPictures = after.pictures.filter((p) => p.timestamp !== lastVideoBeforeReconnect);
	expect(newPictures.length).toBeGreaterThan(20);
	expect(newPictures[0].timestamp).toBeGreaterThan(lastVideoBeforeReconnect);
	expectMonotonicVideo(newPictures);
	// Steady-state post-reconnect audio (once resumed) has zero replays.
	const steadyAudio = after.audible.slice(-400);
	expectMonotonicAudio(steadyAudio);
});

test("rides out repeated transient session losses without silence or replay", async () => {
	const { scope, clock } = fixture();
	const lookaheadSec = 8;
	const h = createHarness(scope, clock, { lookahead: Duration.secs(lookaheadSec) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());

	const prefillMs = (lookaheadSec + 2) * 1000;
	for (let pts = 0; pts < prefillMs; pts += PACKET) pub.write(pts);
	let nextPts = prefillMs;
	const liveStream = (elapsedMs: number) => {
		const target = prefillMs + elapsedMs;
		while (nextPts <= target) {
			pub.write(nextPts);
			nextPts += PACKET;
		}
	};

	await h.runFor(1000, { onTick: liveStream });
	const suspendsBefore = h.suspendCount();
	const allAudio: { at: number; media: number }[] = [];
	const allPictures: { at: number; timestamp: number; publisher: number }[] = [];

	for (let round = 0; round < 2; round++) {
		h.setOnline(false);
		h.dropSession();
		const outage = await h.runFor(2500, { onTick: liveStream });
		expect(h.player.broadcast.out.status.peek()).toBe("connecting");
		expect(outage.silent).toEqual([]);
		expect(h.suspendCount()).toBe(suspendsBefore);
		allAudio.push(...outage.audible);
		allPictures.push(...outage.pictures);

		h.setOnline(true);
		const recovered = await h.runFor(2500, { onTick: liveStream });
		expect(h.player.broadcast.out.status.peek()).toBe("live");
		expect(recovered.silent).toEqual([]);
		expect(h.suspendCount()).toBe(suspendsBefore);
		allAudio.push(...recovered.audible);
		allPictures.push(...recovered.pictures);
	}

	expectMonotonicAudio(allAudio);
	expectMonotonicVideo(allPictures);
	expect(h.player.audio.out.error.peek()).toBeUndefined();
	expect(h.player.video.out.error.peek()).toBeUndefined();
});

test("identity-less wire (moq-lite-06) resets cleanly on reconnect instead of assuming same generation", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, {
		alpn: ALPN_06,
		lookahead: Duration.secs(6),
	});
	const pub1 = publish(h.server, 1);
	let pub2: ReturnType<typeof publish> | undefined;
	scope.defer(() => {
		pub1.close();
		pub2?.close();
	});

	for (let pts = 0; pts < 7000; pts += PACKET) pub1.write(pts);
	await h.runFor(1000);
	expect(h.player.broadcast.out.status.peek()).toBe("live");
	const firstIdentity = h.player.broadcast.out.active.peek()?.identity;

	// Drop session, replace broadcast with a lower-PTS stream (pts starting at 0, publisher 2), reconnect.
	h.setOnline(false);
	h.dropSession();
	const duringOutage = await h.runFor(1500);
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");
	// Buffered lookahead still drains during connecting.
	expect(duringOutage.silent).toEqual([]);

	pub1.close();
	pub2 = publish(h.server, 2);
	for (let pts = 0; pts < 3000; pts += PACKET) pub2.write(pts);
	let nextPts = 3000;

	h.setOnline(true);
	const after = await h.runFor(2000, {
		onTick: () => {
			pub2?.write(nextPts);
			nextPts += PACKET;
		},
	});
	expect(h.player.broadcast.out.status.peek()).toBe("live");
	// Identity-less wire mints a distinct identity per session, never assuming same generation.
	expect(h.player.broadcast.out.active.peek()?.identity).not.toBe(firstIdentity);
	// Must have reset cleanly and switched to publisher 2 instead of waiting for pts > old playhead.
	expect(after.pictures.some((p) => p.publisher === 2)).toBe(true);
	expect(h.player.audio.out.error.peek()).toBeUndefined();
	expect(h.player.video.out.error.peek()).toBeUndefined();
});

test("normal broadcast finish plays out its entire buffered tail before going offline", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(4) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());

	const totalMs = 3000;
	for (let pts = 0; pts < totalMs; pts += PACKET) pub.write(pts);
	pub.finish();

	const played = await h.runFor(4000);
	expect(played.pictures.length).toBeGreaterThan(50);
	expect(defined(played.pictures.at(-1)).timestamp).toBe(totalMs - FRAME);
	expect(h.player.audio.out.ended.peek()).toBe(true);
	expect(h.player.video.out.ended.peek()).toBe(true);
	expect(h.player.broadcast.out.status.peek()).toBe("offline");
});

test("new broadcast identity cuts over immediately while draining lookahead", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(6) });
	const pub1 = publish(h.server, 1);
	let pub2: ReturnType<typeof publish> | undefined;
	scope.defer(() => {
		pub1.close();
		pub2?.close();
	});

	for (let pts = 0; pts < 8000; pts += PACKET) pub1.write(pts);
	await h.runFor(1000);
	expect(h.device.painted?.publisher).toBe(1);

	h.setOnline(false);
	h.dropSession();
	const draining = await h.runFor(1000);
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");
	expect(draining.silent).toEqual([]);

	// Server replaces with a different identity (feed-2) starting fresh at pts 0.
	pub1.close();
	pub2 = publish(h.server, 2);
	for (let pts = 0; pts < 4000; pts += PACKET) pub2.write(pts);
	let nextPts = 4000;

	h.setOnline(true);
	const after = await h.runFor(1500, {
		onTick: () => {
			pub2?.write(nextPts);
			nextPts += PACKET;
		},
	});
	expect(h.player.broadcast.out.status.peek()).toBe("live");
	// Must immediately cut over to publisher 2 rather than waiting for feed-1's remaining 5 s lookahead.
	const firstPub2 = defined(after.pictures.find((p) => p.publisher === 2));
	expect(firstPub2.at - 2000).toBeLessThan(1000);
	expect(h.player.audio.out.error.peek()).toBeUndefined();
	expect(h.player.video.out.error.peek()).toBeUndefined();
});

test("mute stops draining immediately during connecting", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(6) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 8000; pts += PACKET) pub.write(pts);
	await h.runFor(1000);

	h.setOnline(false);
	h.dropSession();
	await h.runFor(500);
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");

	h.muted.set(true);
	const afterMute = await h.runFor(500);
	expect(afterMute.audible).toEqual([]);
});

test("video disable stops draining immediately during connecting", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(6) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 8000; pts += PACKET) pub.write(pts);
	await h.runFor(1000);

	h.setOnline(false);
	h.dropSession();
	await h.runFor(500);
	const drawsBefore = h.device.draws.length;

	h.visible.set("never");
	await h.runFor(500);
	expect(h.device.draws.length).toBe(drawsBefore);
});

test("mode switch (live -> dvr) stops draining immediately during connecting", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(6) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 8000; pts += PACKET) pub.write(pts);
	await h.runFor(1000);

	h.setOnline(false);
	h.dropSession();
	await h.runFor(500);
	const drawsBefore = h.device.draws.length;

	h.mode.set("dvr");
	const afterSwitch = await h.runFor(500);
	expect(afterSwitch.audible).toEqual([]);
	expect(h.device.draws.length).toBe(drawsBefore);
});

test("live reset() drops queued audio immediately during connecting (PR #15240 contract)", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(6) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 8000; pts += PACKET) pub.write(pts);
	await h.runFor(1000);

	h.setOnline(false);
	h.dropSession();
	await h.runFor(500);
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");

	h.player.reset();
	const afterReset = await h.runFor(500);
	expect(afterReset.audible).toEqual([]);
});

test("close() tears down immediately during connecting without leaking audio or video", async () => {
	const { scope, clock, during } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(6) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 8000; pts += PACKET) pub.write(pts);
	await h.runFor(1000);

	h.setOnline(false);
	h.dropSession();
	await h.runFor(500);
	const drawsBefore = h.device.draws.length;

	const context = h.player.audio.out.context.peek();
	h.player.close();
	const afterClose = await h.runFor(500);
	expect(afterClose.audible).toEqual([]);
	expect(h.device.draws.length).toBe(drawsBefore);
	expect(context?.state).toBe("closed");
	await during(yieldNow());
});

test("keeps rotation, flip, and display dimensions while draining video during connecting", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(6) });
	const pub = publish(h.server, 1, { rotation: 90, flip: true });
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 8000; pts += PACKET) pub.write(pts);

	await h.runFor(1000);
	expect(h.player.video.catalog.peek()?.rotation).toBe(90);
	expect(h.player.video.catalog.peek()?.flip).toBe(true);
	expect(h.player.video.out.display.peek()).toEqual({ width: 360, height: 640 });

	h.setOnline(false);
	h.dropSession();
	const outage = await h.runFor(1500);
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");
	expect(outage.pictures.length).toBeGreaterThan(20);
	expect(h.player.video.catalog.peek()?.rotation).toBe(90);
	expect(h.player.video.catalog.peek()?.flip).toBe(true);
	expect(h.player.video.out.display.peek()).toEqual({ width: 360, height: 640 });
});

test("DVR same-identity reconnect resumes from current playhead without rewinding to origin.start", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { mode: "dvr", lookahead: Duration.secs(2) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 10_000; pts += PACKET) pub.write(pts);
	pub.finish();

	const before = await h.runFor(2500);
	expect(h.player.broadcast.out.status.peek()).toBe("live");
	const playheadBefore = defined(h.player.sync.now()).asMillis();
	expect(playheadBefore).toBeGreaterThan(1500);
	expect(before.pictures.length).toBeGreaterThan(20);

	// Drop and reconnect with the same identity.
	h.setOnline(false);
	h.dropSession();
	const outage = await h.runFor(1000);
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");
	expect(outage.silent).toEqual([]);

	h.setOnline(true);
	const after = await h.runFor(2000);
	expect(h.player.broadcast.out.status.peek()).toBe("live");
	const playheadAfter = defined(h.player.sync.now()).asMillis();
	expect(playheadAfter).toBeGreaterThan(playheadBefore + 1500);
	expectMonotonicVideo([...outage.pictures, ...after.pictures]);
	expect(h.player.audio.out.error.peek()).toBeUndefined();
	expect(h.player.video.out.error.peek()).toBeUndefined();
});

test("switching channel name during connecting stops draining the previous broadcast immediately", async () => {
	const { scope, clock, during } = fixture();
	const h = createHarness(scope, clock, { lookahead: Duration.secs(6) });
	const pub = publish(h.server, 1);
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 8000; pts += PACKET) pub.write(pts);
	await h.runFor(1000);

	h.setOnline(false);
	h.dropSession();
	await h.runFor(500);
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");
	const drawsBefore = h.device.draws.length;

	h.name.set(Path.from("other.hang"));
	await during(yieldNow());
	// The first quantum after flush only carries the renderer's 2ms (96-sample) de-click fade-out.
	const fadeOut = h.device.quantum();
	expect(fadeOut?.slice(96).every((s) => s === 0)).toBe(true);
	expect(h.player.audio.out.buffered.peek()).toEqual([]);
	expect(h.player.video.out.frame.peek()).toBeUndefined();
	const afterSwitch = await h.runFor(500);
	expect(afterSwitch.audible).toEqual([]);
	expect(h.device.draws.length).toBe(drawsBefore);
});

test("auto delay holds declared catalog delay while draining during connecting", async () => {
	const { scope, clock } = fixture();
	const h = createHarness(scope, clock, { delay: "auto", lookahead: Duration.secs(6) });
	const pub = publish(h.server, 1, { catalogDelay: 400 });
	scope.defer(() => pub.close());
	for (let pts = 0; pts < 9000; pts += PACKET) pub.write(pts);
	let nextPts = 9000;
	const liveStream = (elapsedMs: number) => {
		const target = 9000 + elapsedMs;
		while (nextPts <= target) {
			pub.write(nextPts);
			nextPts += PACKET;
		}
	};

	await h.runFor(1000, { onTick: liveStream });
	const delayBefore = h.player.sync.out.delay.peek().asMillis();
	expect(delayBefore).toBeGreaterThanOrEqual(400);

	h.setOnline(false);
	h.dropSession();
	const outage = await h.runFor(1500, { onTick: liveStream });
	expect(h.player.broadcast.out.status.peek()).toBe("connecting");
	expect(outage.silent).toEqual([]);
	expect(h.player.sync.out.delay.peek().asMillis()).toBeGreaterThanOrEqual(400);
	expect(h.player.audio.out.stats.peek()?.skips ?? 0).toBe(0);
});

test("manual-catalog broadcast retires audio and clears video when going offline", async () => {
	const { scope, clock } = fixture();
	clock.jump(Duration.secs(1));
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const route = origin.route(NAME, { identity: { id: Identity.parse("manual-1"), epoch: 0n } });
	const mic = defined(
		route.broadcast.createTrack("mic", { timescale: Time.Timescale.MICRO, maxAge: Duration.secs(10) }),
	);
	const cam = defined(
		route.broadcast.createTrack("sd", { timescale: Time.Timescale.MICRO, maxAge: Duration.secs(10) }),
	);
	const audio = new Legacy.Producer(mic, new Legacy.Format("audio"));
	const video = new Legacy.Producer(cam, new Legacy.Format("video"));
	scope.defer(() => {
		route.close();
		audio.close();
		video.close();
	});
	for (let pts = 0; pts < 4000; pts += PACKET) {
		audio.encode(new Uint8Array([0xf8]), Duration.millis(pts), pts % JOIN.asMillis() === 0);
		if (pts % FRAME === 0)
			video.encode(new Uint8Array([36, 1, Number(pts % GOP === 0)]), Duration.millis(pts), pts % GOP === 0);
	}
	const device = scope.use(browser(undefined));
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: "manual",
		catalog: {
			video: {
				renditions: {
					sd: Catalog.VideoConfigSchema.parse({
						codec: "avc1.640028",
						container: { kind: "legacy" },
						codedHeight: 360,
						codedWidth: 640,
						bitrate: VIDEO_BITRATE,
						framerate: 1000 / FRAME,
					}),
				},
			},
			audio: {
				renditions: {
					mic: Catalog.AudioConfigSchema.parse({
						codec: "opus",
						container: { kind: "legacy" },
						sampleRate: RATE,
						numberOfChannels: 1,
						bitrate: AUDIO_BITRATE,
					}),
				},
			},
		},
		delay: Duration.millis(DELAY),
		lookahead: Duration.secs(3),
		video: { canvas: device.canvas, visible: "always", backend: "2d" },
	});
	scope.defer(() => player.close());

	for (let i = 0; i < 40; i++) {
		await clock.advance(Duration.millis(FRAME));
		device.quantum();
		device.refresh();
	}
	expect(player.video.out.frame.peek()).toBeDefined();

	// Take the broadcast offline; manual-catalog mode must not stay stuck draining.
	route.close();
	audio.close();
	video.close();
	await clock.advance(Duration.millis(200));
	expect(player.video.out.frame.peek()).toBeUndefined();
	expect(player.audio.out.jitter.peek()).toBeUndefined();
});
