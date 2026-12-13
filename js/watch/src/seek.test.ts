import { expect, mock, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Legacy, MAX_AGE } from "@moq/hang/container";
import { Snapshot } from "@moq/json";
import * as Msf from "@moq/msf";
import { Identity, Origin, Path, Time, Track } from "@moq/net";
import { Signal } from "@moq/signals";
import type { VTTCue } from "media-captions";
import { manual } from "../../net/src/mock.ts";
import { defined } from "./defined.test-util.ts";
import { browser, DECODE, PACKET, QUANTUM_MS, RATE } from "./playback.test-util.ts";
import { SpanCue, toVTTCues } from "./text/layout.ts";
import * as Vtt from "./text/vtt.ts";

// Skip only the Vite URL loader. The node runs the actual processor.
mock.module("./audio/render-worklet.ts?worklet", () => ({ default: async () => "blob:render" }));

// Captions render through media-captions, which needs a real DOM: note what each frame shows instead.
const shown: { at: number; text: string[] }[] = [];
// The text a cue draws: a decoded cue carries it as spans.
const drawn = (cue: VTTCue) => (cue instanceof SpanCue ? cue.spans.map((span) => span.text).join("") : cue.text);
class Captions {
	#cues: VTTCue[] = [];
	changeTrack({ cues }: { cues: VTTCue[] }) {
		this.#cues = cues;
	}
	set currentTime(at: number) {
		const text = this.#cues.filter((cue) => at >= cue.startTime && at < cue.endTime).map(drawn);
		shown.push({ at: Math.round(at * 1000), text });
	}
	destroy() {}
}
mock.module("./text/captions.ts", () => ({ Overlay: Captions, OVERLAY_CSS: "", toVTTCues, Vtt }));

// Just enough of an element to hold a caption overlay.
const element = () => ({ style: {}, appendChild() {}, remove() {} });
const { Player } = await import("./player.ts");

const FRAME = 40;
const GOP = 1000;
const NAME = Path.from("recording.hang");
const HEIGHT = 1080;

type Options = {
	/** Name renditions by a stable ID that each session points at its own track. */
	stable?: boolean;
	/** How long an audio group runs, in ms: a second unless set. */
	audioGroup?: number;
	/** The audio rendition's catalog warmup, in ms. */
	warmup?: number;
	/** Publish a utf8 caption per second, reading `<session>:<second>`. */
	captions?: boolean;
	/** Play the timed MSF catalog the recording also publishes, instead of the hang one. */
	msf?: boolean;
	/** Leave the recording growing rather than finished. */
	growing?: boolean;
	/** Hold each picture in the codec until the next input or a flush, as one with frame reordering does. */
	reorder?: boolean;
	/** Code every other picture after a keyframe as a B-frame, fed after the one following it, and decode
	 * with a codec that outputs pictures in presentation order. */
	bframes?: boolean;
	/** Play muted. */
	muted?: boolean;
	/** Start in live mode rather than DVR. */
	live?: boolean;
};

// A recording whose catalog is timed like its media, with a video group per second. Each ingest
// session names its own tracks, and its catalog snapshot takes effect at its first media.
function record(origin: Origin.Producer, options: Options) {
	const route = origin.route(NAME, { identity: { id: Identity.parse("recording"), epoch: 0n } });
	const { broadcast } = route;
	const timed = { timescale: Time.Timescale.MILLI, maxAge: MAX_AGE };
	const catalog = new Snapshot.Producer<Catalog.Root>({
		track: defined(broadcast.createTrack(Catalog.TRACK, timed)),
		deltas: false,
	});
	const msf = defined(broadcast.createTrack("catalog", timed));
	const media = (name: string) =>
		defined(broadcast.createTrack(name, { timescale: Time.Timescale.MICRO, maxAge: MAX_AGE }));
	type Session = { tag: number; audio?: Legacy.Producer; video?: Legacy.Producer; text?: Legacy.Producer };
	const sessions: Session[] = [];
	const tracks = () => sessions.flatMap(({ audio, video, text }) => [audio, video, text].filter((track) => !!track));
	// A rendition's catalog ID, and the track it names when the ID is stable.
	const name = (tag: number, kind: string) =>
		options.stable ? { id: kind, track: { track: `${tag}.${kind}` } } : { id: `${tag}.${kind}`, track: {} };
	const audioGroup = options.audioGroup ?? GOP;

	// Publish both catalogs for a session's media at `at` ms, its video disabled unless `enabled`.
	const publish = (tag: number, at: number, kinds: { video: boolean; audio: boolean }, enabled = true) => {
		const [hd, mic, cc] = [name(tag, "hd"), name(tag, "mic"), name(tag, "cc")];
		catalog.update(
			{
				video: kinds.video
					? {
							renditions: {
								[hd.id]: Catalog.VideoConfigSchema.parse({
									...hd.track,
									codec: "avc1.640028",
									container: { kind: "legacy" },
									codedHeight: HEIGHT,
									codedWidth: (HEIGHT * 16) / 9,
									framerate: 1000 / FRAME,
									enabled: enabled ? undefined : false,
								}),
							},
						}
					: undefined,
				audio: kinds.audio
					? {
							renditions: {
								[mic.id]: Catalog.AudioConfigSchema.parse({
									...mic.track,
									codec: "opus",
									container: { kind: "legacy" },
									sampleRate: RATE,
									numberOfChannels: 1,
									warmup: options.warmup,
								}),
							},
						}
					: undefined,
				text: options.captions
					? {
							renditions: {
								[cc.id]: Catalog.TextConfigSchema.parse({
									...cc.track,
									format: "utf8",
									container: { kind: "legacy" },
								}),
							},
						}
					: undefined,
			},
			Time.Timestamp.fromMillis(at),
		);
		const declared: Msf.Track[] = [];
		if (kinds.video)
			declared.push({
				name: `${tag}.hd`,
				packaging: "legacy",
				role: "video",
				codec: "avc1.640028",
				width: (HEIGHT * 16) / 9,
				height: HEIGHT,
			});
		if (kinds.audio)
			declared.push({
				name: `${tag}.mic`,
				packaging: "legacy",
				role: "audio",
				codec: "opus",
				samplerate: RATE,
				channelConfig: "1",
			});
		msf.appendGroup({
			payload: Msf.encode({ tracks: declared }),
			timestamp: Time.Timestamp.fromMillis(at),
		}).finish();
	};

	return {
		/** Start an ingest session at `at` ms with the media `kinds` it carries, finishing the previous one. */
		session(tag: number, at: number, kinds = { video: true, audio: true }) {
			const last = sessions.at(-1);
			last?.audio?.finish();
			last?.video?.finish();
			last?.text?.finish();
			sessions.push({
				tag,
				audio: kinds.audio ? new Legacy.Producer(media(`${tag}.mic`), new Legacy.Format("audio")) : undefined,
				video: kinds.video ? new Legacy.Producer(media(`${tag}.hd`), new Legacy.Format("video")) : undefined,
				text: options.captions ? new Legacy.Producer(media(`${tag}.cc`), new Legacy.Format("data")) : undefined,
			});
			publish(tag, at, kinds);
		},
		/** Leave the current session's video in the catalog, disabled, from `at` ms. */
		disable(at: number) {
			const { tag, audio, video } = defined(sessions.at(-1));
			publish(tag, at, { video: !!video, audio: !!audio }, false);
		},
		/** Publish a catalog naming no media at `at` ms. */
		blank(at: number) {
			catalog.update({}, Time.Timestamp.fromMillis(at));
			msf.appendGroup({ payload: Msf.encode({ tracks: [] }), timestamp: Time.Timestamp.fromMillis(at) }).finish();
		},
		/** Write audio packets, pictures, and captions from `from` to `to` ms on the current session. */
		write(from: number, to: number) {
			const { tag, audio, video, text } = defined(sessions.at(-1));
			for (let pts = from; pts < to; pts += PACKET) {
				audio?.encode(new Uint8Array([0xf8]), Duration.millis(pts), pts % audioGroup === 0); // 20 ms Opus TOC
				if (pts % GOP === 0)
					text?.encode(new TextEncoder().encode(`${tag}:${pts / GOP}`), Duration.millis(pts), true);
				if (pts % FRAME !== 0) continue;
				const key = pts % GOP === 0;
				const picture = (at: number) =>
					video?.encode(new Uint8Array([HEIGHT / 10, tag, Number(key)]), Duration.millis(at), key);
				// The B-frame at an odd picture follows the next one in decode order.
				if (!options.bframes || key) picture(pts);
				else if (((pts % GOP) / FRAME) % 2 === 0) {
					picture(pts);
					picture(pts - FRAME);
				}
			}
		},
		/** Declare a pause in the current session at `at` ms. */
		pause(at: number) {
			const { audio, video, text } = defined(sessions.at(-1));
			audio?.discontinuity(Duration.millis(at));
			video?.discontinuity(Duration.millis(at));
			text?.discontinuity(Duration.millis(at));
		},
		finish() {
			for (const track of tracks()) track.finish();
			catalog.finish();
			msf.finish();
		},
		close() {
			route.close();
			for (const track of tracks()) track.close();
			catalog.close();
			msf.close();
		},
	};
}

type Recording = ReturnType<typeof record>;

// Play a finished recording in DVR mode on a manual clock, with a fake speaker and canvas.
async function play(
	build: (recording: Recording) => void,
	run: (ctx: {
		clock: ReturnType<typeof manual>;
		device: ReturnType<typeof browser>;
		player: InstanceType<typeof Player>;
		paused: Signal<boolean>;
		visible: Signal<"always" | "never">;
		mode: Signal<"live" | "dvr">;
	}) => Promise<void>,
	options: Options = {},
) {
	using clock = manual();
	clock.jump(Duration.secs(1));
	using device = browser(undefined);
	Object.assign(globalThis.document, { createElement: element });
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
	const recording = record(origin, options);
	build(recording);
	if (!options.growing) recording.finish();
	const paused = new Signal(false);
	const visible = new Signal<"always" | "never">("always");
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
	try {
		await run({ clock, device, player, paused, visible, mode });
	} finally {
		player.close();
		recording.close();
		origin.close();
		await clock.advance(Duration.ZERO);
	}
}

// Advance `duration` ms a quantum at a time, collecting each painted picture and audible quantum.
async function watch(clock: ReturnType<typeof manual>, device: ReturnType<typeof browser>, duration: number) {
	const pictures: { at: number; timestamp: number; publisher: number }[] = [];
	const audible: number[] = [];
	for (let i = 0; i * QUANTUM_MS < duration; i++) {
		const at = i * QUANTUM_MS;
		if (device.quantum()?.some((sample) => sample !== 0)) audible.push(at);
		const picture = device.refresh();
		if (picture && pictures.at(-1)?.timestamp !== picture.timestamp / 1000)
			pictures.push({ at, timestamp: picture.timestamp / 1000, publisher: picture.publisher });
		await clock.advance(Duration.millis(QUANTUM_MS));
	}
	return { pictures, audible };
}

// Every picture from `from` to `to` ms, each shown once, in order.
const frames = (from: number, to: number) =>
	Array.from({ length: Math.ceil((to - from) / FRAME) }, (_, i) => from + i * FRAME);

test("seeking plays audio and video from the target at real time", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(0);
			await watch(clock, device, GOP);

			// Forward, between two pictures in the middle of a group. Video decodes the group from its
			// keyframe but presents only the picture covering the target, where audio starts too.
			const target = 5 * GOP + PACKET * 25;
			player.seek(Duration.millis(target));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(target);
			let { pictures, audible } = await watch(clock, device, 2 * GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(target - PACKET, target + 2 * GOP));
			// At real time: each picture shows when the playhead reaches it.
			for (const { at, timestamp } of pictures) expect(Math.abs(target + at - timestamp)).toBeLessThan(FRAME);
			expect(audible[0]).toBeLessThan(FRAME);
			expect(audible.length).toBeGreaterThan((2 * GOP - FRAME) / QUANTUM_MS);

			// Back, to an exact group boundary, superseding the playhead that already ran ahead.
			player.seek(Duration.millis(2 * GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(2 * GOP);
			({ pictures, audible } = await watch(clock, device, GOP));
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(2 * GOP, 3 * GOP));
			expect(audible[0]).toBeLessThan(FRAME);
			expect(player.audio.out.stats.peek()?.skips).toBe(0);
		},
	);
});

test("seeking reads the catalog in effect at the target, then follows it across sessions", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
			recording.session(1, 4 * GOP);
			recording.write(4 * GOP, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			// Into the second session, whose tracks the opening catalog never named.
			player.seek(Duration.millis(5 * GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(5 * GOP);
			const { pictures } = await watch(clock, device, GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(5 * GOP, 6 * GOP));
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([1]));

			// Back into the first session, though the catalog last applied names the second's tracks.
			// Playback crosses into the second session when it reaches the catalog that renamed them.
			player.seek(Duration.millis(2 * GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(2 * GOP);
			const crossed = await watch(clock, device, 4 * GOP);
			expect(crossed.pictures.map(({ timestamp }) => timestamp)).toEqual(frames(2 * GOP, 6 * GOP));
			for (const { timestamp, publisher } of crossed.pictures)
				expect(publisher).toBe(timestamp < 4 * GOP ? 0 : 1);
			expect(crossed.audible[0]).toBeLessThan(FRAME);
			expect(crossed.audible.at(-1)).toBeGreaterThan(4 * GOP - FRAME);
			expect(player.broadcast.out.catalog.peek()?.video?.renditions["1.hd"]).toBeDefined();
		},
	);
});

test("seeking into a gap or before the oldest group starts at the next group", async () => {
	await play(
		(recording) => {
			recording.session(0, 2 * GOP);
			recording.write(2 * GOP, 4 * GOP);
			recording.pause(4 * GOP);
			recording.write(6 * GOP, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(2 * GOP);

			player.seek(Duration.millis(5 * GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(6 * GOP);
			let { pictures } = await watch(clock, device, GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(6 * GOP, 7 * GOP));

			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(2 * GOP);
			({ pictures } = await watch(clock, device, GOP));
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(2 * GOP, 3 * GOP));
		},
	);
});

test("a paused seek paints the target and holds it until playback resumes", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 8 * GOP);
		},
		async ({ clock, device, player, paused }) => {
			await clock.advance(Duration.millis(DECODE));
			paused.set(true);
			await clock.advance(Duration.ZERO);

			player.seek(Duration.millis(6 * GOP));
			await clock.advance(Duration.secs(10));
			expect(player.sync.now()?.asMillis()).toBe(6 * GOP);
			expect(device.refresh()?.timestamp).toBe(6 * GOP * 1000);
			const frames = player.video.out.stats.peek()?.frames;
			await clock.advance(Duration.secs(10));
			expect(player.sync.now()?.asMillis()).toBe(6 * GOP);
			expect(player.video.out.stats.peek()?.frames).toBe(frames);

			paused.set(false);
			await clock.advance(Duration.ZERO);
			const { pictures, audible } = await watch(clock, device, GOP);
			expect(pictures[0]?.timestamp).toBe(6 * GOP);
			expect(pictures.at(-1)?.timestamp).toBe(7 * GOP - FRAME);
			expect(audible[0]).toBeLessThan(FRAME);
		},
	);
});

test("a seek supersedes one still resolving", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
			recording.session(1, 4 * GOP);
			recording.write(4 * GOP, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(6 * GOP));
			await clock.advance(Duration.ZERO);
			player.seek(Duration.millis(GOP));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(GOP);
			const { pictures } = await watch(clock, device, GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(GOP, 2 * GOP));
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([0]));
		},
	);
});

test("history read faster than real time stays bounded", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 60 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(30 * GOP));
			await clock.advance(Duration.millis(DECODE));
			// The whole recording is there at once, yet each track holds only its read-ahead window past
			// the playhead, plus the group the window ends in.
			let lead = 0;
			for (let i = 0; i < 20; i++) {
				await watch(clock, device, GOP / 4);
				const now = defined(player.sync.now()).asMillis();
				for (const media of [player.video, player.audio]) {
					const end = media.out.buffered.peek().at(-1)?.end.asMillis() ?? now;
					lead = Math.max(lead, end - now);
				}
			}
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(34 * GOP);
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
			recording.write(0, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			using decode = spyOn(globalThis.AudioDecoder.prototype, "decode");
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 2);

			// Inside a packet and between two pictures, where every audio packet is its own group.
			const target = 5 * GOP + 3 * FRAME + PACKET / 2;
			decode.mockClear();
			player.seek(Duration.millis(target));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(target);
			const read = decode.mock.calls
				.map(([chunk]) => Number(chunk.timestamp) / 1000)
				.filter((at) => at > 4 * GOP);
			// The codec converges on the warmup's packets, which play nothing.
			expect(read[0]).toBeLessThanOrEqual(target - WARMUP);
			expect(read[0]).toBeGreaterThan(target - WARMUP - PACKET);

			const { pictures, audible } = await watch(clock, device, GOP);
			// The picture covering the target, then the rest.
			const first = Math.floor(target / FRAME) * FRAME;
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(first, target + GOP));
			expect(audible[0]).toBeLessThan(FRAME);
			expect(audible.length).toBeGreaterThan((GOP - FRAME) / QUANTUM_MS);
			expect(player.audio.out.stats.peek()?.skips).toBe(0);
		},
		{ audioGroup: PACKET, warmup: WARMUP },
	);
});

test("a catalog naming no media gives way to the next one at once", async () => {
	await play(
		(recording) => {
			recording.blank(0);
			recording.session(0, 2 * GOP);
			recording.write(2 * GOP, 6 * GOP);
		},
		async ({ clock, device, player }) => {
			// Nothing at the opening can start the clock, so the snapshot after it applies at once.
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(2 * GOP);
			const { pictures } = await watch(clock, device, GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(2 * GOP, 3 * GOP));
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
			recording.write(0, 4 * GOP);
			recording.session(1, 4 * GOP);
			recording.write(4 * GOP, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(5 * GOP));
			await clock.advance(Duration.millis(DECODE));
			const { pictures } = await watch(clock, device, GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(5 * GOP, 6 * GOP));
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([1]));

			player.seek(Duration.millis(2 * GOP));
			await clock.advance(Duration.millis(DECODE));
			const crossed = await watch(clock, device, 4 * GOP);
			expect(crossed.pictures.map(({ timestamp }) => timestamp)).toEqual(frames(2 * GOP, 6 * GOP));
			for (const { timestamp, publisher } of crossed.pictures)
				expect(publisher).toBe(timestamp < 4 * GOP ? 0 : 1);
			expect(crossed.audible.at(-1)).toBeGreaterThan(4 * GOP - FRAME);
			expect(player.audio.out.stats.peek()?.skips).toBe(0);
		},
		{ stable: true },
	);
});

test("captions follow seeks and sessions on the playhead", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
			recording.session(1, 4 * GOP);
			recording.write(4 * GOP, 8 * GOP);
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
					expect(text).toEqual([`${at < 4 * GOP ? 0 : 1}:${Math.floor(at / GOP)}`]);
				}
			};
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 2);
			check(0);

			shown.length = 0;
			player.seek(Duration.millis(5 * GOP + GOP / 2));
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP);
			check(5 * GOP + GOP / 2);

			// Back within the session, to captions its track already passed.
			shown.length = 0;
			player.seek(Duration.millis(4 * GOP + GOP / 2));
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 2);
			check(4 * GOP + GOP / 2);

			// Back across the session boundary, where the caption track changes too.
			shown.length = 0;
			player.seek(Duration.millis(2 * GOP + GOP / 2));
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, 3 * GOP);
			check(2 * GOP + GOP / 2);
			expect(shown.at(-1)?.text).toEqual(["1:5"]);
		},
		{ stable: true, captions: true },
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
			for (let tag = 0; tag < 30; tag++) {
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

			player.seek(Duration.millis(10 * GOP));
			await clock.advance(Duration.secs(5));
			end = defined(asked());
			expect(end).toBeLessThanOrEqual(bound(10 * GOP));

			paused.set(false);
			await clock.advance(Duration.ZERO);
			const { pictures } = await watch(clock, device, 3 * GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(10 * GOP, 13 * GOP));
			for (const { timestamp, publisher } of pictures) expect(publisher).toBe(Math.floor(timestamp / GOP));
			expect(defined(asked())).toBeLessThanOrEqual(bound(13 * GOP));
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
				recording.write(0, 4 * GOP);
				if (pause) recording.pause(4 * GOP);
				recording.write(6 * GOP, 8 * GOP);
			},
			async ({ clock, device, player, paused }) => {
				await clock.advance(Duration.millis(DECODE));
				const target = 4 * GOP - 10;
				player.seek(Duration.millis(target));
				await clock.advance(Duration.millis(DECODE));
				expect(player.sync.now()?.asMillis()).toBe(target);
				// The picture covering the target, then, once playback crosses the pause, the media after it.
				const { pictures } = await watch(clock, device, 3 * GOP);
				expect(pictures[0]?.timestamp).toBe(4 * GOP - FRAME);
				const after = frames(6 * GOP, 6 * GOP + GOP / 2);
				expect(pictures.slice(1, 1 + after.length).map(({ timestamp }) => timestamp)).toEqual(after);

				// Paused, the seek paints that picture and holds it.
				paused.set(true);
				await clock.advance(Duration.ZERO);
				player.seek(Duration.millis(target));
				await clock.advance(Duration.secs(2));
				expect(player.sync.now()?.asMillis()).toBe(target);
				expect(device.refresh()?.timestamp).toBe((4 * GOP - FRAME) * 1000);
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
				recording.write(0, 4 * GOP);
				recording.session(1, 6 * GOP);
				recording.write(6 * GOP, 8 * GOP);
			},
			async ({ clock, device, player }) => {
				await clock.advance(Duration.millis(DECODE));
				player.seek(Duration.millis(5 * GOP));
				await clock.advance(Duration.millis(DECODE));
				const { pictures: shown, audible } = await watch(clock, device, GOP + GOP / 2);
				// The picture from before the seek holds until the next session replaces it.
				const pictures = shown.filter(({ timestamp }) => timestamp >= 5 * GOP);
				expect(pictures.map(({ timestamp }) => timestamp).slice(0, GOP / FRAME)).toEqual(
					frames(6 * GOP, 7 * GOP),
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
			recording.write(0, 8 * GOP);
		},
		async ({ clock, device, player, visible, mode }) => {
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 2);
			visible.set("never");
			await clock.advance(Duration.ZERO);
			mode.set("dvr");
			player.seek(Duration.millis(2 * GOP));
			await clock.advance(Duration.millis(DECODE));
			const { audible } = await watch(clock, device, 2 * GOP);
			expect(audible.length).toBeGreaterThan(0);
			const now = defined(player.sync.now()).asMillis();
			expect(now).toBeGreaterThan(4 * GOP - FRAME);

			visible.set("always");
			await clock.advance(Duration.ZERO);
			const { pictures } = await watch(clock, device, GOP);
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(now);
			expect(pictures.filter(({ timestamp }) => timestamp >= 2 * GOP && timestamp < now - FRAME)).toEqual([]);
			expect(pictures.at(-1)?.timestamp).toBeGreaterThan(now + GOP / 2);
		},
		{ live: true, growing: true },
	);
});

test("a muted seek between two pictures shows the one covering the target", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			const target = 5 * GOP + PACKET * 25;
			player.seek(Duration.millis(target));
			await clock.advance(Duration.millis(DECODE));
			expect(player.sync.now()?.asMillis()).toBe(target);
			const { pictures } = await watch(clock, device, GOP);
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
				recording.write(0, 4 * GOP);
				recording.session(1, 6 * GOP);
				recording.write(6 * GOP, 8 * GOP);
			},
			async ({ clock, device, player, paused }) => {
				await clock.advance(Duration.millis(DECODE));
				paused.set(true);
				await clock.advance(Duration.ZERO);
				player.seek(Duration.millis(4 * GOP + FRAME));
				await clock.advance(Duration.secs(2));
				expect(device.refresh()?.timestamp).toBe(6 * GOP * 1000);
				expect(player.sync.now()?.asMillis()).toBe(6 * GOP);
			},
			{ warmup },
		);
	});
}

test("a seek into an audio-only session clears the picture", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
			recording.session(1, 4 * GOP, { video: false, audio: true });
			recording.write(4 * GOP, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 2);
			expect(device.refresh()).toBeDefined();
			player.seek(Duration.millis(5 * GOP));
			await clock.advance(Duration.millis(DECODE));
			const { pictures, audible } = await watch(clock, device, GOP);
			expect(pictures).toEqual([]);
			expect(device.refresh()).toBeUndefined();
			expect(audible[0]).toBeLessThan(FRAME);
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(6 * GOP - FRAME);
		},
	);
});

test("video shown again after a seek made while hidden joins the playhead", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 8 * GOP);
		},
		async ({ clock, device, player, visible }) => {
			await clock.advance(Duration.millis(DECODE));
			await watch(clock, device, GOP / 2);
			visible.set("never");
			await clock.advance(Duration.ZERO);
			player.seek(Duration.millis(2 * GOP));
			await clock.advance(Duration.millis(DECODE));
			const { audible } = await watch(clock, device, 2 * GOP);
			expect(audible.length).toBeGreaterThan(0);
			const now = defined(player.sync.now()).asMillis();
			expect(now).toBeGreaterThan(4 * GOP - FRAME);

			visible.set("always");
			await clock.advance(Duration.ZERO);
			const { pictures } = await watch(clock, device, GOP);
			expect(player.sync.now()?.asMillis()).toBeGreaterThan(now);
			// Nothing from the seek's target replays: video picks up where audio got to.
			expect(pictures.filter(({ timestamp }) => timestamp >= 2 * GOP && timestamp < now - FRAME)).toEqual([]);
			expect(pictures.at(-1)?.timestamp).toBeGreaterThan(now + GOP / 2);
			expect(player.audio.out.stats.peek()?.skips).toBe(0);
		},
	);
});

test("a timed MSF catalog follows the timeline too", async () => {
	await play(
		(recording) => {
			recording.session(0, 0);
			recording.write(0, 4 * GOP);
			recording.session(1, 4 * GOP);
			recording.write(4 * GOP, 8 * GOP);
		},
		async ({ clock, device, player }) => {
			await clock.advance(Duration.millis(DECODE));
			player.seek(Duration.millis(2 * GOP));
			await clock.advance(Duration.millis(DECODE));
			const { pictures } = await watch(clock, device, 4 * GOP);
			expect(pictures.map(({ timestamp }) => timestamp)).toEqual(frames(2 * GOP, 6 * GOP));
			for (const { timestamp, publisher } of pictures) expect(publisher).toBe(timestamp < 4 * GOP ? 0 : 1);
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
				recording.write(0, 8 * GOP);
			},
			async ({ clock, device, player, paused }) => {
				await clock.advance(Duration.millis(DECODE));
				paused.set(true);
				await clock.advance(Duration.ZERO);

				const target = 5 * GOP + offset;
				player.seek(Duration.millis(target));
				await clock.advance(Duration.secs(2));
				expect(player.sync.now()?.asMillis()).toBe(target);
				expect(device.refresh()?.timestamp).toBe((5 * GOP + shows) * 1000);

				paused.set(false);
				await clock.advance(Duration.ZERO);
				const { pictures } = await watch(clock, device, GOP / 2);
				const after = frames(5 * GOP + shows, 5 * GOP + shows + 4 * FRAME);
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
			recording.write(0, 8 * GOP);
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
				player.seek(Duration.millis(2 * GOP));
				await clock.advance(Duration.millis(DECODE));
				const { pictures } = await watch(clock, device, 3 * GOP);
				expect(pictures.at(-1)?.timestamp).toBeGreaterThanOrEqual(4 * GOP);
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
	const player = new Player({ name: NAME });
	try {
		expect(() => player.seek(Duration.secs(1))).toThrow();
	} finally {
		player.close();
	}
});
