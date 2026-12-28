import { expect, mock, test } from "bun:test";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Legacy } from "@moq/hang/container";
import { Bandwidth, Origin, Path, Time } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { manual } from "../../net/src/mock.ts";
import { defined } from "./defined.test-util.ts";
import { browser, DECODE, PACKET, QUANTUM_MS, RATE } from "./playback.test-util.ts";

// Skip only the Vite URL loader. The node runs the actual processor.
mock.module("./audio/render-worklet.ts?worklet", () => ({ default: async () => "blob:render" }));
const { Player } = await import("./player.ts");

const FRAME = 40;
const GOP = 1000;
const MEDIA = Path.from("recording");
const NAME = Path.from("recording/watch.hang");
// The publisher tag of a picture made from a still, where a video rendition's is its height.
const STILL = 1;

type Kind = "hd" | "ld" | "mic" | "still";

type Options = {
	/** How long the recording runs, in ms. */
	length: number;
	/** Keep publishing past `length`, a frame at a time as the clock advances. */
	live?: boolean;
	/** The interval between stills, in ms, or no thumbnail track. */
	stills?: number;
	/** Where the stills end, in ms: the end of the recording unless set. */
	covered?: number;
	/** Rendition heights, tallest first. */
	heights?: number[];
	/** How fast the playhead moves from the start. */
	speed?: number;
	/** Declared rendition bitrates, in the order of `heights`. */
	bitrates?: number[];
	/** The receive rate granted to the player, in bits per second. */
	grant?: number;
	/** The catalog's clockwise video rotation. */
	rotation?: number;
	/** Read the media from a broadcast the catalog only refers to. */
	reference?: boolean;
	/** Publish no video. */
	audioOnly?: boolean;
	/** Where the audio ends, in ms: the end of the recording unless set. */
	audible?: number;
};

const payload = (kind: Kind, height: number, at: number): Uint8Array => {
	if (kind === "still") return new Uint8Array([STILL]);
	const data = kind === "mic" ? [0xf8] : [height / 10, height / 10, Number(at % GOP === 0)]; // 20 ms Opus TOC
	return Legacy.encodeFrame(new Uint8Array(data), Duration.millis(at));
};

// A recording as an archive serves it: each track's newest group is live, and older ones answer on
// demand, once `gate` lets that track's media past a time through.
function archive(origin: Origin.Producer, options: Options, name = NAME) {
	const { broadcast } = origin.route(options.reference ? MEDIA : name);
	const rel = options.reference ? Path.relative(MEDIA, NAME) : undefined;
	if (rel) origin.route(NAME);
	const heights = options.heights ?? [1080];
	const [hd, ld] = heights;
	const gate = new Signal(Number.POSITIVE_INFINITY);
	const served: Record<Kind, number[]> = { hd: [], ld: [], mic: [], still: [] };
	const kinds: { kind: Kind; height: number; every: number; group: number; end: number }[] = [
		{ kind: "hd", height: hd, every: FRAME, group: GOP, end: options.length },
		{ kind: "mic", height: 0, every: PACKET, group: GOP, end: options.audible ?? options.length },
	];
	if (ld) kinds.push({ kind: "ld", height: ld, every: FRAME, group: GOP, end: options.length });
	const every = options.stills;
	if (every) kinds.push({ kind: "still", height: 0, every, group: every, end: options.covered ?? options.length });

	const writers = kinds.map(({ kind, height, every, group, end }) => {
		const track = defined(broadcast.createTrack(kind, { timescale: Time.Timescale.MILLI, maxAge: null }));
		const frame = (at: number) => ({
			payload: payload(kind, height, at),
			timestamp: Time.Timestamp.fromMillis(at),
		});
		const requests = track.requests();
		const newest = end - group;
		let open = requests.createGroup(frame(newest));
		for (let at = newest + every; at < end; at += every) open.writeFrame(frame(at));
		if (!options.live) {
			open.finishAt(BigInt(end));
			track.finish();
		}
		void (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
				const serve = async (asked = defined(fill)) => {
					for (let key = await asked.wantedChanged(); key !== undefined; key = await asked.wantedChanged()) {
						const start = Math.floor(Number(key) / group) * group;
						const next = BigInt(start + group);
						// Only the first group asked for may start before its key.
						const first = key === asked.start && BigInt(start) >= asked.floor;
						if (start >= newest) asked.dropGroups(key, asked.end);
						else if (BigInt(start) !== key && !first)
							asked.dropGroups(key, next < asked.end ? next : asked.end);
						else {
							while (start >= gate.peek()) await gate.changed();
							const producer = asked.accept(BigInt(start));
							if (!producer) continue;
							served[kind].push(start);
							for (let at = start; at < start + group; at += every) producer.writeFrame(frame(at));
							producer.finishAt(next);
						}
					}
					asked.close();
				};
				void serve();
			}
		})();
		return {
			track,
			/** Publish the live frame at `at` ms, if this track has one then. */
			publish(at: number) {
				if (at % every !== 0) return;
				if (at % group === 0) {
					open.finishAt(BigInt(at));
					open = track.appendGroup(frame(at));
				} else open.writeFrame(frame(at));
			},
		};
	});

	const video = (height: number, bitrate?: number) =>
		Catalog.VideoConfigSchema.parse({
			broadcast: rel,
			codec: "avc1.640028",
			container: { kind: "legacy" },
			codedHeight: height,
			codedWidth: (height * 16) / 9,
			framerate: 1000 / FRAME,
			bitrate,
		});
	const catalog: Catalog.Root = {
		video: {
			rotation: options.rotation,
			renditions: options.audioOnly
				? {}
				: {
						hd: video(hd, options.bitrates?.[0]),
						...(ld ? { ld: video(ld, options.bitrates?.[1]) } : {}),
					},
		},
		audio: {
			renditions: {
				mic: Catalog.AudioConfigSchema.parse({
					broadcast: rel,
					codec: "opus",
					container: { kind: "legacy" },
					sampleRate: RATE,
					numberOfChannels: 1,
				}),
			},
		},
		thumbnail: every
			? {
					renditions: {
						still: { broadcast: rel, mime: "image/jpeg", width: Catalog.u53(160), height: Catalog.u53(90) },
					},
				}
			: undefined,
	};
	return {
		catalog,
		gate,
		served,
		publish(at: number) {
			for (const writer of writers) writer.publish(at);
		},
		close() {
			for (const { track } of writers) track.close();
		},
	};
}

type Shown = { at: number; timestamp: number; publisher: number };

async function play(
	options: Options,
	run: (ctx: {
		player: InstanceType<typeof Player>;
		device: ReturnType<typeof browser>;
		recording: ReturnType<typeof archive>;
		speed: Signal<number>;
		paused: Signal<boolean>;
		origin: Origin.Producer;
		name: Signal<Path.Valid>;
		playhead: () => number;
		/** Play `duration` ms, collecting each new picture and audible quantum. */
		watch: (duration: number) => Promise<{ pictures: Shown[]; audible: number[] }>;
		decoded: () => number;
	}) => Promise<void>,
) {
	using clock = manual();
	clock.jump(Duration.secs(1));
	using device = browser(undefined);
	const globals = {
		createImageBitmap: async (blob: Blob) => ({ data: new Uint8Array(await blob.arrayBuffer()), close() {} }),
		VideoFrame: class {
			readonly timestamp: number;
			readonly displayWidth = 160;
			readonly displayHeight = 90;
			readonly publisher: number;
			constructor({ data }: { data: Uint8Array }, { timestamp }: { timestamp: number }) {
				this.publisher = data[0];
				this.timestamp = timestamp;
			}
			clone() {
				return this;
			}
			close() {}
		},
	};
	const saved = Object.keys(globals).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const);
	for (const [key, value] of Object.entries(globals))
		Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });

	const origin = new Origin.Producer();
	const recording = archive(origin, options);
	const speed = new Signal(options.speed ?? 1);
	const paused = new Signal(false);
	const name = new Signal(NAME);
	const viewers = new Bandwidth.Viewers(new Signal(options.grant));
	const player = new Player({
		origin,
		name,
		catalogFormat: "manual",
		catalog: recording.catalog,
		mode: "dvr",
		speed,
		paused,
		video: { canvas: device.canvas, visible: "always", backend: "2d" },
		viewers,
	});
	let written = options.length;
	let elapsed = 0;
	const watch = async (duration: number) => {
		const pictures: Shown[] = [];
		const audible: number[] = [];
		for (let i = 0; i * QUANTUM_MS < duration; i++) {
			const at = i * QUANTUM_MS;
			if (device.quantum()?.some((sample) => sample !== 0)) audible.push(at);
			const picture = device.refresh();
			const timestamp = picture && picture.timestamp / 1000;
			if (picture && timestamp !== undefined && pictures.at(-1)?.timestamp !== timestamp)
				pictures.push({ at, timestamp, publisher: picture.publisher });
			await clock.advance(Duration.millis(QUANTUM_MS));
			elapsed += QUANTUM_MS;
			for (; options.live && written < options.length + elapsed; written += PACKET) recording.publish(written);
		}
		return { pictures, audible };
	};
	try {
		await clock.advance(Duration.millis(DECODE));
		await run({
			player,
			device,
			recording,
			speed,
			paused,
			origin,
			name,
			playhead: () => defined(player.sync.now()).asMillis(),
			watch,
			decoded: () => device.inputs.reduce((total, inputs) => total + inputs.length, 0),
		});
	} finally {
		player.close();
		viewers.close();
		recording.close();
		origin.close();
		await clock.advance(Duration.ZERO);
		for (const [key, descriptor] of saved) {
			if (descriptor) Object.defineProperty(globalThis, key, descriptor);
			else Reflect.deleteProperty(globalThis, key);
		}
	}
}

const rising = (pictures: Shown[]) => pictures.every(({ timestamp }, i) => !i || timestamp > pictures[i - 1].timestamp);

test("a stall in the middle of a recording keeps the speed", async () => {
	await play({ length: 60 * GOP, speed: 2 }, async ({ player, recording, playhead, watch }) => {
		recording.gate.set(5 * GOP);
		await watch(GOP);
		// The first frames received are not the end of the recording.
		expect(player.sync.speed.peek()).toBe(2);
		await watch(5 * GOP);
		// The playhead ran past everything downloaded, with most of the recording left.
		expect(defined(player.sync.out.timestamp.peek()).asMillis()).toBeLessThan(5 * GOP);
		expect(playhead()).toBeGreaterThan(10 * GOP);
		expect(player.sync.speed.peek()).toBe(2);

		recording.gate.set(Number.POSITIVE_INFINITY);
		const before = playhead();
		await watch(2 * GOP);
		expect(playhead() - before).toBeCloseTo(4 * GOP, -1);
		expect(player.sync.speed.peek()).toBe(2);
	});
});

test("catching up with a live publisher returns to normal speed, with audio, behind the edge", async () => {
	await play({ length: 10 * GOP, live: true, speed: 2 }, async ({ player, speed, playhead, watch }) => {
		let now = 0;
		const { audible } = await watch(9 * GOP);
		now += 9 * GOP;
		// 10 s behind, closing a second each second.
		expect(player.sync.speed.peek()).toBe(2);
		expect(audible).toEqual([]);

		await watch(2 * GOP);
		now += 2 * GOP;
		expect(player.sync.speed.peek()).toBe(1);
		const edge = 10 * GOP + now;
		// As far behind as live playback stays, or audio would run dry.
		expect(edge - playhead()).toBeGreaterThan(player.sync.out.delay.peek().asMillis() - FRAME);
		expect(edge - playhead()).toBeLessThan(player.sync.out.delay.peek().asMillis() + 4 * FRAME);

		const live = await watch(2 * GOP);
		expect(live.audible.length).toBeGreaterThan((1.9 * GOP) / QUANTUM_MS);
		expect(live.pictures.length).toBeGreaterThan((1.9 * GOP) / FRAME);

		// The same speed again after a seek is a new choice.
		player.seek(Duration.millis(2 * GOP));
		await watch(GOP);
		expect(speed.peek()).toBe(2);
		expect(player.sync.speed.peek()).toBe(2);
	});
});

test("a finished recording plays out at normal speed once a fast playhead reaches its end", async () => {
	await play({ length: 20 * GOP, speed: 16, stills: GOP }, async ({ player, playhead, watch }) => {
		const { pictures } = await watch(3 * GOP);
		expect(rising(pictures)).toBe(true);
		expect(player.sync.speed.peek()).toBe(1);
		expect(playhead()).toBeLessThan(22 * GOP);
		// Offline only once the last picture showed.
		expect(pictures.at(-1)?.timestamp).toBeGreaterThanOrEqual(19 * GOP);
	});
});

test("the next recording plays at the speed asked for, whatever the last one ended at", async () => {
	await play({ length: 5 * GOP, speed: 2 }, async ({ player, origin, name, playhead, watch }) => {
		await watch(4 * GOP);
		expect(player.sync.speed.peek()).toBe(1);
		const next = Path.from("next.hang");
		const recording = archive(origin, { length: 60 * GOP }, next);
		name.set(next);
		await watch(GOP);
		expect(player.sync.speed.peek()).toBe(2);
		const at = playhead();
		await watch(GOP);
		expect(playhead() - at).toBeCloseTo(2 * GOP, -1);
		recording.close();
	});
});

test("a recording without video starts, silently, at another speed", async () => {
	await play({ length: 60 * GOP, speed: 2, audioOnly: true }, async ({ player, speed, playhead, watch }) => {
		expect((await watch(GOP)).audible).toEqual([]);
		const at = playhead();
		await watch(GOP);
		expect(playhead() - at).toBeCloseTo(2 * GOP, -1);
		expect(player.audio.in.enabled.peek()).toBe(false);
		speed.set(1);
		expect((await watch(GOP)).audible.length).toBeGreaterThan(GOP / 2 / QUANTUM_MS);
	});
});

test("slow playback shows every picture for longer, silently", async () => {
	await play({ length: 20 * GOP }, async ({ speed, playhead, watch }) => {
		await watch(GOP);
		speed.set(0.5);
		const start = playhead();
		const { pictures, audible } = await watch(2 * GOP);
		expect(playhead() - start).toBeCloseTo(GOP, -1);
		expect(pictures.length).toBeWithin(GOP / FRAME - 1, GOP / FRAME + 3);
		// Only the fade out of what the ring held.
		expect(audible.filter((at) => at > 50)).toEqual([]);
	});
});

test("modest speeds play every picture, reading no further ahead than the scaled window", async () => {
	await play({ length: 60 * GOP, speed: 4, stills: GOP }, async ({ player, recording, playhead, watch }) => {
		const delay = player.sync.out.delay.peek().asMillis();
		await watch(GOP);
		expect(player.sync.out.maxDelay.peek().asMillis()).toBe(4 * (delay + GOP));
		let lead = 0;
		const pictures: Shown[] = [];
		for (let i = 0; i < 20; i++) {
			pictures.push(...(await watch(GOP / 5)).pictures);
			lead = Math.max(lead, defined(recording.served.hd.at(-1)) + GOP - playhead());
		}
		expect(pictures.length).toBeGreaterThan((15 * GOP) / FRAME);
		// A window at normal speed would be used up every quarter second.
		expect(lead).toBeGreaterThan(2 * GOP);
		expect(lead).toBeLessThanOrEqual(4 * (delay + GOP) + GOP);
		expect(recording.served.still).toEqual([]);
	});
});

test("high speeds skim the thumbnail track, then return to video and audio at the playhead", async () => {
	await play({ length: 200 * GOP, stills: GOP, rotation: 90 }, async (ctx) => {
		const { player, recording, speed, playhead, watch, decoded } = ctx;
		await watch(GOP);
		const size = player.video.out.display.peek();

		speed.set(16);
		await watch(GOP / 4);
		const before = decoded();
		const video = recording.served.hd.length;
		const start = playhead();
		const { pictures, audible } = await watch(4 * GOP);
		expect(playhead() - start).toBeCloseTo(64 * GOP, -1);
		// No video is downloaded or decoded.
		expect(decoded()).toBe(before);
		expect(recording.served.hd.length).toBe(video);
		expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([STILL]));
		expect(pictures.length).toBeGreaterThan(10);
		expect(rising(pictures)).toBe(true);
		for (const { at, timestamp } of pictures.slice(1))
			expect(Math.abs(start + at * 16 - timestamp)).toBeLessThan(6 * GOP);
		expect(audible).toEqual([]);
		// Upright already, and stretched over the video it stands in for.
		expect(player.video.still.peek()).toBe(true);
		expect(player.video.out.display.peek()).toEqual(size);

		const left = playhead();
		speed.set(1);
		const back = await watch(2 * GOP);
		expect(playhead() - left).toBeCloseTo(2 * GOP, -1);
		const played = back.pictures.filter(({ publisher }) => publisher !== STILL);
		expect(rising(back.pictures)).toBe(true);
		expect(played[0].timestamp - left).toBeWithin(-FRAME, 4 * FRAME);
		for (const { at, timestamp } of played.slice(5))
			expect(Math.abs(left + at - timestamp)).toBeLessThan(2 * FRAME);
		expect(back.audible.length).toBeGreaterThan((1.8 * GOP) / QUANTUM_MS);
		expect(player.video.still.peek()).toBe(false);
	});
});

test.each([
	["without a thumbnail track", {}],
	["past the end of the thumbnail track", { stills: GOP, covered: 2 * GOP }],
])("high speeds %s step keyframes of the lightest rendition", async (_name, stills) => {
	await play({ length: 400 * GOP, heights: [1080, 360], ...stills }, async (ctx) => {
		const { recording, speed, playhead, watch, decoded } = ctx;
		await watch(3 * GOP);
		const steps: number[] = [];
		for (const fast of [8, 32]) {
			speed.set(fast);
			await watch(GOP / 2);
			const [before, hd, ld] = [decoded(), recording.served.hd.length, recording.served.ld.length];
			const start = playhead();
			const { pictures } = await watch(4 * GOP);
			expect(playhead() - start).toBeCloseTo(4 * GOP * fast, -1);
			expect(rising(pictures)).toBe(true);
			// The keyframe of a 360p group, close to the playhead.
			for (const { at, timestamp, publisher } of pictures.slice(1)) {
				expect(publisher).toBe(36);
				expect(timestamp % GOP).toBe(0);
				expect(Math.abs(start + at * fast - timestamp)).toBeLessThan((fast * GOP) / 2);
			}
			expect(recording.served.hd.length).toBe(hd);
			steps.push(decoded() - before);
			// One group read for each picture decoded, not every group passed.
			expect(recording.served.ld.length - ld).toBeLessThanOrEqual(decoded() - before + 1);
		}
		// Four times the speed costs no more work.
		for (const step of steps) expect(step).toBeWithin(12, 19);
	});
});

test("a skim of media in a referenced broadcast returns to the playhead", async () => {
	await play({ length: 60 * GOP, stills: GOP, reference: true }, async ({ player, speed, playhead, watch }) => {
		await watch(GOP);
		player.seek(Duration.millis(5 * GOP));
		await watch(GOP);
		speed.set(8);
		await watch(2 * GOP);
		const at = playhead();
		speed.set(1);
		const { pictures, audible } = await watch(2 * GOP);
		expect(playhead() - at).toBeCloseTo(2 * GOP, -1);
		expect(pictures.at(-1)?.timestamp).toBeGreaterThan(at + GOP);
		expect(audible.length).toBeGreaterThan(GOP / QUANTUM_MS);
	});
});

test("keyframes fill in between sparse stills", async () => {
	await play({ length: 400 * GOP, stills: 10 * GOP }, async ({ speed, playhead, watch }) => {
		await watch(GOP);
		speed.set(8);
		await watch(GOP);
		const start = playhead();
		const { pictures } = await watch(5 * GOP);
		expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([STILL, 108]));
		expect(rising(pictures)).toBe(true);
		for (const { at, timestamp } of pictures.slice(1))
			expect(Math.abs(start + at * 8 - timestamp)).toBeLessThan(4 * GOP);
		expect(pictures.length).toBeGreaterThan(14);
	});
});

test("fast playback divides the bandwidth, taking a lighter rendition when it runs short", async () => {
	const options = { length: 60 * GOP, heights: [1080, 360], bitrates: [4_000_000, 1_000_000], grant: 6_000_000 };
	await play(options, async ({ player, speed, watch }) => {
		await watch(GOP);
		expect(player.video.source.out.track.peek()).toBe("hd");
		speed.set(2);
		await watch(GOP);
		expect(player.video.source.out.track.peek()).toBe("ld");
		const { pictures } = await watch(GOP);
		expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([36]));
		speed.set(1);
		await watch(GOP);
		expect(player.video.source.out.track.peek()).toBe("hd");
	});
});

test("fast playback the decoder can't keep up with moves to a lighter rendition, then skims", async () => {
	await play({ length: 200 * GOP, heights: [1080, 360] }, async ({ player, origin, name, speed, watch, decoded }) => {
		// A codec that decodes one picture at a time, slower for a taller one.
		const Codec = globalThis.VideoDecoder;
		const cost = new Map([[108, 60]]);
		const { sleep } = await import("@moq/clock");
		globalThis.VideoDecoder = class extends Codec {
			#last = Promise.resolve();
			#queued = 0;
			override get decodeQueueSize() {
				return this.#queued;
			}
			override decode(chunk: EncodedVideoChunk) {
				// The stand-in chunk keeps its bytes, which lead with the height.
				const [height] = Reflect.get(chunk, "data");
				this.#queued++;
				this.#last = this.#last.then(async () => {
					await sleep(Duration.millis(cost.get(height) ?? 1));
					this.#queued--;
					if (this.state === "configured") super.decode(chunk);
				});
			}
			override async flush() {
				await this.#last;
				await super.flush();
			}
		};
		try {
			speed.set(2);
			expect(player.video.source.out.track.peek()).toBe("hd");
			// Reopen the decoder on the slow codec.
			player.seek(Duration.millis(5 * GOP));
			await watch(6 * GOP);
			expect(player.video.source.out.track.peek()).toBe("ld");
			const { pictures } = await watch(2 * GOP);
			expect(new Set(pictures.map(({ publisher }) => publisher))).toEqual(new Set([36]));
			expect(pictures.length).toBeGreaterThan((3 * GOP) / FRAME);

			// Now the lightest can't keep up either.
			cost.set(36, 60);
			await watch(6 * GOP);
			const before = decoded();
			const skim = await watch(4 * GOP);
			expect(skim.pictures.length).toBeGreaterThan(4);
			expect(skim.pictures.every(({ timestamp }) => timestamp % GOP === 0)).toBe(true);
			expect(decoded() - before).toBeLessThan(20);

			// Another speed is another chance.
			speed.set(1);
			await watch(GOP);
			expect(player.video.in.enabled.peek()).toBe(true);
			expect(player.video.source.out.track.peek()).toBe("hd");

			// So is another broadcast, whatever its renditions are called.
			cost.delete(36);
			speed.set(2);
			await watch(6 * GOP);
			expect(player.video.source.out.track.peek()).toBe("ld");
			cost.clear();
			const next = Path.from("next.hang");
			const recording = archive(origin, { length: 60 * GOP, heights: [1080, 360] }, next);
			name.set(next);
			await watch(2 * GOP);
			expect(player.video.source.out.track.peek()).toBe("hd");
			recording.close();
		} finally {
			globalThis.VideoDecoder = Codec;
		}
	});
});

test("pausing a skim holds the playhead and the picture", async () => {
	await play({ length: 200 * GOP, stills: GOP, speed: 8 }, async ({ paused, playhead, watch, device }) => {
		await watch(2 * GOP);
		paused.set(true);
		await watch(GOP / 4);
		const [held, shown] = [playhead(), device.painted?.timestamp];
		await watch(5 * GOP);
		expect(playhead()).toBe(held);
		expect(device.painted?.timestamp).toBe(shown);
		paused.set(false);
		const { pictures } = await watch(GOP);
		expect(playhead() - held).toBeCloseTo(8 * GOP, -1);
		expect(pictures.at(-1)?.timestamp).toBeGreaterThan(held + 4 * GOP);
	});
});

test("a skim nothing arrives for reads as buffering, unless paused, until a picture shows", async () => {
	await play({ length: 400 * GOP, stills: GOP }, async ({ player, recording, speed, paused, watch }) => {
		const kind = () => player.out.state.peek().kind;
		await watch(GOP);
		speed.set(8);
		await watch(2 * GOP);
		expect(kind()).toBe("playing");
		recording.gate.set(0);
		await watch(2 * GOP);
		expect(player.out.state.peek()).toMatchObject({ kind: "buffering", live: false, cause: "network" });
		paused.set(true);
		await watch(GOP / 4);
		expect(kind()).toBe("paused");
		paused.set(false);
		recording.gate.set(Number.POSITIVE_INFINITY);
		await watch(2 * GOP);
		expect(kind()).toBe("playing");

		// Leaving a stalled skim leaves nothing behind.
		recording.gate.set(0);
		await watch(2 * GOP);
		expect(kind()).toBe("buffering");
		recording.gate.set(Number.POSITIVE_INFINITY);
		speed.set(1);
		await watch(2 * GOP);
		expect(kind()).toBe("playing");
	});
});

test("a healthy skim or slow playback stays healthy, and only normal speed reports skew", async () => {
	await play({ length: 400 * GOP, stills: GOP }, async ({ player, speed, watch }) => {
		const dispose = player.out.quality.subscribe(() => {});
		try {
			await watch(3 * GOP);
			expect(player.out.quality.peek().avSkewMs).toBeDefined();
			for (const pace of [0.5, 2, 8]) {
				speed.set(pace);
				const kinds = new Set<string>();
				await watch(GOP);
				for (let i = 0; i < 12; i++) {
					await watch(GOP / 4);
					kinds.add(player.out.state.peek().kind);
				}
				expect([...kinds]).toEqual(["playing"]);
				const { avSkewMs, verdict, startupMs } = player.out.quality.peek();
				expect(avSkewMs).toBeUndefined();
				expect(["healthy", "unknown"]).toContain(verdict);
				expect(startupMs).toBeDefined();
			}
			speed.set(1);
			player.controls.audio.muted.set(true);
			await watch(3 * GOP);
			expect(player.out.quality.peek().avSkewMs).toBeUndefined();
			player.controls.audio.muted.set(false);
			await watch(3 * GOP);
			expect(Math.abs(defined(player.out.quality.peek().avSkewMs))).toBeLessThan(3 * FRAME);
		} finally {
			dispose();
		}
	});
});

test("audio that outlasts the video keeps the speed, and the broadcast, until its own end", async () => {
	await play({ length: 5 * GOP, audible: 20 * GOP, speed: 2 }, async ({ player, speed, playhead, watch }) => {
		await watch(4 * GOP);
		expect(playhead()).toBeGreaterThan(7 * GOP);
		expect(player.sync.speed.peek()).toBe(2);
		expect(player.broadcast.out.status.peek()).toBe("live");
		// Nor does another speed chosen past the video's end jump back to it.
		speed.set(4);
		const at = playhead();
		await watch(GOP);
		expect(playhead() - at).toBeCloseTo(4 * GOP, -1);
		await watch(4 * GOP);
		expect(player.sync.speed.peek()).toBe(1);
	});
});

test("seeking past the end of the video starts audio's clock at another speed", async () => {
	await play({ length: 5 * GOP, audible: 40 * GOP, speed: 2 }, async ({ player, playhead, watch }) => {
		player.seek(Duration.millis(10 * GOP));
		await watch(GOP);
		const at = playhead();
		expect(at).toBeGreaterThan(10 * GOP);
		expect((await watch(GOP)).audible).toEqual([]);
		expect(playhead() - at).toBeCloseTo(2 * GOP, -1);
	});
});

test("only a rendition the viewer's target allows counts as lighter", async () => {
	await play({ length: 20 * GOP, heights: [1080, 360] }, async ({ player, watch }) => {
		await watch(GOP);
		const { source } = player.video;
		const under = (target?: { name?: string; pixels?: number }) => {
			const effect = new Effect();
			try {
				return source.under(effect, "hd", target);
			} finally {
				effect.close();
			}
		};
		expect(under()).toBe(1920 * 1080 - 1);
		expect(under({ pixels: 1000 })).toBe(1000);
		expect(under({ name: "hd" })).toBeUndefined();
		// A lower preference is a fallback for players that can't decode the rest.
		const available = source.out.available.peek();
		const { hd, ld } = available;
		player.controls.catalog.set({
			...defined(player.controls.catalog.peek()),
			video: { renditions: { hd: { ...hd, preference: 1 }, ld: { ...ld, preference: 0 } } },
		});
		await watch(GOP);
		expect(under()).toBeUndefined();
	});
});

test("speeding up near the start of a recording widens the read at once", async () => {
	await play({ length: 60 * GOP }, async ({ speed, recording, playhead, watch }) => {
		await watch(GOP / 5);
		speed.set(4);
		const { pictures } = await watch(3 * GOP);
		expect(defined(recording.served.hd.at(-1))).toBeGreaterThan(playhead());
		expect(pictures.length).toBeGreaterThan((9 * GOP) / FRAME);
	});
});

test("an invalid speed is refused before anything starts", () => {
	for (const speed of [0, -1, Number.NaN, Number.POSITIVE_INFINITY])
		expect(() => new Player({ origin: undefined, speed })).toThrow("speed");
});

test("live playback ignores the speed until it rewinds", async () => {
	await play({ length: 60 * GOP, speed: 2 }, async ({ player, watch }) => {
		player.controls.mode.set("live");
		await watch(GOP);
		expect(player.sync.speed.peek()).toBe(1);
		player.controls.mode.set("dvr");
		await watch(GOP);
		expect(player.sync.speed.peek()).toBe(2);
	});
});
