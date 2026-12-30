import { afterAll, expect, mock, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Origin, Track } from "@moq/net";
import { Signal } from "@moq/signals";
import { parseText, VTTCue } from "media-captions";
import { fixture } from "../../net/src/fixture.test-util.ts";
import { defined } from "./defined.test-util.ts";
// Loaded up front: the MSF catalog reader imports the CMAF parser on first use, which a Manual clock cannot wait out.
import "./msf.ts";
import { browser, DECODE, PACKET, QUANTUM_MS } from "./playback.test-util.ts";
import { Player } from "./player.ts";
import { FRAME, frames, GOP, NAME, type RecordOptions, record, watch } from "./recording.test-util.ts";
import * as captions from "./text/captions.ts";
import type * as Video from "./video/index.ts";

// Captions render through media-captions, which needs a real DOM: note what each frame shows instead.
const shown: { at: number; text: string[] }[] = [];
class Captions {
	#cues: VTTCue[] = [];
	changeTrack({ cues }: { cues: VTTCue[] }) {
		this.#cues = cues;
	}
	set currentTime(at: number) {
		const text = this.#cues.filter((cue) => at >= cue.startTime && at < cue.endTime).map((cue) => cue.text);
		shown.push({ at: Math.round(at * 1000), text });
	}
	destroy() {}
}
// A module mock outlives its file, so put the real module back for the next one.
const real = { ...captions };
afterAll(() => mock.module("./text/captions.ts", () => real));
mock.module("./text/captions.ts", () => ({ CaptionsRenderer: Captions, OVERLAY_CSS: "", VTTCue, parseText }));

// Just enough of an element to hold a caption overlay.
const element = (tag: string) => {
	if (tag === "style") throw new Error("inline styles violate style-src 'self'");
	return {
		style: {},
		ownerDocument: document,
		attachShadow: () => ({ appendChild: (node: HTMLElement) => node }),
		appendChild() {},
		remove() {},
	};
};

type Options = RecordOptions & {
	/** Play the timed MSF catalog the recording also publishes, instead of the hang one. */
	msf?: boolean;
	/** Leave the recording growing rather than finished. */
	growing?: boolean;
	/** Hold each picture in the codec until the next input or a flush, as one with frame reordering does. */
	reorder?: boolean;
	/** Play muted. */
	muted?: boolean;
	/** Start in live mode rather than DVR. */
	live?: boolean;
};

type Recording = ReturnType<typeof record>;

// Play a finished recording in DVR mode on a manual clock, with a fake speaker and canvas.
async function play(
	build: (recording: Recording) => void,
	run: (ctx: {
		clock: ReturnType<typeof fixture>["clock"];
		device: ReturnType<typeof browser>;
		player: InstanceType<typeof Player>;
		paused: Signal<boolean>;
		visible: Signal<Video.Visible>;
		mode: Signal<"live" | "dvr">;
	}) => Promise<void>,
	options: Options = {},
) {
	const { scope, clock } = fixture();
	clock.jump(Duration.secs(1));
	const device = scope.use(browser(undefined));
	Object.assign(globalThis.document, {
		createElement: element,
		defaultView: {
			CSSStyleSheet: class {
				replaceSync() {}
			},
		},
	});
	if (options.reorder) {
		const Codec = globalThis.VideoDecoder;
		globalThis.VideoDecoder = class extends Codec {
			#held?: EncodedVideoChunk;
			override decode(chunk: EncodedVideoChunk) {
				const held = this.#held;
				this.#held = chunk;
				if (held) super.decode(held);
			}
			override flush() {
				const held = this.#held;
				this.#held = undefined;
				if (held) super.decode(held);
				return super.flush();
			}
			override reset() {
				this.#held = undefined;
				super.reset();
			}
		};
	}
	// Decode with a codec that outputs pictures in presentation order.
	if (options.bframes) {
		const Codec = globalThis.VideoDecoder;
		globalThis.VideoDecoder = class extends Codec {
			#reorder: EncodedVideoChunk[] = [];
			override decode(chunk: EncodedVideoChunk) {
				// One picture of reorder delay: release the earliest once a second one is queued.
				this.#reorder.push(chunk);
				this.#reorder.sort((a, b) => a.timestamp - b.timestamp);
				if (this.#reorder.length > 1) super.decode(this.#reorder.shift() as EncodedVideoChunk);
			}
			override flush() {
				for (const chunk of this.#reorder.splice(0)) super.decode(chunk);
				return super.flush();
			}
			override reset() {
				this.#reorder = [];
				super.reset();
			}
		};
	}
	const origin = new Origin.Producer();
	scope.defer(() => origin.close());
	const recording = record(origin, options);
	scope.defer(() => recording.close());
	build(recording);
	if (!options.growing) recording.finish();
	const paused = new Signal(false);
	const visible = new Signal<Video.Visible>("always");
	const mode = new Signal<"live" | "dvr">(options.live ? "live" : "dvr");
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: options.msf ? "msf" : "hang",
		mode,
		paused,
		video: { canvas: device.canvas, visible, backend: "2d" },
		audio: { muted: !!options.muted },
		text: options.captions ? { target: "cc", container: document.createElement("div") } : undefined,
	});
	scope.defer(() => player.close());
	await run({ clock, device, player, paused, visible, mode });
}

test("seeking plays audio and video from the target at real time", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 5 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(0);
			await watch(clock, device, GOP / 4);

			// Forward, between two pictures in the middle of a group. Video decodes the group from its
			// keyframe but presents only the picture covering the target, where audio starts too.
			const target = 3 * GOP + PACKET * 13;
			player.seek(Duration.millis(target));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(target);
			let { pictures, audible } = await watch(clock, device, GOP + GOP / 4);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(target - PACKET, target + GOP + GOP / 4));
			// At real time: each picture shows when the playhead reaches it.
			for (const { at, timestamp } of pictures) expect(Math.abs(target + at - timestamp)).toBeLessThan(FRAME);
			expect(audible[0]).toBeLessThan(FRAME);
			expect(audible.length).toBeGreaterThan((GOP + GOP / 4 - FRAME) / QUANTUM_MS);

			// Back, to an exact group boundary, superseding the playhead that already ran ahead.
			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(GOP);
			({ pictures, audible } = await watch(clock, device, GOP / 2));
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(GOP, GOP + GOP / 2));
			expect(audible[0]).toBeLessThan(FRAME);
			expect(player.audio.out.stats.peek()?.skips).toBe(0);
		},
	);
});

test("seeking reads the catalog in effect at the target, then follows it across sessions", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 2 * GOP);
			recording.session(1, 2 * GOP);
			recording.write(2 * GOP, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			// Into the second session, whose tracks the opening catalog never named.
			player.seek(Duration.millis(3 * GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(3 * GOP);
			const { pictures } = await watch(clock, device, GOP / 2);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(3 * GOP, 3 * GOP + GOP / 2));
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([1]));

			// Back into the first session, though the catalog last applied names the second's tracks.
			// Playback crosses into the second session when it reaches the catalog that renamed them.
			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(GOP);
			const crossed = await watch(clock, device, 2 * GOP);
			expect(crossed.pictures.map(({ timestamp }) => timestamp)).toEqual(frames(GOP, 3 * GOP));
			for (const { timestamp, publisher } of crossed.pictures)
				expect(publisher).toBe(timestamp < 2 * GOP ? 0 : 1);
			expect(crossed.audible[0]).toBeLessThan(FRAME);
			expect(crossed.audible.at(-1)).toBeGreaterThan(2 * GOP - FRAME);
			expect(player.broadcast.out.catalog.peek()?.video?.renditions["1.hd"]).toBeDefined();
		},
	);
});

test("faster playback keeps its speed across sessions, whose tracks end before the recording does", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 6 * GOP);
			recording.session(1, 6 * GOP);
			recording.write(6 * GOP, 20 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.controls.speed.set(2);
			for (let at = 0; at < 8 * GOP; at += GOP) {
				await watch(clock, device, GOP);
				expect(player.sync.speed.peek()).toBe(2);
			}
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(15 * GOP);
		},
	);
});

test.each([0.5, 2])("an audio-only recording at %dx is over only once the playhead reaches its end", async (speed) => {
	await play(
		(recording) => {
			recording.session(0, 0, { video: false, audio: true });
			recording.write(0, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.controls.speed.set(speed);
			await watch(clock, device, (3 * GOP) / speed);
			expect(player.sync.speed.peek()).toBe(speed);
			expect(player.broadcast.out.status.peek()).toBe("live");
			await watch(clock, device, (2 * GOP) / speed);
			expect(player.broadcast.out.status.peek()).toBe("offline");
			expect(player.sync.speed.peek()).toBe(Math.min(speed, 1));

			// Nothing of that end outlasts it: normal speed plays on from a seek.
			player.controls.speed.set(1);
			player.seek(Duration.millis(GOP));
			expect((await watch(clock, device, GOP)).audible.length).toBeGreaterThan(GOP / 2 / QUANTUM_MS);
			expect(player.broadcast.out.status.peek()).toBe("live");
		},
	);
});

test("seeking into a gap or before the oldest group starts at the next group", async () => {
	await play(
		(recording) => {
			recording.session(0, GOP);
			recording.write(GOP, 2 * GOP);
			recording.pause(2 * GOP);
			recording.write(4 * GOP, 5 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(GOP);

			player.seek(Duration.millis(3 * GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(4 * GOP);
			let { pictures } = await watch(clock, device, GOP / 2);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(4 * GOP, 4 * GOP + GOP / 2));

			player.seek(Duration.millis(GOP / 2));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(GOP);
			({ pictures } = await watch(clock, device, GOP / 2));
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(GOP, GOP + GOP / 2));
		},
	);
});

test("a paused seek paints the target and holds it until playback resumes", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
		},
		async ({ clock, device, player, paused }) => {
			await clock.advance(Duration.millis(DECODE));
			paused.set(true);
			await clock.advance(Duration.ZERO);

			player.seek(Duration.millis(2 * GOP));
			await clock.advance(Duration.secs(10));
			expect(player.sync.now()?.asMillis()).toBe(2 * GOP);
			expect(device.refresh()?.timestamp).toBe(2 * GOP * 1000);
			const frames = player.video.out.stats.peek()?.frames;
			await clock.advance(Duration.secs(10));
			expect(player.sync.now()?.asMillis()).toBe(2 * GOP);
			expect(player.video.out.stats.peek()?.frames).toBe(frames);

			paused.set(false);
			await clock.advance(Duration.ZERO);
			const { pictures, audible } = await watch(clock, device, 12 * FRAME);
			expect(pictures[0]?.timestamp).toBe(2 * GOP);
			expect(pictures.at(-1)?.timestamp).toBe(2 * GOP + 11 * FRAME);
			expect(audible[0]).toBeLessThan(FRAME);
		},
	);
});

test("a seek supersedes one still resolving", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 2 * GOP);
			recording.session(1, 2 * GOP);
			recording.write(2 * GOP, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(3 * GOP));
			await clock.advance(Duration.ZERO);
			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(GOP);
			const { pictures } = await watch(clock, device, GOP / 2);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(GOP, GOP + GOP / 2));
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([0]));
		},
	);
});

test("history read faster than real time stays bounded", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 15 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(5 * GOP));
			await clock.advance(Duration.millis(DECODE));
			// The whole recording is there at once, yet each track holds only its read-ahead window past
			// the playhead, plus the group the window ends in.
			let lead = 0;
			for (let i = 0; i < 8; i++) {
				await watch(clock, device, GOP / 4);
				const now = defined(player.sync.now()).asMillis();
				for (const media of [player.video, player.audio]) {
					const end = media.out.buffered.peek().at(-1)?.end.asMillis() ?? now;
					lead = Math.max(lead, end - now);
				}
			}
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(6 * GOP + GOP / 2);
			expect(lead).toBeGreaterThan(0);
			expect(lead).toBeLessThanOrEqual(player.sync.out.maxDelay.peek().asMillis() + GOP);
		},
	);
});

test("a seek primes audio by its warmup, though its groups are shorter than video's", async () => {
	const WARMUP = 80;
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			using decode = spyOn(globalThis.AudioDecoder.prototype, "decode");
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 4);

			// Inside a packet and between two pictures, where every audio packet is its own group.
			const target = 2 * GOP + 3 * FRAME + PACKET / 2;
			decode.mockClear();
			player.seek(Duration.millis(target));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(target);
			const read = decode.mock.calls.map(([chunk]) => Number(chunk.timestamp) / 1000).filter((at) => at > GOP);
			// The codec converges on the warmup's packets, which play nothing.
			expect(read[0]).toBeLessThanOrEqual(target - WARMUP);
			expect(read[0]).toBeGreaterThan(target - WARMUP - PACKET);

			const { pictures, audible } = await watch(clock, device, GOP / 2);
			// The picture covering the target, then the rest.
			const first = Math.floor(target / FRAME) * FRAME;
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(first, target + GOP / 2));
			expect(audible[0]).toBeLessThan(FRAME);
			expect(audible.length).toBeGreaterThan((GOP / 2 - FRAME) / QUANTUM_MS);
			expect(player.audio.out.stats.peek()?.skips).toBe(0);
		},
		{ audioGroup: PACKET, warmup: WARMUP },
	);
});

test("a catalog naming no media gives way to the next one at once", async () => {
	await play(
		(recording) => {
			recording.blank(0);
			recording.session(0, GOP);
			recording.write(GOP, 3 * GOP);
		},
		async ({ clock, device, player }) => {
			// Nothing at the opening can start the clock, so the snapshot after it applies at once.
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(GOP);
			const { pictures } = await watch(clock, device, GOP / 2);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(GOP, GOP + GOP / 2));
		},
	);
});

test("a catalog naming no media at all reads offline", async () => {
	await play(
		(recording) => recording.blank(0),
		async ({ clock, player }) => {
			await clock.advance(Duration.secs(1));
			expect(player.broadcast.out.status.peek()).toBe("offline");
		},
	);
});

test("a stable rendition ID follows the track each session points it at", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 2 * GOP);
			recording.session(1, 2 * GOP);
			recording.write(2 * GOP, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(3 * GOP));
			await clock.advance(Duration.millis(DECODE));
			const { pictures } = await watch(clock, device, GOP / 2);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(3 * GOP, 3 * GOP + GOP / 2));
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([1]));

			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			const crossed = await watch(clock, device, 2 * GOP);
			expect(crossed.pictures.map(({ timestamp }) => timestamp)).toEqual(frames(GOP, 3 * GOP));
			for (const { timestamp, publisher } of crossed.pictures)
				expect(publisher).toBe(timestamp < 2 * GOP ? 0 : 1);
			expect(crossed.audible.at(-1)).toBeGreaterThan(2 * GOP - FRAME);
			expect(player.audio.out.stats.peek()?.skips).toBe(0);
		},
		{ stable: true },
	);
});

test("captions follow seeks and sessions on the playhead", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 2 * GOP);
			recording.session(1, 2 * GOP);
			recording.write(2 * GOP, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			// The caption showing at each frame from `from` on: the session's, for the second it plays.
			const check = (from: number) => {
				const frames = shown.filter(({ at }) => at >= from);
				expect(frames.length).toBeGreaterThan(0);
				const blank = frames.filter(({ text }) => text.length === 0);
				expect(blank.length).toBeLessThan(3);
				for (const { at, text } of frames) {
					if (text.length === 0) continue;
					expect(text).toEqual([`${at < 2 * GOP ? 0 : 1}:${Math.floor(at / GOP)}`]);
				}
			};
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 4);
			check(0);

			shown.length = 0;
			player.seek(Duration.millis(3 * GOP + GOP / 2));
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 2);
			check(3 * GOP + GOP / 2);

			// Back within the session, to captions its track already passed.
			shown.length = 0;
			player.seek(Duration.millis(2 * GOP + GOP / 2));
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 4);
			check(2 * GOP + GOP / 2);

			// Back across the session boundary, where the caption track changes too.
			shown.length = 0;
			player.seek(Duration.millis(GOP + GOP / 2));
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, 2 * GOP);
			check(GOP + GOP / 2);
			expect(shown.at(-1)?.text).toEqual(["1:3"]);
		},
		{ stable: true, captions: true },
	);
});

test("captions show only inside their rendition's presentation window", async () => {
	const window = { start: GOP + GOP / 2, end: 2 * GOP + GOP / 2 };
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
		},
		async ({ clock, device }) => {
			shown.length = 0;
			await watch(clock, device, 3 * GOP + GOP / 2);
			const texts = (from: number, to: number) =>
				new Set(shown.filter(({ at }) => at >= from && at < to).flatMap(({ text }) => text));
			expect(texts(-GOP, window.start)).toEqual(new Set());
			// The caption already up when the window opens shows from there.
			expect(texts(window.start, 2 * GOP)).toEqual(new Set(["0:1"]));
			expect(texts(2 * GOP, window.end)).toEqual(new Set(["0:2"]));
			expect(texts(window.end, 4 * GOP)).toEqual(new Set());
		},
		{ stable: true, captions: window },
	);
});

test("the catalog read stays a window ahead of the playhead, even paused", async () => {
	using subscribe = spyOn(Track.Consumer.prototype, "subscribe");
	// How far the newest catalog subscription asks, in ms.
	const asked = () => {
		const catalogs = subscribe.mock.results.flatMap((result, i) =>
			(subscribe.mock.contexts[i] as Track.Consumer | undefined)?.name === Catalog.TRACK &&
			result.type === "return"
				? [result.value]
				: [],
		);
		return catalogs.at(-1)?.subscription.peek()?.ranges?.[0]?.end;
	};
	await play(
		(recording) => {
			// A session a second, each renaming the tracks.
			for (let tag = 0; tag < 12; tag++) {
				recording.session(tag, tag * GOP);
				recording.write(tag * GOP, (tag + 1) * GOP);
			}
		},
		async ({ clock, device, player, paused }) => {
			await clock.advance(Duration.millis(DECODE));
			// Paused well past the window, though within the recording's max age.
			paused.set(true);
			await clock.advance(Duration.secs(5));
			const bound = (at: number) => BigInt(at + 2 * player.sync.out.maxDelay.peek().asMillis());
			let end = defined(asked());
			expect(end).toBeLessThanOrEqual(bound(0));

			player.seek(Duration.millis(5 * GOP));
			await clock.advance(Duration.secs(5));
			end = defined(asked());
			expect(end).toBeLessThanOrEqual(bound(5 * GOP));

			paused.set(false);
			await clock.advance(Duration.ZERO);
			const { pictures } = await watch(clock, device, 2 * GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(5 * GOP, 7 * GOP));
			for (const { timestamp, publisher } of pictures) expect(publisher).toBe(Math.floor(timestamp / GOP));
			expect(defined(asked())).toBeLessThanOrEqual(bound(7 * GOP));
		},
	);
});

// The last picture before a pause covers the time up to it, though it starts before the target.
for (const { kinds, pause, reorder } of [
	{ kinds: { video: true, audio: true }, pause: true },
	{ kinds: { video: true, audio: false }, pause: true },
	{ kinds: { video: true, audio: false }, pause: false },
	{ kinds: { video: true, audio: false }, pause: true, reorder: true },
]) {
	test(`a seek past a group's last picture shows it, then plays on after the pause (audio: ${kinds.audio}, declared: ${pause}, reorder: ${!!reorder})`, async () => {
		await play(
			(recording) => {
				recording.session(0, 0, kinds);
				recording.write(0, 2 * GOP);
				if (pause) recording.pause(2 * GOP);
				recording.write(4 * GOP, 5 * GOP);
			},
			async ({ clock, device, player, paused }) => {
				await clock.advance(Duration.millis(DECODE));
				const target = 2 * GOP - 10;
				player.seek(Duration.millis(target));
				await clock.advance(Duration.millis(DECODE));
				expect(player.sync.now()?.asMillis()).toBe(target);
				// The picture covering the target, then, once playback crosses the pause, the media after it.
				const { pictures } = await watch(clock, device, 2 * GOP + GOP / 2);
				expect(pictures[0]?.timestamp).toBe(2 * GOP - FRAME);
				const after = frames(4 * GOP, 4 * GOP + 12 * FRAME);
				expect(pictures.slice(1, 1 + after.length).map(({ timestamp }) => timestamp)).toEqual(after);

				// Paused, the seek paints that picture and holds it.
				paused.set(true);
				await clock.advance(Duration.ZERO);
				player.seek(Duration.millis(target));
				await clock.advance(Duration.secs(2));
				expect(player.sync.now()?.asMillis()).toBe(target);
				expect(device.refresh()?.timestamp).toBe((2 * GOP - FRAME) * 1000);
			},
			{ reorder },
		);
	});
}

for (const muted of [false, true]) {
	test(`a seek into the gap between sessions plays the next session (muted: ${muted})`, async () => {
		await play(
			(recording) => {
				recording.session(0, 0);
				recording.write(0, 2 * GOP);
				recording.session(1, 3 * GOP);
				recording.write(3 * GOP, 4 * GOP);
			},
			async ({ clock, device, player }) => {
				await clock.advance(Duration.millis(DECODE));
				player.seek(Duration.millis(2 * GOP + GOP / 2));
				await clock.advance(Duration.millis(DECODE));
				const { pictures: shown, audible } = await watch(clock, device, GOP);
				// The picture from before the seek holds until the next session replaces it.
				const pictures = shown.filter(({ timestamp }) => timestamp >= 2 * GOP + GOP / 2);
				expect(pictures.map(({ timestamp }) => timestamp).slice(0, 12)).toEqual(
					frames(3 * GOP, 3 * GOP + 12 * FRAME),
				);
				expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([1]));
				if (muted) expect(audible).toEqual([]);
				else expect(audible.length).toBeGreaterThan(0);
			},
			{ muted },
		);
	});
}

test("a catalog whose only rendition is disabled gives way to the one enabling it", async () => {
	const kinds = { video: true, audio: false };
	await play(
		(recording) => {
			recording.session(0, 0, kinds);
			recording.write(0, 2 * GOP);
			recording.disable(2 * GOP);
			recording.session(1, 5 * GOP, kinds);
			recording.write(5 * GOP, 7 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(3 * GOP));
			await clock.advance(Duration.millis(DECODE));
			const { pictures } = await watch(clock, device, GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(5 * GOP, 6 * GOP));
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([1]));
		},
	);
});

test("a seek back before a disable plays the interval its cached rendition still covers", async () => {
	const kinds = { video: true, audio: false };
	await play(
		(recording) => {
			recording.session(0, 0, kinds);
			recording.write(0, 2 * GOP);
			recording.disable(2 * GOP);
			recording.session(1, 5 * GOP, kinds);
			recording.write(5 * GOP, 7 * GOP);
		},
		async ({ clock, device, player }) => {
			// Play across the disable, so the rendition's support is cached when the seek selects it again.
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, 3 * GOP);
			const target = 2 * GOP - 10 * FRAME;
			player.seek(Duration.millis(target));
			await clock.advance(Duration.millis(DECODE));
			const { pictures } = await watch(clock, device, GOP / 2);
			const before = frames(target, 2 * GOP);
			expect(pictures.slice(0, before.length).map(({ timestamp }) => timestamp)).toEqual(before);
			expect(pictures.slice(0, before.length).every(({ publisher }) => publisher === 0)).toBe(true);
		},
	);
});

test("a seek made while a video-only recording is hidden keeps its session", async () => {
	const kinds = { video: true, audio: false };
	await play(
		(recording) => {
			recording.session(0, 0, kinds);
			recording.write(0, 4 * GOP);
			recording.session(1, 4 * GOP, kinds);
			recording.write(4 * GOP, 8 * GOP);
		},
		async ({ clock, device, player, visible }) => {
			await clock.advance(Duration.millis(DECODE));
			visible.set("never");
			await clock.advance(Duration.ZERO);
			player.seek(Duration.millis(GOP));
			// Nothing plays while hidden, so nothing moves the catalog on either.
			await clock.advance(Duration.secs(2));
			visible.set("always");
			await clock.advance(Duration.millis(DECODE));
			const { pictures } = await watch(clock, device, GOP);
			expect(pictures.slice(0, GOP / FRAME).map(({ timestamp }) => timestamp)).toEqual(frames(GOP, 2 * GOP));
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([0]));
		},
	);
});

test("video shown again after a switch to DVR made while hidden joins the playhead", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 5 * GOP);
		},
		async ({ clock, device, player, visible, mode }) => {
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 4);
			visible.set("never");
			await clock.advance(Duration.ZERO);
			mode.set("dvr");
			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			const { audible } = await watch(clock, device, GOP + GOP / 4);
			expect(audible.length).toBeGreaterThan(0);
			const now = defined(player.sync.now()).asMillis();
			expect(now).toBeGreaterThan(2 * GOP);

			visible.set("always");
			await clock.advance(Duration.ZERO);
			const { pictures } = await watch(clock, device, GOP / 2);
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(now);
			expect(pictures.filter(({ timestamp }) => timestamp >= GOP && timestamp < now - FRAME)).toEqual([]);
			expect(pictures.at(-1)?.timestamp).toBeGreaterThan(now + GOP / 4);
		},
		{ live: true, growing: true },
	);
});

test("a muted seek between two pictures shows the one covering the target", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 3 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			const target = GOP + PACKET * 13;
			player.seek(Duration.millis(target));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(target);
			const { pictures } = await watch(clock, device, GOP / 4);
			expect(pictures.map(({ timestamp }) => timestamp).slice(0, 3)).toEqual([
				target - PACKET,
				target + PACKET,
				target + PACKET + FRAME,
			]);
		},
		{ muted: true },
	);
});

for (const warmup of [undefined, 80]) {
	test(`a paused seek into the gap between sessions paints the next session (warmup: ${warmup})`, async () => {
		await play(
			(recording) => {
				recording.session(0, 0);
				recording.write(0, 2 * GOP);
				recording.session(1, 3 * GOP);
				recording.write(3 * GOP, 4 * GOP);
			},
			async ({ clock, device, player, paused }) => {
				await clock.advance(Duration.millis(DECODE));
				paused.set(true);
				await clock.advance(Duration.ZERO);
				player.seek(Duration.millis(2 * GOP + FRAME));
				await clock.advance(Duration.secs(2));
				expect(device.refresh()?.timestamp).toBe(3 * GOP * 1000);
				expect(player.sync.now()?.asMillis()).toBe(3 * GOP);
			},
			{ warmup },
		);
	});
}

test("a seek into an audio-only session clears the picture", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 2 * GOP);
			recording.session(1, 2 * GOP, { video: false, audio: true });
			recording.write(2 * GOP, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 4);
			expect(device.refresh()).toBeDefined();
			player.seek(Duration.millis(2 * GOP + GOP / 2));
			await clock.advance(Duration.millis(DECODE));
			const { pictures, audible } = await watch(clock, device, GOP / 2);
			expect(pictures).toEqual([]);
			expect(device.refresh()).toBeUndefined();
			expect(audible[0]).toBeLessThan(FRAME);
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(3 * GOP - FRAME);
		},
	);
});

test("video shown again after a seek made while hidden joins the playhead", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 5 * GOP);
		},
		async ({ clock, device, player, visible }) => {
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 4);
			visible.set("never");
			await clock.advance(Duration.ZERO);
			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			const { audible } = await watch(clock, device, GOP + GOP / 4);
			expect(audible.length).toBeGreaterThan(0);
			const now = defined(player.sync.now()).asMillis();
			expect(now).toBeGreaterThan(2 * GOP);

			visible.set("always");
			await clock.advance(Duration.ZERO);
			const { pictures } = await watch(clock, device, GOP / 2);
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(now);
			// Nothing from the seek's target replays: video picks up where audio got to.
			expect(pictures.filter(({ timestamp }) => timestamp >= GOP && timestamp < now - FRAME)).toEqual([]);
			expect(pictures.at(-1)?.timestamp).toBeGreaterThan(now + GOP / 4);
			expect(player.audio.out.stats.peek()?.skips).toBe(0);
		},
	);
});

test("a timed MSF catalog follows the timeline too", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 2 * GOP);
			recording.session(1, 2 * GOP);
			recording.write(2 * GOP, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			const { pictures } = await watch(clock, device, 2 * GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(GOP, 3 * GOP));
			for (const { timestamp, publisher } of pictures) expect(publisher).toBe(timestamp < 2 * GOP ? 0 : 1);
		},
		{ msf: true },
	);
});

// The codec outputs pictures in presentation order, which decides the one showing at the target:
// a picture landing exactly on it shows rather than the one before, even when fed before that one.
for (const { bframes, offset, shows } of [
	{ bframes: false, offset: FRAME, shows: FRAME },
	{ bframes: true, offset: FRAME, shows: FRAME },
	{ bframes: true, offset: FRAME + FRAME / 2, shows: FRAME },
	{ bframes: true, offset: 2 * FRAME, shows: 2 * FRAME },
]) {
	test(`a paused seek shows the picture covering the target in presentation order (bframes: ${bframes}, offset: ${offset})`, async () => {
		await play(
			(recording) => {
				recording.session(0, 0);
				recording.write(0, 3 * GOP);
			},
			async ({ clock, device, player, paused }) => {
				await clock.advance(Duration.millis(DECODE));
				paused.set(true);
				await clock.advance(Duration.ZERO);

				const target = GOP + offset;
				player.seek(Duration.millis(target));
				await clock.advance(Duration.secs(2));
				expect(player.sync.now()?.asMillis()).toBe(target);
				expect(device.refresh()?.timestamp).toBe((GOP + shows) * 1000);

				paused.set(false);
				await clock.advance(Duration.ZERO);
				const { pictures } = await watch(clock, device, GOP / 4);
				const after = frames(GOP + shows, GOP + shows + 4 * FRAME);
				expect(pictures.slice(0, after.length).map(({ timestamp }) => timestamp)).toEqual(after);
			},
			{ bframes },
		);
	});
}

test("DVR priming exits refill drain without flushing once async decode outputs a picture", async () => {
	// Model a real browser VideoDecoder with async output + decodeQueueSize + dequeue events:
	// the initial DVR window empties into #queue before the first async output clears refill.priming.
	let flushes = 0;
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
		},
		async ({ clock, device, player }) => {
			const Base = globalThis.VideoDecoder;
			const target = new EventTarget();
			globalThis.VideoDecoder = class extends Base {
				#queued = 0;
				override get decodeQueueSize() {
					return this.#queued;
				}
				constructor(init: VideoDecoderInit) {
					super({
						...init,
						output: (frame) => {
							this.#queued = Math.max(0, this.#queued - 1);
							target.dispatchEvent(new Event("dequeue"));
							return init.output(frame);
						},
					});
				}
				override addEventListener(type: string, listener: EventListenerOrEventListenerObject | null) {
					target.addEventListener(type, listener);
				}
				override removeEventListener(type: string, listener: EventListenerOrEventListenerObject | null) {
					target.removeEventListener(type, listener);
				}
				override decode(chunk: EncodedVideoChunk) {
					this.#queued++;
					super.decode(chunk);
				}
				override reset() {
					this.#queued = 0;
					super.reset();
				}
				override flush() {
					flushes++;
					return super.flush();
				}
			};
			try {
				await clock.advance(Duration.millis(DECODE));
				flushes = 0;
				player.seek(Duration.millis(GOP));
				await clock.advance(Duration.millis(DECODE));
				const { pictures } = await watch(clock, device, GOP + GOP / 2);
				expect(pictures.at(-1)?.timestamp).toBeGreaterThanOrEqual(2 * GOP);
				// Once async decode emitted the first picture and cleared refill.priming, refill.next
				// exited #waitForDrain immediately without waiting for #queue to empty or calling flush().
				expect(flushes).toBe(0);
			} finally {
				globalThis.VideoDecoder = Base;
			}
		},
		{ muted: true },
	);
});

test("seeking requires DVR mode", () => {
	const player = new Player({ origin: undefined, name: NAME });
	try {
		expect(() => player.seek(Duration.secs(1))).toThrow();
	} finally {
		player.close();
	}
});
