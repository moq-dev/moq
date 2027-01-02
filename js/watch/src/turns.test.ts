// A player crossing presentation windows end to end: turns of speech, barge-ins, splices, and replays.

import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Legacy } from "@moq/hang/container";
import { Snapshot } from "@moq/json";
import { Identity, Origin, Time } from "@moq/net";
import { fixture } from "../../net/src/fixture.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { browser, DECODE, mediaOf, PACKET, QUANTUM_MS, RATE } from "./playback.test-util.ts";
import { Player } from "./player.ts";
import { FRAME, frames, GOP, NAME, watch } from "./recording.test-util.ts";

const DELAY = 100;
// Speech synthesized faster than real time is held rather than skipped.
const LOOKAHEAD = 25_000;

type Window = { start?: number; end?: number };

/** Publishes turns, each its own track, whose windows the catalog declares. */
function speaker(origin: Origin.Producer) {
	const route = origin.route(NAME, { identity: { id: Identity.parse("speaker"), epoch: 0n } });
	const { broadcast } = route;
	const catalog = new Snapshot.Producer<Catalog.Root>({
		track: defined(broadcast.createTrack(Catalog.TRACK, { timescale: Time.Timescale.MILLI, maxAge: null })),
		deltas: false,
	});
	const media = (name: string) =>
		defined(broadcast.createTrack(name, { timescale: Time.Timescale.MICRO, maxAge: null }));
	const closers: (() => void)[] = [];
	let revision = 0;

	return {
		/** Open an audio track, written a 200 ms group at a time. */
		audio(name: string) {
			const track = new Legacy.Producer(media(name), new Legacy.Format("audio"));
			closers.push(() => track.close());
			let opened = 0;
			return {
				write(from: number, to: number) {
					for (let pts = from; pts < to; pts += PACKET)
						track.encode(new Uint8Array([0xf8]), Duration.millis(pts), !opened++ || pts % 200 === 0);
				},
				finish: () => track.finish(),
				/** End the track without finishing it, as a dropped publisher does. */
				drop: () => track.close(),
			};
		},
		/** Open a video track whose pictures carry `tag`. */
		video(name: string, tag: number, height: number) {
			const track = new Legacy.Producer(media(name), new Legacy.Format("video"));
			closers.push(() => track.close());
			return {
				write(from: number, to: number) {
					for (let pts = from; pts < to; pts += FRAME) {
						const key = pts === from || pts % GOP === 0;
						track.encode(new Uint8Array([height / 10, tag, Number(key)]), Duration.millis(pts), key);
					}
				},
				finish: () => track.finish(),
			};
		},
		/** Publish the renditions and their windows, in effect from `at` ms. */
		declare(
			sections: { audio?: Record<string, Window>; video?: Record<string, Window & { height: number }> },
			at = revision + 1,
		) {
			revision = at;
			catalog.update(
				{
					audio: sections.audio && {
						renditions: Object.fromEntries(
							Object.entries(sections.audio).map(([name, window]) => [
								name,
								Catalog.AudioConfigSchema.parse({
									codec: "opus",
									container: { kind: "legacy" },
									sampleRate: RATE,
									numberOfChannels: 1,
									...window,
								}),
							]),
						),
					},
					video: sections.video && {
						renditions: Object.fromEntries(
							Object.entries(sections.video).map(([name, { height, ...window }]) => [
								name,
								Catalog.VideoConfigSchema.parse({
									codec: "avc1.640028",
									container: { kind: "legacy" },
									codedHeight: height,
									codedWidth: (height * 16) / 9,
									framerate: 1000 / FRAME,
									...window,
								}),
							]),
						),
					},
				},
				Time.Timestamp.fromMillis(at),
			);
		},
		close() {
			route.close();
			for (const close of closers) close();
			catalog.close();
		},
	};
}

function listen(options: { mode?: "dvr"; muted?: boolean; lookahead?: number } = {}) {
	const { scope, clock } = fixture();
	clock.jump(Duration.secs(1));
	const device = scope.use(browser(undefined));
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const publisher = speaker(origin);
	scope.defer(() => publisher.close());
	const join = () => {
		const player = new Player({
			origin,
			name: NAME,
			mode: options.mode,
			delay: Duration.millis(DELAY),
			lookahead: Duration.millis(options.lookahead ?? 0),
			video: { canvas: device.canvas, visible: "always", backend: "2d" },
			audio: { muted: !!options.muted },
		});
		scope.defer(() => player.close());
		return player;
	};
	/**
	 * Let `duration` ms pass, collecting the media time of each packet heard, in order. A `live` turn
	 * is written in real time meanwhile, from its `from` ms.
	 */
	let last: number | undefined;
	const hear = async (duration: number, live?: { turn: { write(from: number, to: number): void }; from: number }) => {
		const heard: number[] = [];
		let written = 0;
		for (let i = 0; i * QUANTUM_MS < duration; i++) {
			for (; live && written <= i * QUANTUM_MS; written += PACKET)
				live.turn.write(live.from + written, live.from + written + PACKET);
			let previous = 0;
			for (const sample of device.quantum() ?? []) {
				// A packet holds one level, where a fade ramps between samples.
				const steady = sample !== 0 && sample === previous;
				previous = sample;
				if (!steady) continue;
				const at = mediaOf(sample);
				if (last !== at) heard.push(at);
				last = at;
			}
			device.refresh();
			await clock.advance(Duration.millis(QUANTUM_MS));
		}
		return heard;
	};
	return { clock, device, publisher, join, hear };
}

const packets = (from: number, to: number) => Array.from({ length: (to - from) / PACKET }, (_, i) => from + i * PACKET);

test("the next turn plays whole after a silence, and never replays", async () => {
	const { publisher, join, hear } = listen();
	publisher.declare({ audio: { first: { start: 0 } } });
	const first = publisher.audio("first");
	join();
	const opening = await hear(600, { turn: first, from: 0 });
	first.finish();
	publisher.declare({ audio: { first: { start: 0, end: 600 } } });
	expect([...opening, ...(await hear(1_400))]).toEqual(packets(0, 600));

	// Its first frame lands a whole delay before the clock reaches its start.
	publisher.declare({ audio: { first: { start: 0, end: 600 }, second: { start: 2_000 } } });
	const second = publisher.audio("second");
	const next = await hear(600, { turn: second, from: 2_000 });
	second.finish();
	publisher.declare({ audio: { first: { start: 0, end: 600 }, second: { start: 2_000, end: 2_600 } } });
	expect([...next, ...(await hear(400))]).toEqual(packets(2_000, 2_600));

	// Evicting the older turn leaves only one that already played.
	publisher.declare({ audio: { second: { start: 2_000, end: 2_600 } } });
	expect(await hear(500)).toEqual([]);
});

test("a barge-in cuts speech queued far ahead, and the reply follows", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { first: { start: 0 } } });
	publisher.audio("first").write(0, 20_000);
	join();
	const heard = await hear(1_000);
	expect(heard.at(-1)).toBeGreaterThan(700);

	// The interrupted track stays open, its queued speech written.
	publisher.declare({ audio: { first: { start: 0, end: 1_200 }, second: { start: 1_600 } } });
	publisher.audio("second").write(1_600, 2_000);
	expect([...heard, ...(await hear(1_500))]).toEqual([...packets(0, 1_200), ...packets(1_600, 2_000)]);
});

test("a reset silences a reply queued far ahead, and the next one plays whole", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { voice: {} } });
	const voice = publisher.audio("voice");
	voice.write(0, 4_000);
	const player = join();
	expect((await hear(1_000)).at(-1)).toBeGreaterThan(700);

	player.reset();
	await hear(QUANTUM_MS);
	expect(player.audio.out.buffered.peek()).toEqual([]);
	// The publisher says nothing more for a while, so only the cancelled reply could sound.
	expect(await hear(1_000)).toEqual([]);

	voice.write(5_000, 5_600);
	expect(await hear(DELAY + 2 * PACKET)).toContain(5_000);
	await hear(1_000);

	// Twice in a row, the second while nothing came since the first.
	voice.write(6_000, 8_000);
	expect((await hear(500)).at(0)).toBe(6_000);
	player.reset();
	await hear(100);
	player.reset();
	expect(await hear(500)).toEqual([]);
	voice.write(9_000, 9_600);
	expect(await hear(1_000)).toEqual(packets(9_000, 9_600));
});

test("replies that should all play need no reset between them", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { voice: {} } });
	const voice = publisher.audio("voice");
	voice.write(0, 1_000);
	join();
	const heard = await hear(300);
	voice.write(1_000, 2_000);
	expect([...heard, ...(await hear(2_500))]).toEqual(packets(0, 2_000));
});

test("muting right after a reset and unmuting later replays nothing", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { voice: {} } });
	const voice = publisher.audio("voice");
	voice.write(0, 4_000);
	const player = join();
	await hear(1_000);
	player.reset();
	player.controls.audio.muted.set(true);
	expect(await hear(200)).toEqual([]);
	player.controls.audio.muted.set(false);
	expect(await hear(1_000)).toEqual([]);
	voice.write(5_000, 5_600);
	expect(await hear(1_000)).toEqual(packets(5_000, 5_600));
});

test.each([1, 2, 3, 5, 10, 40])("a reset %i quanta into a rendition switch drops both renditions", async (quanta) => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { low: {} } });
	const low = publisher.audio("low");
	const high = publisher.audio("high");
	low.write(0, 4_000);
	high.write(0, 4_000);
	const player = join();
	await hear(500);
	publisher.declare({ audio: { high: {} } });
	await hear(quanta * QUANTUM_MS);
	player.reset();
	expect(await hear(500)).toEqual([]);
	high.write(5_000, 5_600);
	expect(await hear(1_000)).toEqual(packets(5_000, 5_600));
});

test.each([
	[0, 100],
	[PACKET, 600],
])("a reset while the next rendition holds %i ms plays only its %i ms reply", async (held, length) => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { low: {} } });
	publisher.audio("low").write(0, 4_000);
	const high = publisher.audio("high");
	const player = join();
	await hear(500);
	publisher.declare({ audio: { high: {} } });
	high.write(0, held);
	// The replacement holds too little to take over with, so the old rendition is still heard.
	expect(await hear(100)).not.toEqual([]);
	player.reset();
	expect(await hear(500)).toEqual([]);
	high.write(5_000, 5_000 + length);
	high.finish();
	expect(await hear(1_000)).toEqual(packets(5_000, 5_000 + length));
});

test.each([false, true])("a reset plays the next turn whole, already published: %p", async (published) => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { first: { start: 0 } } });
	publisher.audio("first").write(0, 20_000);
	const player = join();
	await hear(1_000);
	if (!published) player.reset();
	// The interrupted track stays open, while the reply is written at once and finished.
	publisher.declare({ audio: { first: { start: 0, end: 1_200 }, second: { start: 1_600 } } });
	const second = publisher.audio("second");
	second.write(1_600, 2_000);
	second.finish();
	await hear(QUANTUM_MS);
	if (published) player.reset();
	expect(await hear(1_500)).toEqual(packets(1_600, 2_000));
});

test("a reset plays every finished turn after it, in order", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { first: { start: 0 } } });
	publisher.audio("first").write(0, 20_000);
	const player = join();
	await hear(1_000);
	const windows = {
		first: { start: 0, end: 1_200 },
		second: { start: 1_600, end: 2_000 },
		third: { start: 2_200, end: 2_600 },
	};
	publisher.declare({ audio: windows });
	for (const name of ["second", "third"] as const) {
		const turn = publisher.audio(name);
		turn.write(windows[name].start, windows[name].end);
		turn.finish();
	}
	await hear(QUANTUM_MS);
	player.reset();
	expect(await hear(2_000)).toEqual([...packets(1_600, 2_000), ...packets(2_200, 2_600)]);
});

test("a reset that cuts off a turn about to play moves on to the one after it", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { first: { start: 0 } } });
	publisher.audio("first").write(0, 20_000);
	const player = join();
	await hear(1_000);
	player.reset();
	const windows = {
		first: { start: 0, end: 1_200 },
		second: { start: 1_600, end: 2_000 },
		third: { start: 2_200, end: 2_600 },
	};
	publisher.declare({ audio: windows });
	const second = publisher.audio("second");
	// Received, yet too little to play.
	second.write(1_600, 1_640);
	expect(await hear(100)).toEqual([]);
	player.reset();
	second.finish();
	const third = publisher.audio("third");
	third.write(2_200, 2_600);
	third.finish();
	expect(await hear(1_500)).toEqual(packets(2_200, 2_600));
});

test("a reset passes over a finished turn that sent nothing", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { first: { start: 0 } } });
	publisher.audio("first").write(0, 20_000);
	const player = join();
	await hear(1_000);
	player.reset();
	publisher.declare({
		audio: { first: { start: 0, end: 1_200 }, empty: { start: 1_600, end: 2_000 }, reply: { start: 2_200 } },
	});
	publisher.audio("empty").finish();
	const reply = publisher.audio("reply");
	reply.write(2_200, 2_600);
	reply.finish();
	expect(await hear(1_500)).toEqual(packets(2_200, 2_600));
});

test("resuming returns to the turn on air, not a finished one scheduled after it", async () => {
	const { publisher, join, hear } = listen();
	publisher.declare({ audio: { now: { start: 0 } } });
	const now = publisher.audio("now");
	now.write(0, PACKET);
	const player = join();
	expect((await hear(1_000, { turn: now, from: PACKET })).length).toBeGreaterThan(30);
	const next = publisher.audio("next");
	next.write(5_000, 6_000);
	next.finish();
	publisher.declare({ audio: { now: { start: 0, end: 5_000 }, next: { start: 5_000 } } });
	player.controls.paused.set(true);
	await hear(500, { turn: now, from: 1_040 });
	player.controls.paused.set(false);
	const resumed = await hear(1_000, { turn: now, from: 1_560 });
	expect(resumed.length).toBeGreaterThan(20);
	expect(Math.max(...resumed)).toBeLessThan(5_000);
});

test("resuming after a reset returns to the turn on air, not a finished one scheduled after it", async () => {
	const { publisher, join, hear } = listen();
	publisher.declare({ audio: { first: { start: 0 } } });
	publisher.audio("first").write(0, 500);
	const player = join();
	await hear(400);
	player.reset();
	publisher.declare({
		audio: { first: { start: 0, end: 500 }, now: { start: 600, end: 5_000 }, next: { start: 5_000 } },
	});
	const now = publisher.audio("now");
	const next = publisher.audio("next");
	next.write(5_000, 6_000);
	next.finish();
	expect((await hear(1_000, { turn: now, from: 600 }))[0]).toBe(600);
	player.controls.paused.set(true);
	await hear(500, { turn: now, from: 1_640 });
	player.controls.paused.set(false);
	const resumed = await hear(1_000, { turn: now, from: 2_160 });
	expect(resumed.length).toBeGreaterThan(20);
	expect(Math.max(...resumed)).toBeLessThan(5_000);
});

test("resuming returns to the picture on air, not a finished one scheduled after it", async () => {
	const { clock, device, publisher, join } = listen({ muted: true });
	publisher.declare({ video: { now: { height: 1080, start: 0 } } });
	const now = publisher.video("now", 1, 1080);
	// A group at a time, as it comes.
	const live = async (from: number, to: number) => {
		const seen: number[] = [];
		for (let at = from; at < to; at += GOP) {
			now.write(at, at + GOP);
			seen.push(...(await watch(clock, device, GOP)).pictures.map(({ publisher }) => publisher));
		}
		return seen;
	};
	now.write(0, GOP);
	const player = join();
	expect(await live(GOP, 2 * GOP)).toContain(1);
	const next = publisher.video("next", 2, 720);
	next.write(5_000, 6_000);
	next.finish();
	publisher.declare({
		video: { now: { height: 1080, start: 0, end: 5_000 }, next: { height: 720, start: 5_000 } },
	});
	player.controls.paused.set(true);
	await live(2 * GOP, 3 * GOP);
	player.controls.paused.set(false);
	const resumed = await live(3 * GOP, 5 * GOP);
	expect(resumed.length).toBeGreaterThan(5);
	expect(resumed).not.toContain(2);
});

test("neither the silence after a reset nor the reply ending it is a stall", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { voice: {} } });
	const voice = publisher.audio("voice");
	voice.write(0, 4_000);
	const player = join();
	await hear(1_000);
	expect(player.audio.out.stalled.peek()).toBe(false);
	expect(player.out.state.peek().kind).toBe("playing");
	const changes: unknown[] = [];
	player.audio.out.stalled.subscribe((stalled) => changes.push({ stalled }));
	player.out.state.subscribe(({ kind }) => changes.push({ kind }));
	player.reset();
	await hear(1_000);
	// Muting and unmuting in the silence starts nothing up either.
	player.controls.audio.muted.set(true);
	await hear(100);
	player.controls.audio.muted.set(false);
	await hear(100);
	voice.write(5_000, 5_600);
	// Less than the reply, so it has not run dry.
	expect(await hear(400)).toContain(5_000);
	expect(changes).toEqual([]);
	expect(player.audio.out.stats.peek()?.stalls).toBe(0);
});

test("rebuilding the graph in the silence after a reset is not a stall", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { voice: {} } });
	publisher.audio("voice").write(0, 4_000);
	const player = join();
	await hear(1_000);
	player.reset();
	await hear(100);
	// Each ring is built for a buffered or an unbuffered player.
	player.controls.lookahead.set(Duration.ZERO);
	await hear(100);
	expect(player.audio.out.stalled.peek()).toBe(false);
	expect(player.audio.out.stats.peek()?.stalls).toBe(0);
});

test("history opened from the silence after a reset starts up", async () => {
	const { clock, publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { voice: {} } });
	publisher.audio("voice").write(0, 4_000);
	const player = join();
	await hear(1_000);
	player.reset();
	await hear(100);
	const stalls: boolean[] = [];
	player.audio.out.stalled.subscribe((stalled) => stalls.push(stalled));
	player.controls.mode.set("dvr");
	player.seek(Duration.millis(2_000));
	await clock.advance(Duration.millis(DECODE));
	const heard = await hear(1_000);
	expect(heard[0]).toBe(2_000);
	expect(stalls).toEqual([true, false]);
});

test("a reset before any audio played is still starting up", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { voice: {} } });
	const voice = publisher.audio("voice");
	// Short of the delay, so received without playing.
	voice.write(0, DELAY / 2);
	const player = join();
	expect(await hear(300)).toEqual([]);
	player.reset();
	await hear(300);
	expect(player.audio.out.stalled.peek()).toBe(true);
	expect(player.out.state.peek().kind).toBe("buffering");
	voice.write(5_000, 5_600);
	expect(await hear(400)).toContain(5_000);
	expect(player.out.state.peek().kind).toBe("playing");
	expect(player.audio.out.stats.peek()?.stalls).toBe(0);
});

test("a reset in history flushes what was decoded and reads on", async () => {
	const { publisher, join, hear } = listen({ mode: "dvr" });
	publisher.declare({ audio: { voice: { start: 0 } } }, 0);
	const voice = publisher.audio("voice");
	voice.write(0, 4_000);
	voice.finish();
	const player = join();
	const heard = await hear(1_000);
	player.reset();
	const after = await hear(5_000);
	// Only the ring is lost: the history already fetched still plays to its end.
	const resumed = after[0];
	expect(resumed).toBeGreaterThan(heard.at(-1) ?? 0);
	expect(resumed - (heard.at(-1) ?? 0)).toBeLessThan(500);
	expect(after).toEqual(packets(resumed, 4_000));
});

test("a barge-in at a point already heard cuts at once", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { first: { start: 0 } } });
	publisher.audio("first").write(0, 20_000);
	join();
	const heard = await hear(1_000);
	publisher.declare({ audio: { first: { start: 0, end: 500 } } });
	const after = await hear(1_000);
	expect(after.length).toBeLessThan(3);
	for (const at of after) expect(at).toBeLessThanOrEqual((heard.at(-1) ?? 0) + 2 * PACKET);
});

test("a coalesced catalog skips the turns that came and went", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { a1: { start: 0 } } });
	publisher.audio("a1").write(0, 5_000);
	join();
	const heard = await hear(1_000);
	const [a2, a3, a4] = ["a2", "a3", "a4"].map((name) => publisher.audio(name));
	a2.write(600, 900);
	a3.write(700, 900);
	a4.write(1_400, 1_800);
	publisher.declare({
		audio: {
			a1: { start: 0, end: 1_200 },
			a2: { start: 600, end: 700 },
			a3: { start: 700, end: 800 },
			a4: { start: 1_400 },
		},
	});
	expect([...heard, ...(await hear(1_500))]).toEqual([...packets(0, 1_200), ...packets(1_400, 1_800)]);
});

test("a track dropped without an end plays out what it sent", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { first: { start: 0 } } });
	const first = publisher.audio("first");
	first.write(0, 2_000);
	join();
	const heard = await hear(500);
	first.drop();
	expect([...heard, ...(await hear(2_000))]).toEqual(packets(0, 2_000));
});

test("a viewer joining before a scheduled splice hears the turn on air", async () => {
	const { publisher, join, hear } = listen({ lookahead: LOOKAHEAD });
	publisher.declare({ audio: { now: { end: 60_000 }, next: { start: 60_000 } } });
	publisher.audio("now").write(0, 2_000);
	publisher.audio("next");
	join();
	expect((await hear(1_000)).length).toBeGreaterThan(30);
});

test("a format-change splice shows every picture once", async () => {
	const { clock, device, publisher, join } = listen({ lookahead: LOOKAHEAD, muted: true });
	publisher.declare({ video: { old: { height: 1080 } } });
	publisher.video("old", 1, 1080).write(0, 1_600);
	join();
	const before = await watch(clock, device, 500);
	// Both sides overrun the splice.
	publisher.declare({ video: { old: { height: 1080, end: 1_200 }, new: { height: 720, start: 1_200 } } });
	publisher.video("new", 2, 720).write(1_000, 2_400);
	const after = await watch(clock, device, 1_700);
	// The picture on screen across the two is seen by both.
	const pictures = [...before.pictures.slice(0, -1), ...after.pictures];
	expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(0, pictures.length * FRAME));
	expect(pictures.length * FRAME).toBeGreaterThan(1_800);
	for (const { timestamp, publisher } of pictures) expect(publisher).toBe(timestamp < 1_200 ? 1 : 2);
});

test("seeking into a retained turn plays it to its end, then the next", async () => {
	const { clock, publisher, join, hear } = listen({ mode: "dvr" });
	const [a1, a2, a3] = ["a1", "a2", "a3"].map((name) => publisher.audio(name));
	publisher.declare(
		{ audio: { a1: { start: 0, end: 1_000 }, a2: { start: 1_000, end: 2_000 }, a3: { start: 2_000 } } },
		0,
	);
	a1.write(0, 1_400);
	a2.write(1_000, 2_400);
	a3.write(2_000, 6_000);
	for (const turn of [a1, a2, a3]) turn.finish();
	const player = join();
	await clock.advance(Duration.millis(DECODE));
	player.seek(Duration.millis(4_000));
	await clock.advance(Duration.millis(DECODE));
	expect((await hear(500))[0]).toBe(4_000);
	player.seek(Duration.millis(400));
	await clock.advance(Duration.millis(DECODE));
	expect(await hear(2_000)).toEqual(packets(400, 2_400));
});
