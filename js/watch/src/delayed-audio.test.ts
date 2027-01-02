// Switching live between an audio rendition at the live edge and one the catalog says trails it by
// seconds, as a translation does: https://github.com/moq-dev/moq/issues/14621. Mirrors
// `rs/moq-watch/src/player/test/delayed.rs`.

import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { JOIN, Legacy, MAX_AGE } from "@moq/hang/container";
import { Snapshot } from "@moq/json";
import { Identity, Origin, Time } from "@moq/net";
import { Signal } from "@moq/signals";
import { accept } from "../../net/src/connection/accept.ts";
import { connect } from "../../net/src/connection/connect.ts";
import { fixture } from "../../net/src/fixture.test-util.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { createMockTransportPair } from "../../net/src/mock.ts";
import type * as Audio from "./audio/index.ts";
import { defined } from "./defined.test-util.ts";
import { browser, mediaOf, PACKET, QUANTUM_MS, RATE } from "./playback.test-util.ts";
import { Player } from "./player.ts";
import { FRAME, GOP, NAME } from "./recording.test-util.ts";
import type { Delay } from "./sync.ts";
import { Timeline } from "./timeline.ts";
import type { Visible } from "./video/renderer.ts";

const URL_ = new URL("https://localhost:4443/");
const LAG = 4000;
const QUANTUM = Duration.millis(QUANTUM_MS);
const PACKET_TIME = Duration.millis(PACKET);
/** What a player holds of media arriving in time: a frame of each, and a codec's or a refresh's worth. */
const LIVE = 200;
/** How long the packet levels of the fake codec go without repeating. */
const LEVELS = 10_000;

type Sample = {
	at: number;
	/** Media due now, in ms, by the shared clock. */
	delay: number;
	/** The media sounding, in ms, unless silent or blending two packets. */
	audio?: number;
	silent: boolean;
	/** The media shown, in ms. */
	video?: number;
};

type Options = {
	/** Open a new audio group for each packet. */
	single?: boolean;
	/** The catalog `delay` of the secondary rendition. */
	declared?: number;
	/** How far it actually trails. */
	lag?: number;
	/** The `[from, to)` media its publisher never sends, in ms. */
	missing?: [number, number];
	/** Play over a link this long one way, in ms, rather than beside the publisher. */
	latency?: number;
	/** Leave video out. */
	audioOnly?: boolean;
	/** The player's delay. */
	delay?: Delay;
	/** The group the player is in. */
	timeline?: Timeline;
};

/** A live broadcast of video and `primary` audio, whose `secondary` audio carries the same media `lag` later. */
function live({ single, declared = LAG, lag = LAG, missing, latency, audioOnly, delay, timeline }: Options = {}) {
	const { scope, clock, advance } = fixture();
	const device = scope.use(browser(undefined));
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const route = origin.route(NAME, { identity: { id: Identity.parse("live"), epoch: 0n } });
	scope.defer(() => route.close());
	const { broadcast } = route;
	const media = (name: string) =>
		defined(broadcast.createTrack(name, { timescale: Time.Timescale.MICRO, maxAge: MAX_AGE }));
	const video = new Legacy.Producer(media("video"), new Legacy.Format("video"));
	const audio = {
		primary: new Legacy.Producer(media("primary"), new Legacy.Format("audio")),
		secondary: new Legacy.Producer(media("secondary"), new Legacy.Format("audio")),
	};
	const catalog = new Snapshot.Producer<Catalog.Root>({
		track: defined(broadcast.createTrack(Catalog.TRACK, { timescale: Time.Timescale.MILLI, maxAge: MAX_AGE })),
		deltas: false,
	});
	scope.defer(() => {
		video.close();
		audio.primary.close();
		audio.secondary.close();
		catalog.close();
	});
	let written = 0;
	const config = (delay?: number) =>
		Catalog.AudioConfigSchema.parse({
			codec: "opus",
			container: { kind: "legacy" },
			sampleRate: RATE,
			numberOfChannels: 1,
			delay,
		});
	const list = (delay: number | undefined, secondary = true) =>
		catalog.update(
			{
				video: audioOnly
					? undefined
					: {
							renditions: {
								video: Catalog.VideoConfigSchema.parse({
									codec: "avc1.640028",
									container: { kind: "legacy" },
									codedHeight: 1080,
									codedWidth: 1920,
									framerate: 1000 / FRAME,
								}),
							},
						},
				sync: { clock: { wall: Catalog.u53(0), timescale: 1_000_000 } },
				audio: { renditions: { primary: config(), ...(secondary ? { secondary: config(delay) } : {}) } },
			},
			Time.Timestamp.fromMillis(written),
		);

	list(declared);

	const visible = new Signal<Visible>("always");
	const target = new Signal<Audio.Target | undefined>({ name: "primary" });
	let ended = false;
	let muted = false;
	// Send each packet as it arrives. Use the publisher's normal join interval locally and
	// keep the link's 200 ms groups, where each group costs a stream.
	const audioGroup = latency ? 200 : single ? PACKET : JOIN.asMillis();
	const key = (pts: number) => pts % audioGroup === 0;
	// Everything captured up to `to`.
	const packet = new Uint8Array([0xf8]); // 20 ms Opus TOC
	const write = (to: number) => {
		for (; written <= to; written += PACKET) {
			if (!muted) audio.primary.encode(packet, Duration.millis(written), key(written));
			const late = written - lag;
			if (late >= 0 && !ended && !(missing && late >= missing[0] && late < missing[1]))
				audio.secondary.encode(packet, Duration.millis(late), key(late));
			if (written % FRAME === 0) {
				const opens = written % GOP === 0;
				video.encode(new Uint8Array([108, 0, Number(opens)]), Duration.millis(written), opens);
			}
		}
	};

	// The player joins a broadcast already running, whose secondary rendition holds history too.
	let at = 0;
	let player: Player | undefined;
	const start = async (from: number) => {
		while (at < from) {
			write(at);
			await clock.advance(PACKET_TIME);
			at += PACKET;
		}
		let viewer = origin;
		if (latency) {
			viewer = new Origin.Producer();
			scope.defer(() => viewer.close());
			const pair = createMockTransportPair(Lite.ALPN_07, { latency: Duration.millis(latency) });
			const sessions = Promise.all([
				connect({ url: URL_, transport: pair.client, consume: viewer }),
				accept({ url: URL_, transport: pair.server, publish: origin.consume() }),
			]);
			scope.defer(() => void sessions.then((ended) => ended.forEach((session) => void session.close())));
		}
		player = new Player({
			origin: viewer,
			name: NAME,
			catalogFormat: "hang",
			video: { canvas: device.canvas, visible, backend: "2d" },
			audio: { target },
			timeline,
			...(delay === undefined ? {} : { delay }),
		});
		scope.defer(() => player?.close());
		return player;
	};

	// The display refreshes at 60 Hz. Still sample what is on screen every audio quantum.
	let refresh = 0;
	/** Play for `duration` ms, sampling each quantum. */
	const play = async (duration: number) => {
		const samples: Sample[] = [];
		const end = at + duration;
		for (; at < end; at += QUANTUM_MS) {
			write(at);
			const quantum = device.quantum();
			let level = quantum?.[0] ?? 0;
			let silent = level === 0;
			if (quantum) {
				for (let i = 1; i < quantum.length; i++) {
					if (quantum[i] !== level) {
						level = 0;
						silent = false;
						break;
					}
				}
			}
			if (at >= refresh) {
				device.refresh();
				refresh = (Math.floor((at * 60) / 1000) + 1) * (1000 / 60);
			}
			// The level repeats, so place it by the live edge, which nothing sounds ahead of.
			const audio = level === 0 ? undefined : at - ((((at - mediaOf(level)) % LEVELS) + LEVELS) % LEVELS);
			samples.push({
				at,
				delay: defined(player).sync.out.delay.peek().asMillis(),
				audio,
				silent,
				video: device.painted && device.painted.timestamp / 1000,
			});
			await advance(QUANTUM);
		}
		return samples;
	};

	return {
		start,
		play,
		list,
		target,
		visible,
		/** The primary's publisher sends nothing more. */
		mute() {
			muted = true;
		},
		/** End the secondary's track: at its end, or as its publisher failing. */
		end(how: "finish" | "close") {
			ended = true;
			if (how === "finish") audio.secondary.finish();
			else audio.secondary.close();
		},
	};
}

const silent = (samples: Sample[]) => samples.filter((sample) => sample.silent).length * QUANTUM_MS;

/** Audio sounds throughout, `trail` ms behind the live edge, and the picture is with it. */
function steady(samples: Sample[], trail: [number, number]) {
	expect(silent(samples)).toBeLessThan(PACKET);
	for (const { at, audio, video } of samples) {
		if (audio === undefined) continue;
		expect(at - audio).toBeGreaterThanOrEqual(trail[0]);
		expect(at - audio).toBeLessThanOrEqual(trail[1]);
		if (video !== undefined) expect(Math.abs(audio - video)).toBeLessThanOrEqual(2 * FRAME);
	}
}

const trailing = (lag: number): [number, number] => [lag, lag + LIVE];

/** Nothing plays twice: media only moves forward, to within a time-stretched packet. */
function forward(samples: Sample[]) {
	const heard = samples.flatMap(({ audio }) => (audio === undefined ? [] : [audio]));
	const shown = samples.flatMap(({ video }) => (video === undefined ? [] : [video]));
	for (const media of [heard, shown])
		for (let i = 1; i < media.length; i++) expect(media[i]).toBeGreaterThanOrEqual(media[i - 1] - PACKET);
}

test("a listed delay costs a viewer of the primary rendition nothing", async () => {
	const room = live();
	const player = await room.start(6000);
	await room.play(1000);
	steady(await room.play(6000), [0, LIVE]);
	expect(player.sync.out.delay.peek().asMillis()).toBeLessThan(LIVE);
	expect(player.audio.out.stats.peek()?.skips).toBe(0);
});

test.each([false, true])(
	"switching live into a delayed rendition and back keeps audio with the picture (single packet groups: %p)",
	async (single) => {
		const room = live({ single });
		const player = await room.start(6000);
		const before = await room.play(2000);

		room.target.set({ name: "secondary" });
		const into = await room.play(LAG + 1000);
		// The clock moves back at once, and what already played is waited out rather than played again.
		expect(into[Math.ceil(PACKET / QUANTUM_MS)].delay).toBeGreaterThanOrEqual(LAG);
		expect(silent(into)).toBeLessThan(LAG + 2 * PACKET);
		const late = player.audio.out.stats.peek()?.late;
		const held = await room.play(5000);
		steady(held, trailing(LAG));
		expect(player.audio.out.stats.peek()?.late).toBe(late);

		room.target.set({ name: "primary" });
		const back = await room.play(3000);
		expect(silent(back)).toBeLessThan(LIVE);
		const after = await room.play(5000);
		steady(after, [0, LIVE]);
		expect(player.sync.out.delay.peek().asMillis()).toBeLessThan(LIVE);
		forward([...before, ...into, ...held, ...back, ...after]);
	},
);

test("an audio-only viewer switches into a delayed rendition and back", async () => {
	const room = live({ audioOnly: true });
	await room.start(6000);
	await room.play(2000);
	room.target.set({ name: "secondary" });
	await room.play(LAG + 1000);
	const held = await room.play(10_000);
	steady(held, trailing(LAG));
	room.target.set({ name: "primary" });
	await room.play(3000);
	steady(await room.play(5000), [0, LIVE]);
});

test.each([-300, 300, LAG])("audio %d ms off its declared delay stays with the picture", async (off) => {
	const room = live(off === LAG ? { declared: 0 } : { lag: LAG + off });
	const player = await room.start(6000);
	await room.play(1000);
	room.target.set({ name: "secondary" });
	await room.play(LAG + 5000);
	steady(await room.play(4000), trailing(LAG + (off === LAG ? 0 : Math.max(off, 0))));
	room.target.set({ name: "primary" });
	await room.play(2000);
	steady(await room.play(4000), [0, LIVE]);
	expect(player.sync.out.delay.peek().asMillis()).toBeLessThan(LIVE);
});

// Switched back before the clock has measured how far the delayed rendition trails, the delay falls
// at once and leaves its last packets unplayable. Nothing may wait for them.
test.each([undefined, 100])("switching straight back resumes the primary, %p ms away", async (latency) => {
	const room = live({ latency });
	await room.start(4400);
	await room.play(600);
	room.target.set({ name: "secondary" });
	const into = await room.play(LAG + 600);
	// A switch back from silence would miss the delayed packets the player has to leave behind.
	expect(into.some(({ at, audio }) => audio !== undefined && at - audio >= LAG)).toBe(true);
	room.target.set({ name: "primary" });
	// Asking for the primary again takes a round trip.
	expect(silent(await room.play(1000))).toBeLessThan(LIVE + 2 * (latency ?? 0));
	await room.play(2000);
	steady(await room.play(500), trailing(latency ?? 0));
});

test("a delayed rendition the catalog drops hands over, though its track plays on", async () => {
	const room = live();
	await room.start(4400);
	await room.play(600);
	room.target.set({ name: "secondary" });
	await room.play(LAG + 600);
	room.list(LAG, false);
	expect(silent(await room.play(1000))).toBeLessThan(LIVE);
	await room.play(2000);
	steady(await room.play(500), [0, LIVE]);
});

test("a delay the catalog raises while the rendition plays is taken up", async () => {
	const room = live({ declared: 3000, lag: LAG });
	await room.start(6000);
	await room.play(1000);
	room.target.set({ name: "secondary" });
	await room.play(1000);
	room.list(LAG);
	await room.play(LAG + 1000);
	steady(await room.play(5000), trailing(LAG));
	room.target.set({ name: "primary" });
	await room.play(3000);
	steady(await room.play(4000), [0, LIVE]);
});

test("a delay first declared once the rendition took over is not held twice", async () => {
	const room = live({ declared: 0, audioOnly: true });
	await room.start(6000);
	await room.play(1000);
	room.target.set({ name: "secondary" });
	await room.play(LAG + 5000);
	room.list(LAG);
	steady(await room.play(3000), trailing(LAG));
	room.target.set({ name: "primary" });
	await room.play(3000);
	steady(await room.play(3000), [0, LIVE]);
});

// Video holds the clock at the live edge, and a delay that can't grow never reaches the rendition.
const FIXED = Duration.millis(500);
const CAPPED = { max: Duration.millis(1000) };
test.each([
	["fixed", LAG, FIXED],
	["fixed", 0, FIXED],
	["capped", LAG, CAPPED],
	["capped", 0, CAPPED],
] as const)("a %s delay too short for one declaring %d ms keeps the outgoing audio", async (_, declared, delay) => {
	const room = live({ declared, delay });
	await room.start(6000);
	await room.play(1000);
	room.target.set({ name: "secondary" });
	await room.play(LAG + 4000);
	expect(silent(await room.play(3000))).toBeLessThan(PACKET);
});

test("a group's fixed delay keeps the outgoing audio too", async () => {
	const timeline = new Timeline({ delay: FIXED });
	const room = live({ timeline });
	const player = await room.start(6000);
	await room.play(3000);
	expect(player.sync.out.timeline.peek()).toEqual({ kind: "joined" });
	room.target.set({ name: "secondary" });
	await room.play(LAG + 4000);
	expect(silent(await room.play(3000))).toBeLessThan(PACKET);
	timeline.close();
});

test("a delay declared late is not held twice once video leaves", async () => {
	const room = live({ declared: 0 });
	await room.start(6000);
	await room.play(1000);
	room.target.set({ name: "secondary" });
	await room.play(LAG + 5000);
	room.list(LAG);
	await room.play(1000);
	room.visible.set("never");
	await room.play(3000);
	const alone = await room.play(3000);
	expect(silent(alone)).toBeLessThan(PACKET);
	for (const { at, audio } of alone) if (audio !== undefined) expect(at - audio).toBeLessThanOrEqual(LAG + LIVE);
});

test("an audio-only viewer with a fixed delay follows the delayed rendition", async () => {
	const room = live({ audioOnly: true, delay: FIXED });
	await room.start(6000);
	await room.play(1000);
	room.target.set({ name: "secondary" });
	await room.play(LAG + 6000);
	steady(await room.play(3000), [LAG, LAG + 500 + LIVE]);
});

test("an undeclared rendition takes over from one that stalled", async () => {
	const room = live({ declared: 0 });
	await room.start(6000);
	await room.play(1000);
	room.mute();
	await room.play(5000);
	room.target.set({ name: "secondary" });
	await room.play(LAG + 5000);
	steady(await room.play(3000), trailing(LAG));
});

test("groups missing as the delayed rendition takes over are the only audio lost", async () => {
	// Joined at 8 s, the secondary first sounds what the primary had not, at 8 s of media.
	const room = live({ missing: [8200, 8600] });
	await room.start(6000);
	await room.play(2000);
	room.target.set({ name: "secondary" });
	const into = await room.play(LAG + 2000);
	expect(silent(into)).toBeLessThan(LAG + 400 + LIVE);
	steady(await room.play(3000), trailing(LAG));
});

for (const how of ["finish", "close"] as const) {
	for (const when of [40, LAG / 2, LAG + 1000]) {
		test(`the delayed rendition's ${how} ${when} ms into a switch leaves the primary playable`, async () => {
			const room = live();
			const player = await room.start(6000);
			await room.play(1000);
			room.target.set({ name: "secondary" });
			await room.play(when);
			room.end(how);
			await room.play(1000);
			room.list(LAG, false);
			await room.play(2000);
			steady(await room.play(4000), [0, LIVE]);
			expect(player.audio.out.error.peek()).toBeUndefined();
			expect(player.sync.out.delay.peek().asMillis()).toBeLessThan(LIVE);
		});
	}
}
