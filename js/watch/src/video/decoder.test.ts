import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { readFileSync } from "node:fs";
import { Duration, type Installed, Instant, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FakeVideoFrame, stubGlobals } from "@moq/common/media.test";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Moq from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { hooks } from "../../../net/src/internal.ts";
import { ringSamples } from "../audio/latency.ts";
import { AudioRingBuffer } from "../audio/ring-buffer.ts";
import type { Broadcast } from "../broadcast.ts";
import { defined } from "../defined.test-util.ts";
import { type Delay, Sync, Track } from "../sync.ts";
import { Timeline } from "../timeline.ts";
import { waitFor } from "../wait-for.test-util.ts";
import { stubSupport } from "../webcodecs.test-util.ts";
import { Decoder } from "./decoder.ts";
import { Source, type Target } from "./source.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

function config(fields: Record<string, unknown>): Catalog.VideoConfig {
	return Catalog.VideoConfigSchema.parse({
		codec: "avc1.640028",
		container: { kind: "legacy" },
		...fields,
	});
}

// The subscription is already closed, so the track never reaches VideoDecoder.
function closedConsumer(path: string): Moq.Broadcast.Consumer {
	return { closed: new Signal("ended"), path } as unknown as Moq.Broadcast.Consumer;
}

// Each source is another broadcast, at its own path.
let sources = 0;
function watchBroadcast(catalog: Signal<Catalog.Root>): Broadcast {
	const media = closedConsumer(`source-${sources++}`);
	return {
		path: new Signal(Moq.Path.from("watched")),
		out: { catalog, active: new Signal(undefined) },
		relativeBroadcast: () => media,
		origin: new Signal(undefined),
		snapshot: new Signal(undefined),
	} as unknown as Broadcast;
}

async function play(catalog: Signal<Catalog.Root>): Promise<{
	broadcast: Signal<Broadcast | undefined>;
	source: Source;
	sync: Sync;
	decoder: Decoder;
}> {
	const broadcast = new Signal<Broadcast | undefined>(watchBroadcast(catalog));
	const source = new Source({ broadcast });
	const sync = new Sync({ delay: Duration.millis(0) });
	const decoder = new Decoder({ source, sync });
	await waitFor(decoder.out.jitter, (value) => value !== undefined);
	return { broadcast, source, sync, decoder };
}

describe("Decoder jitter across a source switch", () => {
	let decoder: Disposable;
	beforeEach(() => {
		decoder = stubSupport({ video: () => true });
	});
	afterEach(() => decoder[Symbol.dispose]());

	it("keeps the outgoing floor when the next source reuses the track name", async () => {
		const outgoing = new Signal<Catalog.Root>({
			video: { renditions: { video: config({ delay: 200, jitter: 60 }) } },
		});
		const { broadcast, source, sync, decoder } = await play(outgoing);
		try {
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(260));

			// A rise on the catalog this rendition subscribed to still resizes the floor.
			outgoing.set({
				video: { renditions: { video: config({ delay: 300, jitter: 60 }) } },
			});
			await waitFor(decoder.out.jitter, (value) => value?.eq(Duration.millis(360)) === true);
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(360));

			broadcast.set(
				watchBroadcast(
					new Signal<Catalog.Root>({
						video: { renditions: { video: config({ jitter: 20 }) } },
					}),
				),
			);
			// An incoming catalog with the same track name must leave the outgoing floor unchanged.
			await yieldNow();
			// The old frames are still on screen. The new catalog's same name is not their floor.
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(360));
		} finally {
			decoder.close();
			source.close();
			sync.close();
		}
	});

	it("follows a newer pending catalog when the track name stays the same", async () => {
		const outgoing = new Signal<Catalog.Root>({
			video: { renditions: { video: config({ jitter: 20 }) } },
		});
		const { broadcast, source, sync, decoder } = await play(outgoing);
		try {
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(20));

			broadcast.set(
				watchBroadcast(
					new Signal<Catalog.Root>({
						video: { renditions: { video: config({ delay: 200 }) } },
					}),
				),
			);
			await waitFor(decoder.out.jitter, (value) => value?.eq(Duration.millis(200)) === true);
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(200));

			const newest = new Signal<Catalog.Root>({
				video: { renditions: { video: config({ delay: 500 }) } },
			});
			broadcast.set(watchBroadcast(newest));
			await waitFor(decoder.out.jitter, (value) => value?.eq(Duration.millis(500)) === true);
			// The first switch is still pending, so the name did not change. The new catalog still has to win.
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(500));

			newest.set({
				video: { renditions: { video: config({ delay: 700 }) } },
			});
			await waitFor(decoder.out.jitter, (value) => value?.eq(Duration.millis(700)) === true);
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(700));
		} finally {
			decoder.close();
			source.close();
			sync.close();
		}
	});

	it("keeps the outgoing floor when the next source uses a different name", async () => {
		const outgoing = new Signal<Catalog.Root>({
			video: { renditions: { hd: config({ delay: 200, jitter: 60 }) } },
		});
		const { broadcast, source, sync, decoder } = await play(outgoing);
		try {
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(260));

			broadcast.set(
				watchBroadcast(
					new Signal<Catalog.Root>({
						video: { renditions: { sd: config({ jitter: 20 }) } },
					}),
				),
			);
			// An incoming catalog with a different track name must leave the outgoing floor unchanged.
			await yieldNow();
			expect(decoder.out.jitter.peek()).toEqual(Duration.millis(260));
		} finally {
			decoder.close();
			source.close();
			sync.close();
		}
	});
});

const Picture = FakeVideoFrame;
type Picture = FakeVideoFrame;

type Read = Container.Read;

// A manual clock installed at `ms`, so parked sleeps only wake when a test advances it.
function manualAt(ms: number) {
	clock.jump(Duration.millis(ms));
	return {
		advance: (by: number) => clock.advance(Duration.millis(by)),
		jump: (by: number) => clock.jump(Duration.millis(by)),
		installed: { close() {} },
		[Symbol.dispose]() {},
	};
}
function sample(group: bigint, timestamp: number, keyframe = true, bytes: number | Uint8Array = 1): Read {
	const payload = typeof bytes === "number" ? new Uint8Array(bytes).fill(1) : bytes;
	return {
		kind: "frame",
		group,
		frame: {
			arrival: now(),
			timestamp: Duration.micros(timestamp),
			payload,
			keyframe,
		},
	};
}
const gap: Read = { kind: "gap", timestamp: Duration.micros(0), duration: Duration.micros(0) };

// One read queue per container consumer, in the order each first reads. An empty queue waits for
// `push` rather than ending the track; pushing `undefined` finishes it cleanly, and an Error throws.
class Feeds {
	readonly #queues: (Read | undefined)[][] = [];
	readonly #owners = new Map<Container.Consumer, number>();
	#wake: (() => void)[] = [];

	push(index: number, ...reads: (Read | undefined)[]) {
		while (this.#queues.length <= index) this.#queues.push([]);
		this.#queues[index].push(...reads);
		for (const wake of this.#wake.splice(0)) wake();
	}

	async next(consumer: Container.Consumer): Promise<Read | undefined> {
		let index = this.#owners.get(consumer);
		if (index === undefined) {
			index = this.#owners.size;
			this.#owners.set(consumer, index);
		}
		for (;;) {
			const queue = this.#queues[index];
			if (queue?.length) {
				const read = queue.shift() as Read | Error | undefined;
				if (read instanceof Error) throw read;
				return read;
			}
			await new Promise<void>((resolve) => this.#wake.push(resolve));
		}
	}

	// Release every waiting read, ending its track.
	close() {
		this.#queues.length = 0;
		for (const wake of this.#wake.splice(0)) wake();
	}
}

// `reads` stands in for the container consumer, unless `live`, which reads what tests publish into
// `producer` through real consumers instead, or `feeds`, which gives each consumer its own queue.
// `fields` add to the rendition's catalog entry, and `initial` and `priority` are the delay and
// priority the decoder subscribes with. `prefill` writes a live playback's track before the decoder
// subscribes to it. `mode` "dvr" reads history, which `feeds` still supplies.
async function guardedPlayback(
	kind: "legacy" | "cmaf",
	reads: Read[],
	hold: readonly number[] = [],
	live = false,
	lookahead = 0,
	{
		fields = {},
		backup,
		initial,
		feeds,
		priority,
		prefill,
		mode,
		timeline,
		clock,
	}: {
		fields?: Partial<Catalog.VideoConfig>;
		backup?: Promise<boolean>;
		initial?: Delay;
		feeds?: Feeds;
		priority?: Signal<number>;
		prefill?: (track: Moq.Track.Producer) => void;
		mode?: "dvr";
		timeline?: Timeline;
		clock?: Catalog.Clock;
	} = {},
) {
	// Load the optional container before the fixture drains only reactive microtasks.
	if (kind === "cmaf") await import("@moq/hang/cmaf");
	const submitted: number[] = [];
	// What each codec, in creation order, was given.
	const decoded: number[][] = [];
	const outputs: number[] = [];
	const pictures: Picture[] = [];
	const owed = new Set(hold);
	const pending: Array<() => void> = [];
	let resets = 0;
	const codecs = new Signal(0);
	const errors: VideoDecoderInit["error"][] = [];
	const frames: VideoDecoderInit["output"][] = [];
	const closed = new Set<number>();
	const configures: VideoDecoderConfig[] = [];
	// A read that is an Error stands in for a malformed container read. Running out resets the
	// subscription rather than finishing the track, which would flush the pictures a test holds.
	const next = spyOn(Container.Consumer.prototype, "next").mockImplementation(async function (
		this: Container.Consumer,
	) {
		if (feeds) return feeds.next(this);
		const read = reads.shift() as Read | Error | undefined;
		if (read instanceof Error) throw read;
		if (read === undefined) throw new Moq.Errors.Stream(Moq.StreamCode.Cancel);
		return read;
	});
	if (live) next.mockRestore();
	const probes: string[] = [];
	class Codec {
		// Like Safari, which rejects `avc3.*` but decodes the same stream as `avc1.*`.
		static async isConfigSupported(config: VideoDecoderConfig) {
			probes.push(config.codec);
			if (backup !== undefined && config.codec === "vp8") return { supported: await backup, config };
			return { supported: !config.codec.startsWith("avc3."), config };
		}
		state = "unconfigured";
		// Like WebCodecs, a configure requires a key chunk before any delta.
		#keyRequired = true;
		readonly callbacks: VideoDecoderInit;
		readonly index = errors.length;
		constructor(callbacks: VideoDecoderInit) {
			this.callbacks = callbacks;
			decoded.push([]);
			errors.push(callbacks.error);
			frames.push(callbacks.output);
			codecs.set(errors.length);
		}
		configure(config: VideoDecoderConfig) {
			configures.push(config);
			this.state = "configured";
			this.#keyRequired = true;
		}
		// Pictures still inside the decoder come out ahead of a chunk decoded later, unless reset
		// discarded them. That is the gap the generation guard misses: it is read when the frame
		// comes out, which is after the playhead bump.
		decode(chunk: EncodedVideoChunk) {
			if (this.state !== "configured") throw new Error("decode on an unconfigured decoder");
			if (this.#keyRequired && chunk.type !== "key") throw new Error("a key chunk is required");
			this.#keyRequired = false;
			submitted.push(chunk.timestamp);
			decoded[this.index].push(chunk.timestamp);
			const emit = () => {
				outputs.push(chunk.timestamp);
				const picture = new Picture(chunk.timestamp, pictures);
				void this.callbacks.output(picture as unknown as VideoFrame);
			};
			if (owed.delete(chunk.timestamp)) {
				pending.push(emit);
				return;
			}
			for (const earlier of pending) earlier();
			pending.length = 0;
			emit();
		}
		// Like WebCodecs, a flush emits every picture still inside the decoder.
		async flush() {
			for (const earlier of pending.splice(0)) earlier();
		}
		reset() {
			resets++;
			pending.length = 0;
			this.state = "unconfigured";
		}
		close() {
			this.state = "closed";
			closed.add(this.index);
		}
	}
	const globals = stubGlobals({
		VideoDecoder: Codec,
		EncodedVideoChunk: class {
			timestamp: number;
			type: EncodedVideoChunkType;
			data: Uint8Array;
			constructor(init: EncodedVideoChunkInit) {
				this.timestamp = init.timestamp;
				this.type = init.type;
				this.data = new Uint8Array(init.data as Uint8Array);
			}
		},
	});
	const video = config({
		codedWidth: 16,
		codedHeight: 16,
		description: "01640028ffe100046764002801000268ee",
		...fields,
	});
	if (kind === "cmaf")
		video.container = {
			kind,
			init: JSON.parse(readFileSync(new URL("../../../hang/src/cmaf/fixtures.json", import.meta.url), "utf8"))
				.videoInit,
		};
	// The catalog's own broadcast, and the one the rendition reads. They differ once only one of
	// them is republished, as with a rendition's `broadcast` override.
	let producer = new Moq.Broadcast.Producer();
	let mediaProducer = producer;
	const active = new Signal<Moq.Broadcast.Consumer>(producer.consume());
	const media = new Signal<Moq.Broadcast.Consumer>(producer.consume());
	const renditions: Record<string, Catalog.VideoConfig> =
		backup !== undefined ? { backup: config({ codec: "vp8", preference: -1 }), video } : { video };
	const catalog = new Signal<Catalog.Root>({ video: { renditions } });
	const broadcast = new Signal<Broadcast | undefined>({
		path: new Signal(Moq.Path.from("watched")),
		sync: new Signal(undefined),
		out: { catalog, active },
		relativeBroadcast: (effect: Effect) => effect.get(media),
		origin: new Signal(undefined),
		snapshot: new Signal(undefined),
	} as unknown as Broadcast);
	const closeAll = () => {
		active.peek().close();
		media.peek().close();
		producer.close();
		mediaProducer.close();
	};
	const target = new Signal<Target | undefined>(undefined);
	const source = new Source({ broadcast, target });
	const delay = new Signal<Delay>(initial ?? (lookahead ? Duration.millis(100) : "instant"));
	const sync = new Sync({ delay, lookahead: Duration.millis(lookahead), mode, timeline, clock });
	// History asks for a timed track even though `feeds` supplies its media.
	if (mode === "dvr") defined(mediaProducer.createTrack("video", { timescale: Moq.Time.Timescale.MILLI }));
	const enabled = new Signal(true);
	// Published before the decoder subscribes, since a broadcast with no request handler refuses
	// an unknown track.
	const track = live
		? defined(
				mediaProducer.createTrack("video", { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }),
			)
		: undefined;
	if (track) prefill?.(track);
	const lastFrame = reads.findLast((read) => read.kind === "frame");
	const decoder = new Decoder({ source, sync, enabled, priority });
	// Another track on the same clock, whose arrivals the tests drive by hand.
	const audio = sync.track({ target: new Signal<Duration | undefined>(undefined) });
	if (track) await waitFor(track.demand().wanted, Boolean);
	else
		await waitFor(
			() => next.mock.calls.length,
			(value) => value > 0,
		);
	if (
		!live &&
		!feeds &&
		initial === undefined &&
		!lookahead &&
		lastFrame &&
		!hold.includes(lastFrame.frame.timestamp.asMicros())
	) {
		await waitFor(
			() => decoder.out.timestamp.peek()?.eq(lastFrame.frame.timestamp) || decoder.out.error.peek(),
			Boolean,
		);
	}
	return {
		decoder,
		source,
		target,
		audio,
		delay,
		fail: (error: DOMException, index = -1) => errors.at(index)?.(error),
		emit: (timestamp: number, index = -1) =>
			frames.at(index)?.(new Picture(timestamp, pictures) as unknown as VideoFrame),
		codecs,
		closed,
		switchRendition(track = "replacement", fields: Partial<Catalog.VideoConfig> = {}) {
			catalog.set({ video: { renditions: { [track]: { ...video, ...fields } } } });
		},
		probes,
		configures,
		enabled,
		catalog,
		// The broadcast the rendition reads, and its first track, for a live playback to publish into.
		get producer() {
			return mediaProducer;
		},
		track,
		submitted,
		decoded,
		owed,
		outputs,
		pictures,
		sync,
		get resets() {
			return resets;
		},
		release() {
			for (const emit of pending.splice(0)) emit();
		},
		// A restarted publisher takes the name: another identity of the same broadcast.
		republish() {
			closeAll();
			producer = new Moq.Broadcast.Producer();
			mediaProducer = producer;
			active.set(producer.consume());
			media.set(producer.consume());
		},
		// Only the catalog's broadcast restarts; the media the rendition reads stays up.
		republishCatalog() {
			active.peek().close();
			producer = new Moq.Broadcast.Producer();
			active.set(producer.consume());
		},
		// Only the media the rendition reads restarts, under the same catalog, or moves to `path`. A
		// live playback gets its video track back, published before the decoder asks for it.
		republishMedia(path?: string): Moq.Track.Producer | undefined {
			media.peek().close();
			mediaProducer = path
				? new Moq.Origin.Producer().route(Moq.Path.from(path), { hidden: true }).broadcast
				: new Moq.Broadcast.Producer();
			const track = live
				? defined(
						mediaProducer.createTrack("video", {
							timescale: Moq.Time.Timescale.MILLI,
							maxAge: Container.MAX_AGE,
						}),
					)
				: undefined;
			media.set(mediaProducer.consume());
			return track;
		},
		close() {
			decoder.close();
			source.close();
			sync.close();
			closeAll();
			feeds?.close();
			next.mockRestore();
			globals[Symbol.dispose]();
		},
	};
}

describe("Decoder teardown races", () => {
	// Sweep the microtasks from the input change through selection, promotion and active effects.
	async function ticks(count: number) {
		for (let i = 0; i < count; i++) await Promise.resolve();
	}

	it("releases the codec when disabled during promotion", async () => {
		using _clock = manualAt(1000);
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds: new Feeds() });
		try {
			playback.enabled.set(false);
			await yieldNow();
			for (let offset = 0; offset < 20; offset++) {
				playback.enabled.set(true);
				await ticks(offset);
				playback.enabled.set(false);
				await yieldNow();
				expect(playback.closed.size, `offset ${offset}`).toBe(playback.codecs.peek());
			}
			expect(playback.codecs.peek()).toBeGreaterThan(1);
		} finally {
			playback.close();
		}
	});

	it("keeps the frame and timestamp clear when a picture lands during deselection", async () => {
		using _clock = manualAt(1000);
		for (let offset = 0; offset < 20; offset++) {
			const feeds = new Feeds();
			feeds.push(0, sample(1n, 100_000));
			const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds });
			try {
				const { out } = playback.decoder;
				await waitFor(out.timestamp, (value) => value !== undefined);
				playback.catalog.set({ video: { renditions: {} } });
				await ticks(offset);
				playback.emit(200_000, 0);
				await yieldNow();
				expect(out.frame.peek(), `offset ${offset}`).toBeUndefined();
				expect(out.timestamp.peek()).toBeUndefined();
				expect(playback.pictures.filter((picture) => !picture.closed)).toEqual([]);
				expect(playback.closed.size).toBe(playback.codecs.peek());
			} finally {
				playback.close();
			}
		}
	});
});

it("clones paced frames only for attached readers, independently of the renderer", async () => {
	const playback = await guardedPlayback("legacy", [sample(0n, 0)]);
	const effect = new Effect();
	try {
		const { decoder, pictures } = playback;
		const before = pictures.length;
		playback.emit(1);
		await waitFor(decoder.out.timestamp, (timestamp) => timestamp?.asMicros() === 1);
		// Codec output, rendition and renderer. No extra copy for the idle stream.
		expect(pictures.length - before).toBe(3);

		const a = decoder.frames.subscribe(effect).getReader();
		const b = decoder.frames.subscribe(effect).getReader();
		playback.emit(2);
		playback.emit(3);
		for (const timestamp of [2, 3]) {
			const first = defined((await a.read()).value);
			const second = defined((await b.read()).value);
			expect(first.timestamp).toBe(timestamp);
			expect(second.timestamp).toBe(timestamp);
			first.close();
			expect((second as unknown as Picture).closed).toBe(false);
			second.close();
		}
		expect((decoder.out.frame.peek() as unknown as Picture).closed).toBe(false);
		await a.cancel();
		await b.cancel();
		const after = pictures.length;
		playback.emit(4);
		await waitFor(decoder.out.timestamp, (timestamp) => timestamp?.asMicros() === 4);
		expect(pictures.length - after).toBe(3);
	} finally {
		effect.close();
		playback.close();
	}
	expect(playback.pictures.every((picture) => picture.closed)).toBe(true);
});

it("keeps readers across promotion and drains queued frames when the decoder closes", async () => {
	const playback = await guardedPlayback("legacy", [sample(0n, 0)]);
	const effect = new Effect();
	try {
		const { decoder } = playback;
		const reader = decoder.frames.subscribe(effect).getReader();
		decoder.frames.subscribe(effect);
		playback.emit(200_000);
		const first = defined((await reader.read()).value);
		expect(first.timestamp).toBe(200_000);
		first.close();
		playback.switchRendition();
		await waitFor(playback.codecs, (count) => count === 2);
		playback.emit(0);
		await yieldNow();
		playback.emit(210_000);
		const replacement = defined((await reader.read()).value);
		expect(replacement.timestamp).toBe(210_000);
		const pending = reader.read();
		decoder.close();
		expect((await pending).done).toBe(true);
		expect((replacement as unknown as Picture).closed).toBe(false);
		replacement.close();
		expect(playback.pictures.every((picture) => picture.closed)).toBe(true);
	} finally {
		effect.close();
		playback.close();
	}
});

for (const kind of ["legacy", "cmaf"] as const) {
	for (const teardown of ["replacement", "disable", "failure", "close"] as const) {
		it(`releases late ${kind} output after ${teardown} without retaining a clone`, async () => {
			const playback = await guardedPlayback(kind, [sample(0n, 1_000)]);
			try {
				if (teardown === "replacement") {
					playback.switchRendition();
					await waitFor(playback.codecs, (value) => value === 2);
					playback.emit(2_000);
				} else if (teardown === "disable") playback.enabled.set(false);
				else if (teardown === "failure") playback.fail(new DOMException("decode failed"));
				else {
					// The instant wait has resolved, but its output continuation has not run yet.
					playback.emit(2_000);
					playback.decoder.close();
				}
				await waitFor(() => playback.closed.has(0), Boolean);

				const poster = playback.decoder.out.frame.peek();
				const count = playback.pictures.length;
				playback.emit(900_000, 0);
				await waitFor(
					() => playback.pictures.at(-1),
					(value) => value?.closed === true,
				);
				expect(playback.decoder.out.frame.peek()).toBe(poster);
				// Cancelled output owns only the incoming handle, never a new poster clone.
				expect(playback.pictures.slice(count).map((frame) => frame.closed)).toEqual([true]);
			} finally {
				playback.close();
				await waitFor(
					() => playback.pictures,
					(value) => value.every((picture) => picture.closed),
				);
			}
			expect(playback.pictures.filter((frame) => !frame.closed)).toEqual([]);
		});
	}
}

// Signals compare a write against the value it replaced, so a range changed in place after delivery
// is a change no subscriber hears about.
it("never changes the buffered ranges it already reported", async () => {
	const clock = manualAt(0);
	const feeds = new Feeds();
	const playback = await guardedPlayback("legacy", [], [], false, 1000, { feeds });
	const show = (ranges: Container.BufferedRanges) =>
		ranges.map((r) => `${r.start.asMicros()}-${r.end.asMicros()}`).join();
	const seen: [Container.BufferedRanges, string][] = [];
	const dispose = playback.decoder.out.buffered.subscribe((ranges) => seen.push([ranges, show(ranges)]));
	try {
		feeds.push(0, sample(0n, 0), sample(0n, 20_000, false));
		await waitFor(playback.decoder.out.buffered, (ranges) => ranges.at(-1)?.end.asMicros() === 20_000);
		feeds.push(0, sample(0n, 40_000, false));
		await waitFor(playback.decoder.out.buffered, (ranges) => ranges.at(-1)?.end.asMicros() === 40_000);
		expect(seen.map(([, shown]) => shown)).toContain("0-20000");
		for (const [ranges, shown] of seen) expect(show(ranges)).toBe(shown);
		expect(show(playback.decoder.out.buffered.peek())).toBe(seen.at(-1)?.[1] ?? "");
	} finally {
		dispose();
		playback.close();
		clock.installed.close();
	}
});

it("promoting from no active track holds its picture and timestamp until a frame arrives", async () => {
	const playback = await guardedPlayback("legacy", [sample(10n, 1000)]);
	try {
		const held = playback.decoder.out.frame.peek();
		expect(held).toBeDefined();
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(1));
		playback.enabled.set(false);
		// Let the decoder release its rendition, which a toggle it never saw would leave playing.
		await yieldNow();
		playback.enabled.set(true);
		await waitFor(playback.codecs, (value) => value === 2);
		expect(playback.decoder.out.frame.peek()).toBe(held);
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(1));
		expect((held as unknown as Picture).closed).toBe(false);
	} finally {
		playback.close();
	}
});

it("plays buffered video while a fallback probe hangs and keeps the decoder when it resolves", async () => {
	const clock = manualAt(0);
	const backup = Promise.withResolvers<boolean>();
	const feeds = new Feeds();
	const playback = await guardedPlayback("legacy", [], [], false, 1000, { backup: backup.promise, feeds });
	try {
		feeds.push(0, sample(0n, 0), sample(0n, 100_000, false));
		await clock.advance(100);
		expect(playback.sync.playing.peek()).toBe(true);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(100_000);
		expect(playback.probes).toEqual(["avc1.640028", "vp8"]);
		backup.resolve(true);
		await clock.advance(0);
		expect(Object.keys(playback.decoder.source.out.available.peek())).toEqual(["backup", "video"]);
		expect(playback.codecs.peek()).toBe(1);
		expect(playback.closed.size).toBe(0);
	} finally {
		playback.close();
		clock.installed.close();
	}
});

it("configures an avc3 rendition with the avc1 string WebCodecs accepted, leaving the catalog untouched", async () => {
	const playback = await guardedPlayback("legacy", [sample(10n, 1000)], [], false, 0, {
		fields: { codec: "avc3.640028" },
	});
	try {
		const rendition = playback.catalog.peek().video?.renditions?.video;
		expect(playback.probes).toEqual(["avc3.640028", "avc1.640028"]);
		expect(playback.decoder.source.out.config.peek()?.codec).toBe("avc3.640028");
		expect(rendition?.codec).toBe("avc3.640028");
		expect(playback.configures.at(-1)?.codec).toBe("avc1.640028");
	} finally {
		playback.close();
	}
});

it("decodes an interlaced rendition in software and marks its frames interlaced", async () => {
	const reads: Read[] = [];
	const playback = await guardedPlayback("legacy", reads);
	try {
		expect(playback.configures.at(-1)?.hardwareAcceleration).toBeUndefined();

		reads.push(sample(10n, 1000));
		playback.switchRendition("video", { interlaced: true });
		await waitFor(
			() => playback.configures.at(-1),
			(value) => value?.hardwareAcceleration === "prefer-software",
		);
		expect(playback.configures.at(-1)?.hardwareAcceleration).toBe("prefer-software");
		expect(playback.decoder.out.frame.peek()).toBeDefined();
		expect(playback.decoder.out.interlaced.peek()).toBe(true);
	} finally {
		playback.close();
	}
});

it("switches to a republished broadcast at once, its timeline starting over", async () => {
	const reads = [sample(10n, 10_000_000)];
	const playback = await guardedPlayback("legacy", reads);
	try {
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(10_000));
		const reset = spyOn(playback.sync, "reset");

		reads.push(sample(0n, 1000));
		playback.republish();
		await waitFor(playback.decoder.out.timestamp, (value) => value?.eq(Duration.millis(1)) === true);

		// Waiting to catch up to the old picture would hold it until the new timeline passed 10s.
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(1));
		expect(reset).toHaveBeenCalledTimes(1);
	} finally {
		playback.close();
	}
});

it("switches at once when only the media a rendition reads is republished", async () => {
	const reads = [sample(10n, 10_000_000)];
	const playback = await guardedPlayback("legacy", reads);
	try {
		const reset = spyOn(playback.sync, "reset");

		reads.push(sample(0n, 1000));
		playback.republishMedia();
		await waitFor(playback.decoder.out.timestamp, (value) => value?.eq(Duration.millis(1)) === true);

		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(1));
		expect(reset).toHaveBeenCalledTimes(1);
	} finally {
		playback.close();
	}
});

it("keeps the clock when only the catalog's broadcast is republished", async () => {
	const reads = [sample(10n, 10_000_000)];
	const playback = await guardedPlayback("legacy", reads);
	try {
		const reset = spyOn(playback.sync, "reset");

		playback.republishCatalog();
		// Republishing only the catalog should leave the media clock unchanged.
		await yieldNow();

		// The media is the same identity, so its timeline did not start over.
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(10_000));
		expect(reset).not.toHaveBeenCalled();
	} finally {
		playback.close();
	}
});

it("clears the picture once no rendition is selectable", async () => {
	const playback = await guardedPlayback("legacy", [sample(10n, 1000)]);
	try {
		const held = playback.decoder.out.frame.peek();
		expect(held).toBeDefined();

		playback.catalog.set({});
		await waitFor(playback.decoder.out.frame, (value) => value === undefined);
		expect(playback.decoder.out.frame.peek()).toBeUndefined();
		expect(playback.decoder.out.timestamp.peek()).toBeUndefined();
		expect((held as unknown as Picture).closed).toBe(true);
	} finally {
		playback.close();
	}
});

// A marker from older history cannot make older groups newer.
function marker(group: bigint, end: number): Read {
	return { kind: "end", group, end: Duration.micros(end) };
}

for (const kind of ["legacy", "cmaf"] as const) {
	// Another track skips the shared playhead to `skipTo` while a 1s picture is still inside
	// WebCodecs (`queued`) or parked in Sync.wait, with a 100ms delay and no lookahead. Reports what
	// was showing before the skip and whether the picture presented once its deadline came due.
	async function skipDuring(stage: "queued" | "parked", skipTo: number) {
		const clock = manualAt(5000);
		const reads: Read[] = [];
		const picture = 1_000_000;
		const playback = await guardedPlayback(kind, reads, stage === "queued" ? [picture] : []);
		try {
			playback.enabled.set(false);
			playback.delay.set(Duration.millis(100));
			await waitFor(playback.decoder.out.stalled, (value) => value === false);
			await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(100)));
			reads.push(sample(1n, picture));
			playback.enabled.set(true);
			await waitFor(
				() => playback.submitted.length,
				(value) => value >= 1,
			);
			expect(playback.outputs).toEqual(stage === "queued" ? [] : [picture]);
			const before = playback.decoder.out.frame.peek();

			playback.audio.received(Duration.millis(skipTo), Instant.ZERO.saturatingAdd(Duration.millis(5000)));
			playback.release();
			// Let released pictures register with the manual clock before advancing it.
			await clock.advance(0);
			const due = playback.decoder.out.frame.peek();
			await clock.advance(100);
			const after = playback.decoder.out.frame.peek();
			return { before, after, presented: after !== due };
		} finally {
			playback.close();
			await waitFor(
				() => playback.pictures,
				(value) => value.every((picture) => picture.closed),
			);
			expect(playback.pictures.filter((frame) => !frame.closed)).toEqual([]);
			clock.installed.close();
		}
	}

	for (const stage of ["queued", "parked"] as const) {
		it(`${kind} drops a ${stage} picture another track skips the playhead past`, async () => {
			const skip = await skipDuring(stage, 10_000);
			expect(skip.presented).toBe(false);
			expect(skip.after).toBe(skip.before);
		});

		// A startup burst: audio 50ms newer re-anchors the playhead to 950ms, still behind the picture.
		it(`${kind} presents a ${stage} picture still ahead of the playhead a skip moved to`, async () => {
			const skip = await skipDuring(stage, 1050);
			expect(skip.presented).toBe(true);
		});
	}

	it(`${kind} instant presents a queued picture after a newer frame arrives`, async () => {
		const queued = 1_000_000;
		const playback = await guardedPlayback(kind, [sample(1n, queued)], [queued]);
		try {
			expect(playback.outputs).toEqual([]);

			// "instant" has no cap, so every newer frame skips the playhead without passing over anything.
			playback.audio.received(Duration.millis(10_000), now());
			playback.release();
			await waitFor(playback.decoder.out.timestamp, (value) => value?.eq(Duration.millis(1000)) === true);

			expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(1000));
		} finally {
			playback.close();
		}
	});

	it(`${kind} skips older groups before decode, even across a stale marker`, async () => {
		const playback = await guardedPlayback(kind, [
			sample(10n, 1000),
			sample(9n, 900),
			sample(10n, 1100),
			marker(8n, 850),
			sample(7n, 700),
			sample(11n, 1200),
		]);
		try {
			expect(playback.submitted).toEqual([1000, 1100, 1200]);
			// Rejected payloads were still received, but never counted as frames.
			expect(playback.decoder.out.stats.peek()).toMatchObject({ frames: 3, bytes: 5 });
			// Feedback counts every frame received, under the rendition's ID in the watched catalog.
			expect(playback.decoder.feedback(Moq.Path.from("watched")).video).toMatchObject({
				frames: 5,
				bytes: 5,
				decoded: 3,
			});
		} finally {
			playback.close();
		}
	});

	// A declared end permits the next group to start a fresh timeline. Pictures still inside
	// the codec must not come out above that new keyframe and late-reject it.
	it.each([false, true])(`${kind} drops codec-queued pictures at a declared restart (hole=%s)`, async (hole) => {
		const queued = 60_000_000;
		const playback = await guardedPlayback(
			kind,
			[sample(1n, 0), sample(1n, queued), marker(1n, queued), ...(hole ? [gap] : []), sample(2n, 0)],
			[queued],
		);
		try {
			expect(playback.submitted).toEqual([0, queued, 0]);
			expect(playback.outputs).toEqual([0, 0]);
			expect(playback.resets).toBe(1);
			expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(0));
		} finally {
			playback.close();
		}
	});

	// A declared restart may reuse the last timeline's timestamps, so its media is measured on its own.
	it(`${kind} measures a restarted timeline apart from the one it replaced`, async () => {
		// 10 kB pictures every 500 ms, a group each second: 160 kb/s.
		const picture = (group: bigint, ms: number, keyframe = true) => sample(group, ms * 1000, keyframe, 10_000);
		const playback = await guardedPlayback(kind, [
			picture(1n, 0),
			picture(1n, 500, false),
			marker(1n, 1_000_000),
			picture(2n, 0),
			picture(2n, 500, false),
			picture(3n, 1000),
		]);
		const ceiling = playback.decoder.source.out.ceiling;
		try {
			await waitFor(ceiling, (value) => value !== undefined && value > 100_000);
			expect(ceiling.peek()).toBe(Math.ceil(160_000 / 0.8));
		} finally {
			playback.close();
		}
	});

	// A hole may resume below a picture still inside the codec, which would late-reject the keyframe.
	it(`${kind} drops codec-queued pictures when a hole rewinds below them`, async () => {
		const queued = 60_000_000;
		const playback = await guardedPlayback(
			kind,
			[sample(1n, 0), sample(1n, queued), gap, sample(2n, 16_000_000)],
			[queued],
		);
		try {
			expect(playback.outputs).toEqual([0, 16_000_000]);
			expect(playback.resets).toBe(1);
			expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(16_000));
		} finally {
			playback.close();
		}
	});

	for (const boundary of ["hole", "end"] as const) {
		it(`${kind} keeps parked pictures and the anchor across a ${boundary}`, async () => {
			const clock = manualAt(1000);
			const reads: Read[] = [];
			const playback = await guardedPlayback(kind, reads);
			const reset = spyOn(playback.sync, "reset");
			try {
				playback.enabled.set(false);
				playback.delay.set(Duration.millis(1000));
				await waitFor(playback.decoder.out.stalled, (value) => value === false);
				await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(1000)));
				reads.push(sample(0n, 0), sample(0n, 100_000, false), boundary === "hole" ? gap : marker(0n, 200_000));
				if (boundary === "hole") reads.push(sample(2n, 200_000));
				playback.enabled.set(true);
				await waitFor(
					() => playback.submitted,
					(value) => value.includes(100_000),
				);
				expect(reset).not.toHaveBeenCalled();
				expect(playback.pictures.find((picture) => picture.timestamp === 100_000)?.closed).toBe(false);
				expect(playback.resets).toBe(0);
				await clock.advance(1200);
				expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(boundary === "hole" ? 200 : 100));
			} finally {
				reset.mockRestore();
				playback.close();
				clock.installed.close();
			}
		});
	}

	// A stale marker can arrive while the live group is only partly delivered. Its next delta
	// still needs the decoder's references.
	it(`${kind} keeps decoding a delta that follows a stale marker`, async () => {
		const playback = await guardedPlayback(kind, [
			sample(10n, 1000),
			sample(10n, 1100, false),
			marker(8n, 850),
			sample(10n, 1200, false),
			sample(11n, 1300),
		]);
		try {
			expect(playback.submitted).toEqual([1000, 1100, 1200, 1300]);
			expect(playback.resets).toBe(0);
		} finally {
			playback.close();
		}
	});
}

// Priority orders every subscription on a connection, so a page ranks one player's video against another's.
it("subscribes at the hang video priority unless given one, and follows a change", async () => {
	const defaulted = await guardedPlayback("legacy", [], [], true);
	try {
		expect(defaulted.track?.subscription.peek()?.ranges?.[0]?.priority).toBe(Catalog.PRIORITY.video);
	} finally {
		defaulted.close();
	}

	const priority = new Signal(127);
	const playback = await guardedPlayback("legacy", [], [], true, 0, { priority });
	try {
		expect(playback.track?.subscription.peek()?.ranges?.[0]?.priority).toBe(127);
		priority.set(-128);
		await waitFor(defined(playback.track).subscription, (value) => value?.ranges?.[0]?.priority === -128);
		expect(playback.track?.subscription.peek()?.ranges?.[0]?.priority).toBe(-128);
	} finally {
		playback.close();
	}
});

// Fail the codec at `index`, open its replacement on a keyframe pushed to `feed`, and fail that too.
// Both failures are final once the rendition has no restart left.
async function failTwice(
	playback: Awaited<ReturnType<typeof guardedPlayback>>,
	feeds: Feeds,
	failure: DOMException,
	{ index = playback.codecs.peek() - 1, feed = 0, at = 1_000 } = {},
) {
	const count = playback.codecs.peek();
	playback.fail(new DOMException("first decoder error", "EncodingError"), index);
	feeds.push(feed, sample(1_000n, at));
	await waitFor(playback.codecs, (value) => value === count + 1);
	playback.fail(failure, count);
}

it("releases a failed video subscription and recovers only on a new source", async () => {
	const close = spyOn(Moq.Track.Subscriber.prototype, "close");
	const reset = spyOn(Track.prototype, "reset");
	const feeds = new Feeds();
	const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds });
	try {
		const before = close.mock.calls.length;
		const resets = reset.mock.calls.length;
		const failure = new DOMException("invalid encoded video", "EncodingError");
		await failTwice(playback, feeds, failure);
		await waitFor(playback.decoder.out.error, (value) => value === failure);
		expect(playback.decoder.out.error.peek()).toBe(failure);
		expect(close.mock.calls.length).toBeGreaterThan(before);
		// Video's arrivals stop holding the shared clock.
		expect(reset.mock.calls.length).toBeGreaterThan(resets);
		playback.enabled.set(false);
		// Hiding the failed rendition should leave its error latched.
		await yieldNow();
		playback.enabled.set(true);
		// Showing the failed rendition again should leave its error latched.
		await yieldNow();
		expect(playback.decoder.out.error.peek()).toBe(failure);
		playback.republish();
		await waitFor(playback.decoder.out.error, (value) => value === undefined);
		expect(playback.decoder.out.error.peek()).toBeUndefined();
	} finally {
		playback.close();
		close.mockRestore();
		reset.mockRestore();
	}
});

it("clears a video failure when a source without video is selected while hidden", async () => {
	const feeds = new Feeds();
	const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds });
	try {
		const failure = new DOMException("invalid encoded video", "EncodingError");
		await failTwice(playback, feeds, failure);
		await waitFor(playback.decoder.out.error, (value) => value === failure);
		playback.enabled.set(false);
		// Hiding the rendition should leave its error latched.
		await yieldNow();
		expect(playback.decoder.out.error.peek()).toBe(failure);
		// Another broadcast, one advertising no video rendition.
		playback.republishCatalog();
		playback.catalog.set({});
		await waitFor(playback.decoder.out.error, (value) => value === undefined);
		expect(playback.decoder.out.error.peek()).toBeUndefined();
	} finally {
		playback.close();
	}
});

it("keeps a video failure while the same rendition is muted by its publisher", async () => {
	const feeds = new Feeds();
	const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds });
	try {
		const failure = new DOMException("invalid encoded video", "EncodingError");
		await failTwice(playback, feeds, failure);
		await waitFor(playback.decoder.out.error, (value) => value === failure);
		playback.catalog.set({});
		// Removing a failed rendition should leave the failure latched for its return.
		await yieldNow();
		playback.switchRendition("video");
		// Restoring the same failed rendition should keep its error and reuse its identity.
		await yieldNow();
		expect(playback.decoder.out.error.peek()).toBe(failure);
		expect(playback.codecs.peek()).toBe(2);
	} finally {
		playback.close();
	}
});

for (const kind of ["legacy", "cmaf"] as const) {
	// A failure in the read loop, not a WebCodecs callback, must still reach `error` and release
	// the subscription, instead of leaving the player apparently live.
	for (const [failure, reads] of [
		["a malformed read", [new Error("malformed frame")] as unknown as Read[]],
	] as const) {
		it(`reports ${failure} on ${kind} and releases its subscription`, async () => {
			const close = spyOn(Moq.Track.Subscriber.prototype, "close");
			const playback = await guardedPlayback(kind, [...reads]);
			try {
				await waitFor(playback.decoder.out.error, (value) => value instanceof Error);
				expect(playback.decoder.out.error.peek()).toBeInstanceOf(Error);
				expect(close).toHaveBeenCalled();
			} finally {
				playback.close();
				close.mockRestore();
			}
		});
	}

	it(`hides the outgoing ${kind} decoder failing during a rendition handover`, async () => {
		using _clock = manualAt(1000);
		const feeds = new Feeds();
		feeds.push(0, sample(1n, 100_000));
		const playback = await guardedPlayback(kind, [], [], false, 0, { feeds });
		try {
			const { decoder } = playback;
			await waitFor(decoder.out.timestamp, (value) => value?.eq(Duration.millis(100)) === true);
			const errors: unknown[] = [];
			using _errors = { [Symbol.dispose]: decoder.out.error.subscribe((error) => errors.push(error)) };
			playback.switchRendition();
			await waitFor(playback.codecs, (value) => value === 2);
			const failure = new DOMException("outgoing decoder failed", "EncodingError");
			await failTwice(playback, feeds, failure, { index: 0, at: 150_000 });
			await waitFor(decoder.out.timestamp, (value) => value === undefined);
			// The replacement is already on its way, so there is nothing to retry.
			decoder.retry();
			playback.emit(200_000, 1);
			await waitFor(decoder.out.timestamp, (value) => value?.eq(Duration.millis(200)) === true);
			expect(errors.filter(Boolean)).toEqual([]);
			expect(decoder.out.stats.peek()?.errors).toBe(2);
			expect(playback.codecs.peek()).toBe(3);
			// The failure did not rule the outgoing rendition out.
			playback.switchRendition("video");
			await waitFor(playback.codecs, (value) => value === 4);
		} finally {
			playback.close();
		}
	});

	it(`keeps a failed pending ${kind} rendition out of the active slot`, async () => {
		using _clock = manualAt(1000);
		const feeds = new Feeds();
		feeds.push(0, sample(1n, 100_000));
		const playback = await guardedPlayback(kind, [], [], false, 0, { feeds });
		try {
			await waitFor(playback.decoder.out.timestamp, (value) => value?.eq(Duration.millis(100)) === true);
			playback.switchRendition();
			await waitFor(playback.codecs, (value) => value === 2);
			const failure = new DOMException("replacement decoder failed", "EncodingError");
			// Behind the picture showing, so the replacement stays pending.
			playback.emit(500_000, 0);
			await waitFor(playback.decoder.out.timestamp, (value) => value?.eq(Duration.millis(500)) === true);
			await failTwice(playback, feeds, failure, { feed: 1, at: 150_000 });
			await waitFor(playback.decoder.out.error, (value) => value === failure);
			// Healthy outgoing frames must not conceal the selected rendition's failure.
			playback.emit(600_000, 0);
			await waitFor(playback.decoder.out.timestamp, (value) => value?.eq(Duration.millis(600)) === true);
			expect(playback.decoder.out.error.peek()).toBe(failure);
			await failTwice(playback, feeds, new DOMException("outgoing decoder failed", "EncodingError"), {
				index: 0,
				at: 700_000,
			});
			await waitFor(playback.decoder.out.timestamp, (value) => value === undefined);
			await waitFor(playback.decoder.out.jitter, (value) => value === undefined);
			expect(playback.decoder.out.error.peek()).toBe(failure);
			playback.enabled.set(false);
			// Hiding both failed codecs should leave the rendition latched.
			await yieldNow();
			playback.enabled.set(true);
			// Showing the same failed codecs should create no new codec.
			await yieldNow();
			expect(playback.codecs.peek()).toBe(4);
		} finally {
			playback.close();
		}
	});
}

it("keeps the rendition on screen when a switch away from it is taken back", async () => {
	using _clock = manualAt(1000);
	const feeds = new Feeds();
	feeds.push(0, sample(1n, 100_000));
	const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, backup: Promise.resolve(true) });
	try {
		const { decoder, source } = playback;
		const shown = (ms: number) =>
			waitFor(decoder.out.timestamp, (value) => value?.eq(Duration.millis(ms)) === true);
		await shown(100);
		const opening = spyOn(source, "opening");
		const promoted = spyOn(source, "promoted");

		// The replacement never has a picture, so the outgoing rendition still plays each time.
		for (let attempt = 0; attempt < 3; attempt++) {
			playback.target.set({ name: "backup" });
			await waitFor(source.out.track, (track) => track === "backup");
			await yieldNow();
			playback.target.set({ name: "video" });
			await waitFor(source.out.track, (track) => track === "video");
			await yieldNow();
		}
		expect(opening.mock.calls.map(([id]) => id)).toEqual(["backup", "backup", "backup"]);
		// The source is told what plays each time, as it forgets across a broadcast switch.
		expect(promoted.mock.calls.map(([id]) => id)).toEqual(["video", "video", "video"]);

		// Its first subscription and codec carry on.
		feeds.push(0, sample(2n, 200_000));
		await shown(200);
		expect(playback.decoded[0]).toEqual([100_000, 200_000]);
	} finally {
		playback.close();
	}
});

describe("Decoder failure recovery", () => {
	const failure = new DOMException("invalid encoded video", "EncodingError");
	const shown = (playback: { decoder: Decoder }, ms: number) =>
		waitFor(playback.decoder.out.timestamp, (value) => value?.eq(Duration.millis(ms)) === true);

	async function playing(options: { backup?: boolean; pin?: string } & Partial<Catalog.VideoConfig> = {}) {
		const { backup, pin, ...fields } = options;
		const feeds = new Feeds();
		feeds.push(0, sample(1n, 100_000));
		const playback = await guardedPlayback("legacy", [], [], false, 0, {
			feeds,
			fields,
			backup: backup ? Promise.resolve(true) : undefined,
		});
		await shown(playback, 100);
		if (pin) playback.target.set({ name: pin });
		await yieldNow();
		const errors: unknown[] = [];
		const unsubscribe = playback.decoder.out.error.subscribe((error) => errors.push(error));
		return {
			playback,
			feeds,
			errors,
			close() {
				unsubscribe();
				playback.close();
			},
		};
	}

	it("restarts a failed decoder at the next keyframe on the same subscription", async () => {
		using _clock = manualAt(1000);
		const reset = spyOn(Track.prototype, "reset");
		const { playback, feeds, errors, close } = await playing();
		try {
			const { decoder } = playback;
			const resets = reset.mock.calls.length;
			playback.fail(failure);
			// Without the keyframe before them, these can't decode.
			feeds.push(0, sample(1n, 133_000, false), sample(1n, 166_000, false));
			await yieldNow();
			expect(playback.codecs.peek()).toBe(1);
			expect(decoder.out.timestamp.peek()).toEqual(Duration.millis(100));
			// The failed codec's leftovers are dropped.
			playback.emit(150_000, 0);

			feeds.push(0, sample(2n, 200_000), sample(2n, 233_000, false));
			await shown(playback, 233);
			expect(playback.decoded).toEqual([[100_000], [200_000, 233_000]]);
			expect(playback.configures[1]).toEqual(playback.configures[0]);
			expect(errors).toEqual([]);
			expect(decoder.out.stats.peek()?.errors).toBe(1);
			expect(reset.mock.calls.length).toBe(resets);
		} finally {
			close();
			reset.mockRestore();
		}
	});

	it("resets a transient decoder restart after sustained healthy presentation", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, errors, close } = await playing();
		try {
			playback.fail(failure);
			feeds.push(0, sample(2n, 200_000));
			await shown(playback, 200);
			for (let ms = 300; ms <= 5200; ms += 100) {
				await clock.advance(Duration.millis(100));
				feeds.push(0, sample(2n, ms * 1000, false));
				await shown(playback, ms);
			}

			playback.fail(failure);
			feeds.push(0, sample(3n, 5_300_000));
			await shown(playback, 5300);
			expect(errors).toEqual([]);
			expect(playback.decoder.out.error.peek()).toBeUndefined();
			expect(playback.decoder.out.stats.peek()?.errors).toBe(2);
		} finally {
			close();
		}
	});

	it.each([1, 30, undefined])(
		"earns a restart with sustained one-frame-per-second playback (catalog maximum %p)",
		async (rate) => {
			using _clock = manualAt(1000);
			const { playback, feeds, close } = await playing({ framerate: rate });
			try {
				playback.fail(failure);
				for (let i = 0; i <= 5; i++) {
					if (i > 0) await clock.advance(Duration.secs(1));
					feeds.push(0, sample(2n, 200_000 + i * 1_000_000, i === 0));
					await shown(playback, 200 + i * 1000);
				}
				playback.fail(failure);
				await yieldNow();
				expect(playback.decoder.out.error.peek()).toBeUndefined();
				expect(playback.decoder.out.stats.peek()?.errors).toBe(2);
			} finally {
				close();
			}
		},
	);

	it("a five-second stall between pictures cannot rearm a failed decoder", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, close } = await playing();
		try {
			playback.fail(failure);
			feeds.push(0, sample(2n, 200_000));
			await shown(playback, 200);
			await clock.advance(Duration.secs(5));
			feeds.push(0, sample(3n, 5_200_000));
			await shown(playback, 5200);
			playback.fail(failure);
			await yieldNow();
			expect(playback.decoder.out.error.peek()).toBe(failure);
		} finally {
			close();
		}
	});

	it("a slow first interval followed by a burst is not a steady unadvertised cadence", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, close } = await playing({ framerate: undefined });
		try {
			playback.fail(failure);
			for (const [elapsed, step] of [
				[0, 0],
				[4900, 4900],
				[5000, 100],
			]) {
				await clock.advance(Duration.millis(step));
				feeds.push(0, sample(2n, 200_000 + elapsed * 1000, elapsed === 0));
				await shown(playback, 200 + elapsed);
			}
			playback.fail(failure);
			await yieldNow();
			expect(playback.decoder.out.error.peek()).toBe(failure);
		} finally {
			close();
		}
	});

	it("a corrupt delta after each keyframe exhausts recovery despite late callbacks", async () => {
		using _clock = manualAt(1000);
		const feeds = new Feeds();
		// Neither bad delta produces a picture before WebCodecs reports the error.
		const playback = await guardedPlayback("legacy", [], [133_000, 233_000], false, 0, { feeds });
		try {
			for (const group of [1, 2]) {
				const at = group * 100_000;
				feeds.push(0, sample(BigInt(group), at), sample(BigInt(group), at + 33_000, false));
				await shown(playback, at / 1000);
				await waitFor(
					() => playback.submitted.at(-1),
					(timestamp) => timestamp === at + 33_000,
				);
				if (group === 2) {
					playback.emit(220_000, 0);
					playback.fail(failure, 0);
					await yieldNow();
					expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(200));
					expect(playback.decoder.out.error.peek()).toBeUndefined();
				}
				playback.fail(failure);
			}
			await waitFor(playback.decoder.out.error, (error) => error === failure);
			expect(playback.codecs.peek()).toBe(2);
		} finally {
			playback.close();
		}
	});

	it("restarts at a keyframe already queued behind the failed decoder", async () => {
		const clock = manualAt(1000);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(400) });
		try {
			// Four parked pictures leave the rest queued.
			for (let i = 0; i < 6; i++) feeds.push(0, sample(1n, i * 33_000, i === 0));
			feeds.push(0, sample(2n, 198_000), sample(2n, 231_000, false));
			await yieldNow();
			expect(playback.decoded).toEqual([[0, 33_000, 66_000, 99_000]]);
			playback.fail(failure);
			await yieldNow();
			// Only what can still decode counts as buffered.
			expect(playback.decoder.out.buffered.peek()).toEqual([
				{ start: Duration.millis(198), end: Duration.millis(231) },
			]);
			for (let i = 0; i < 100; i++) await clock.advance(10);
			expect(playback.decoded).toEqual([
				[0, 33_000, 66_000, 99_000],
				[198_000, 231_000],
			]);
			await shown(playback, 231);
		} finally {
			playback.close();
		}
	});

	it("tightens an end over queued and parked pictures without losing a reference", async () => {
		const clock = manualAt(1000);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(400) });
		try {
			// Four parked pictures leave the rest queued, the last two B-frames behind their reference.
			for (const [i, at] of [0, 40, 80, 120, 240, 160, 200].entries())
				feeds.push(0, sample(1n, at * 1000, i === 0));
			await yieldNow();
			expect(playback.submitted).toEqual([0, 40_000, 80_000, 120_000]);
			const tighten = (end: number) =>
				playback.catalog.update((root) => ({
					video: { renditions: { video: config({ ...root.video?.renditions.video, end }) } },
				}));
			tighten(220);
			const shown: number[] = [];
			const watch = async (ticks: number) => {
				for (let i = 0; i < ticks; i++) {
					await clock.advance(10);
					const at = playback.decoder.out.timestamp.peek()?.asMillis();
					if (at !== undefined && shown.at(-1) !== at) shown.push(at);
				}
			};
			// The first picture's exit makes room for the reference, past the end but still decoded.
			await watch(21);
			expect(playback.submitted).toContain(240_000);
			// A second cut lands on pictures already waiting for the clock.
			tighten(100);
			await watch(60);
			expect(shown).toEqual([0, 40, 80]);
		} finally {
			playback.close();
		}
	});

	it("ends at a declared end, not at a picture read past it", async () => {
		const clock = manualAt(1000);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, {
			feeds,
			initial: Duration.millis(1000),
			fields: { end: Catalog.u53(100) },
		});
		try {
			for (const [i, at] of [0, 40, 80, 900].entries()) feeds.push(0, sample(1n, at * 1000, i === 0));
			await yieldNow();
			// The clock is a second behind the newest picture, so the end is due 200 ms in.
			for (let i = 0; i < 30; i++) await clock.advance(10);
			expect(playback.decoder.out.timestamp.peek()?.asMillis()).toBe(80);
			expect(playback.decoder.out.ended.peek()).toBe(true);
		} finally {
			playback.close();
		}
	});

	it("falls back to another rendition when the restart fails too", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, errors, close } = await playing({ backup: true });
		try {
			const { decoder, source } = playback;
			expect(source.out.track.peek()).toBe("video");
			const poster = decoder.out.frame.peek();
			await failTwice(playback, feeds, failure);
			await waitFor(source.out.track, (track) => track === "backup");
			// The picture holds until the fallback has one.
			expect(decoder.out.frame.peek()).toBe(poster);
			feeds.push(1, sample(1n, 300_000));
			await shown(playback, 300);
			expect(errors.filter(Boolean)).toEqual([]);
			expect(decoder.out.stats.peek()?.errors).toBe(2);
			// Both stay on offer for a manual choice, which gets a fresh start.
			expect(Object.keys(source.out.available.peek())).toEqual(["backup", "video"]);
			playback.target.set({ name: "video" });
			await waitFor(source.out.track, (track) => track === "video");
			feeds.push(2, sample(1n, 400_000));
			await shown(playback, 400);
		} finally {
			close();
		}
	});

	it("restarts a track that opens on a delta at its first keyframe", async () => {
		using _clock = manualAt(1000);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds });
		try {
			feeds.push(0, sample(1n, 100_000, false), sample(1n, 133_000, false), sample(2n, 200_000));
			await shown(playback, 200);
			expect(playback.submitted).toEqual([200_000]);
			expect(playback.decoder.out.error.peek()).toBeUndefined();
			expect(playback.decoder.out.stats.peek()?.errors).toBe(1);
		} finally {
			playback.close();
		}
	});

	// A corrupt keyframe that opens the codec throws in Chrome instead of calling its `error`.
	for (const pin of [undefined, "video"]) {
		it(`restarts once when decoding throws, then ${pin ? "keeps the pinned rendition" : "falls back"}`, async () => {
			using _clock = manualAt(1000);
			const { playback, feeds, errors, close } = await playing({ backup: true, pin });
			const decode = spyOn(VideoDecoder.prototype, "decode").mockImplementation(() => {
				throw failure;
			});
			try {
				const { decoder, source } = playback;
				feeds.push(0, sample(2n, 200_000));
				await waitFor(decoder.out.stats, (stats) => stats?.errors === 1);
				decode.mockRestore();
				feeds.push(0, sample(3n, 300_000));
				await shown(playback, 300);
				expect(errors).toEqual([]);

				playback.fail(failure);
				if (pin) await waitFor(decoder.out.error, (error) => error === failure);
				else await waitFor(source.out.track, (track) => track === "backup");
				expect(source.out.track.peek()).toBe(pin ?? "backup");
				expect(errors.filter(Boolean)).toEqual(pin ? [failure] : []);
			} finally {
				decode.mockRestore();
				close();
			}
		});
	}

	it("falls back when the keyframe it restarts at throws", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, errors, close } = await playing({ backup: true });
		const decode = spyOn(VideoDecoder.prototype, "decode").mockImplementation(() => {
			throw failure;
		});
		try {
			feeds.push(0, sample(2n, 200_000), sample(3n, 300_000));
			await waitFor(playback.source.out.track, (track) => track === "backup");
			decode.mockRestore();
			feeds.push(1, sample(1n, 400_000));
			await shown(playback, 400);
			expect(errors.filter(Boolean)).toEqual([]);
		} finally {
			decode.mockRestore();
			close();
		}
	});

	it("falls back when configure throws synchronously", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, close } = await playing({ backup: true });
		const configure = VideoDecoder.prototype.configure;
		let attempts = 0;
		using _configure = spyOn(VideoDecoder.prototype, "configure").mockImplementation(function (
			this: VideoDecoder,
			config,
		) {
			if (attempts++ === 0) throw failure;
			return configure.call(this, config);
		});
		try {
			playback.enabled.set(false);
			await waitFor(() => playback.closed.has(0), Boolean);
			playback.enabled.set(true);
			await waitFor(playback.source.out.track, (track) => track === "backup");
			feeds.push(1, sample(1n, 200_000));
			await shown(playback, 200);
			expect(playback.decoder.out.error.peek()).toBeUndefined();
		} finally {
			close();
		}
	});

	it("shows the error once every rendition failed, and Retry starts over", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, errors, close } = await playing({ backup: true });
		try {
			const { decoder, source } = playback;
			const reset = spyOn(Track.prototype, "reset");
			await failTwice(playback, feeds, new DOMException("first rendition", "EncodingError"));
			await waitFor(playback.codecs, (count) => count === 3);
			const resets = reset.mock.calls.length;
			await failTwice(playback, feeds, failure, { feed: 1 });
			await waitFor(decoder.out.error, (error) => error === failure);
			expect(reset.mock.calls.length).toBeGreaterThan(resets);
			reset.mockRestore();
			expect(source.out.error.peek()).toBeUndefined();
			expect(decoder.out.frame.peek()).toBeUndefined();
			expect(decoder.out.timestamp.peek()).toBeUndefined();
			// Nothing automatic tries them again.
			playback.target.set({ pixels: 1 });
			playback.catalog.set({ ...playback.catalog.peek() });
			await yieldNow();
			expect(decoder.out.error.peek()).toBe(failure);
			expect(playback.codecs.peek()).toBe(4);
			// Not even the earlier failure, once the one showing is withdrawn.
			const renditions = playback.catalog.peek().video?.renditions ?? {};
			playback.catalog.set({ video: { renditions: { video: defined(renditions.video) } } });
			await waitFor(source.out.track, (track) => track === "video");
			await yieldNow();
			expect(decoder.out.error.peek()).toBe(failure);
			expect(playback.codecs.peek()).toBe(4);
			playback.catalog.set({ video: { renditions } });

			errors.length = 0;
			decoder.retry();
			await waitFor(decoder.out.error, (error) => error === undefined);
			await waitFor(source.out.track, (track) => track === "video");
			feeds.push(2, sample(1n, 500_000));
			await shown(playback, 500);
			expect(playback.codecs.peek()).toBe(5);
			expect(errors.filter(Boolean)).toEqual([]);
			// Healthy again, so there is nothing to retry.
			decoder.retry();
			await yieldNow();
			expect(playback.codecs.peek()).toBe(5);
		} finally {
			close();
		}
	});

	it("keeps a pinned rendition through its failure, until Retry or automatic quality", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, close } = await playing({ backup: true, pin: "video" });
		try {
			const { decoder, source } = playback;
			await failTwice(playback, feeds, failure);
			await waitFor(decoder.out.error, (error) => error === failure);
			expect(source.out.track.peek()).toBe("video");
			expect(decoder.out.frame.peek()).toBeUndefined();
			await yieldNow();
			expect(playback.codecs.peek()).toBe(2);

			decoder.retry();
			await waitFor(playback.codecs, (count) => count === 3);
			expect(decoder.out.error.peek()).toBeUndefined();
			await failTwice(playback, feeds, failure, { feed: 1 });
			await waitFor(decoder.out.error, (error) => error === failure);

			// Automatic quality knows the pinned rendition failed.
			playback.target.set(undefined);
			await waitFor(decoder.out.error, (error) => error === undefined);
			expect(source.out.track.peek()).toBe("backup");
			feeds.push(2, sample(1n, 300_000));
			await shown(playback, 300);
		} finally {
			close();
		}
	});

	it("shows the error when the rendition it was falling back to is withdrawn", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, close } = await playing({ backup: true });
		try {
			const { video } = playback.catalog.peek().video?.renditions ?? {};
			await failTwice(playback, feeds, failure);
			playback.catalog.set({ video: { renditions: { video: defined(video) } } });
			await waitFor(playback.decoder.out.error, (error) => error === failure);
			expect(playback.decoder.out.frame.peek()).toBeUndefined();
		} finally {
			close();
		}
	});

	for (const [change, apply] of [
		["the catalog's broadcast republishes", (playback) => playback.republish()],
		["the media it reads republishes", (playback) => void playback.republishMedia()],
		["its decoder config changes", (playback) => playback.switchRendition("video", { codec: "vp9" })],
	] as [string, (playback: Awaited<ReturnType<typeof guardedPlayback>>) => void][]) {
		it(`tries a failed rendition again once ${change}`, async () => {
			using _clock = manualAt(1000);
			const broadcast = Moq.Path.normalizeRelative("../media");
			const { playback, feeds, close } = await playing({ broadcast });
			try {
				await failTwice(playback, feeds, failure);
				await waitFor(playback.decoder.out.error, (error) => error === failure);
				apply(playback);
				await waitFor(playback.decoder.out.error, (error) => error === undefined);
				feeds.push(1, sample(1n, 300_000));
				await shown(playback, 300);
			} finally {
				close();
			}
		});
	}

	it("reports the error when the track finishes with no keyframe to restart at", async () => {
		using _clock = manualAt(1000);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [0], false, 0, { feeds });
		try {
			feeds.push(0, sample(1n, 0));
			await waitFor(
				() => playback.decoded[0].length,
				(count) => count === 1,
			);
			playback.fail(failure);
			feeds.push(0, sample(1n, 33_000, false), undefined);
			await waitFor(playback.decoder.out.error, (error) => error === failure);
		} finally {
			playback.close();
		}
	});

	it("reports the error when a track finishes with the rest of its only group refused", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, close } = await playing();
		try {
			playback.fail(failure);
			feeds.push(0, sample(1n, 133_000, false), sample(1n, 166_000, false), undefined);
			await waitFor(playback.decoder.out.error, (error) => error === failure);
			expect(playback.decoder.out.ended.peek()).toBe(false);
		} finally {
			close();
		}
	});

	it("tries a failed rendition again after a seek", async () => {
		const clock = manualAt(1000);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, {
			feeds,
			mode: "dvr",
			initial: Duration.millis(100),
		});
		try {
			await failTwice(playback, feeds, failure);
			await waitFor(playback.decoder.out.error, (error) => error === failure);
			feeds.push(1, sample(1n, 600_000), sample(1n, 650_000, false), sample(1n, 700_000, false));
			playback.sync.seek(Duration.millis(600));
			for (let i = 0; i < 30; i++) await clock.advance(10);
			expect(playback.decoder.out.error.peek()).toBeUndefined();
			expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(700));
		} finally {
			playback.close();
		}
	});

	it("ends normally when the decoder fails while draining a finished track", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, errors, close } = await playing();
		try {
			using _flush = spyOn(VideoDecoder.prototype, "flush").mockImplementation(() => {
				playback.fail(failure);
				return Promise.reject(failure);
			});
			feeds.push(0, undefined);
			await waitFor(playback.decoder.out.ended, Boolean);
			expect(errors).toEqual([]);
			expect(playback.decoder.out.stats.peek()?.errors).toBe(1);
		} finally {
			close();
		}
	});

	it("does not fall back or restart on a read error", async () => {
		using _clock = manualAt(1000);
		const { playback, feeds, close } = await playing({ backup: true });
		try {
			feeds.push(0, new Error("malformed frame") as unknown as Read);
			await waitFor(playback.decoder.out.error, (error) => error?.message === "malformed frame");
			await yieldNow();
			expect(playback.source.out.track.peek()).toBe("video");
			expect(playback.codecs.peek()).toBe(1);
		} finally {
			close();
		}
	});
});

it("a shared audio clock reset cannot present a parked video frame", async () => {
	const clock = manualAt(1000);
	const reads: Read[] = [];
	const playback = await guardedPlayback("legacy", reads);
	try {
		playback.enabled.set(false);
		playback.delay.set(Duration.millis(1000));
		await waitFor(playback.decoder.out.stalled, (value) => value === false);
		await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(1000)));
		reads.push(sample(0n, 0), sample(0n, 100_000, false));
		playback.enabled.set(true);
		await waitFor(
			() => playback.submitted.length,
			(value) => value >= 2,
		);
		await waitFor(playback.decoder.out.timestamp, (value) => value?.eq(Duration.millis(0)) === true);
		expect(playback.submitted).toEqual([0, 100_000]);
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(0));
		// Audio can reset the shared reference while this video's own container
		// discontinuity remains unchanged.
		playback.sync.reset();
		// Resetting the clock should leave the poster on screen.
		await yieldNow();
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(0));
		// The next utterance anchors the clock past the parked frame's deadline.
		playback.audio.received(Duration.millis(2000));
		// The next anchor should leave the old queued picture discarded.
		await yieldNow();
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(0));
	} finally {
		playback.close();
		clock.installed.close();
	}
});

it("closing the track releases a parked video wait", async () => {
	const clock = manualAt(1000);
	const reads: Read[] = [];
	const playback = await guardedPlayback("legacy", reads);
	const waits: Promise<boolean>[] = [];
	const original = Track.prototype.wait;
	const wait = spyOn(Track.prototype, "wait").mockImplementation(function (this: Track, timestamp, signal) {
		const waiting = original.call(this, timestamp, signal);
		waits.push(waiting);
		return waiting;
	});
	try {
		playback.enabled.set(false);
		playback.delay.set(Duration.millis(1000));
		await waitFor(playback.decoder.out.stalled, (value) => value === false);
		await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(1000)));
		reads.push(sample(0n, 0), sample(0n, 100_000, false));
		playback.enabled.set(true);
		await waitFor(
			() => waits,
			(value) => value.some((waiting) => Bun.peek.status(waiting) === "pending"),
		);
		expect(playback.submitted).toEqual([0, 100_000]);
		expect(waits.map((waiting) => Bun.peek.status(waiting))).toContain("pending");
		// Nothing moves the shared clock, but the closed track must not leave its wait behind.
		playback.enabled.set(false);
		await waitFor(
			() => waits,
			(value) => value.every((waiting) => Bun.peek.status(waiting) !== "pending"),
		);
		expect(waits.map((waiting) => Bun.peek.status(waiting))).not.toContain("pending");
	} finally {
		wait.mockRestore();
		playback.close();
		clock.installed.close();
	}
});

it("a reset drops a parked video frame even when the next anchor restores the reference", async () => {
	const clock = manualAt(1000);
	const reads: Read[] = [];
	const playback = await guardedPlayback("legacy", reads);
	try {
		playback.enabled.set(false);
		playback.delay.set(Duration.millis(1000));
		await waitFor(playback.decoder.out.stalled, (value) => value === false);
		await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(1000)));
		reads.push(sample(0n, 0), sample(0n, 100_000, false));
		playback.enabled.set(true);
		await waitFor(
			() => playback.submitted.length,
			(value) => value >= 2,
		);
		expect(playback.submitted).toEqual([0, 100_000]);
		// In one turn, so the reference never visibly changes and the parked sleep keeps its timer.
		playback.sync.reset();
		playback.audio.received(Duration.millis(0));
		// The parked sleep comes due; its frame belongs to the timeline the reset ended.
		await clock.advance(1000);
		expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(0));
	} finally {
		playback.close();
		clock.installed.close();
	}
});

for (const kind of ["legacy", "cmaf"] as const) {
	it(`${kind} trims orphan leading pictures on join and later gap, preserving continuous groups`, async () => {
		const reads: Read[] = [
			sample(10n, 1000),
			sample(10n, 800, false),
			sample(10n, 900, false),
			sample(10n, 1100, false),
			sample(11n, 2000),
			sample(11n, 1800, false),
			sample(11n, 1900, false),
			sample(11n, 2100, false),
			gap,
			sample(13n, 4000),
			sample(13n, 3800, false),
			sample(13n, 3900, false),
			sample(13n, 4100, false),
			{ kind: "end", group: 14n, end: Duration.micros(4200) },
			sample(15n, 5000),
			sample(15n, 4800, false),
			sample(15n, 4900, false),
			sample(15n, 5100, false),
		];
		const playback = await guardedPlayback(kind, reads);
		try {
			await waitFor(
				() => playback.submitted.length,
				(value) => value >= 12,
			);
			expect(playback.submitted).toEqual([
				1000, 1100, 2000, 1800, 1900, 2100, 4000, 4100, 5000, 4800, 4900, 5100,
			]);
		} finally {
			playback.close();
		}
	});
}

// A legacy container frame: the media timestamp, then one payload byte.
function legacyFrame(media: Duration, bytes = 1): Moq.Group.Frame {
	const timestamp = Moq.Varint.encode(media.asMicros());
	const payload = new Uint8Array(timestamp.byteLength + bytes);
	payload.set(timestamp, 0);
	return { payload, timestamp: Moq.Time.Timestamp.fromMicros(media.asMicros()) };
}

// A live video track on a manual clock: one frame per group every 33ms, flushed in runs of `burst`,
// so each run's first frame lands that much late. A replacement track continues the same timeline.
function liveVideo(clock: ReturnType<typeof manualAt>, track: Moq.Track.Producer, burst: number) {
	const FRAME = 33;
	let frame = 0;
	let sequence = 0n;
	let held: number[] = [];
	return {
		burst,
		replace(next: Moq.Track.Producer) {
			track = next;
			sequence = 0n;
		},
		// Advances the clock by `step` to `t`, publishing every frame due by then.
		async advance(t: number, step: number) {
			await clock.advance(step);
			for (; frame * FRAME <= t; frame++) {
				held.push(frame * FRAME);
				if (held.length < this.burst) continue;
				for (const media of held) {
					const group = hooks.createEmpty(track, sequence++);
					group.writeFrame(legacyFrame(Duration.millis(media)));
					group.finish();
				}
				held = [];
			}
			await clock.advance(0);
		},
	};
}

// A codec change renames the video track, and the replacement's consumer starts reading the same
// path. Restarting its arrival estimate from the cold-start prior dropped the shared "auto" delay
// at promotion and climbed back as the new track relearned the lateness, so the audio ring
// skipped ahead on the drop and went silent refilling on each rise. moq-dev/moq#5635.
it("a renamed video track keeps the delay, so audio neither skips nor goes silent", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true);

	// The audio ring, following the shared delay the way the audio decoder drives the worklet.
	const RATE = 48_000;
	const STEP = 20; // ms of audio inserted and rendered per tick, one Opus frame
	const samples = (RATE * STEP) / 1000;
	const ring = new AudioRingBuffer({ rate: RATE, channels: 1, latency: STEP });
	const follow = new Effect();
	follow.watch(playback.sync.out.delay, (delay) => {
		ring.setLatency((ringSamples(RATE, delay) / RATE) * 1000);
	});

	// Flushed in runs of 12, so each run's first frame lands ~360ms late.
	const video = liveVideo(clock, playback.track as Moq.Track.Producer, 12);

	let inserted = 0;
	let played = 0;
	let silent = 0;
	const output = [new Float32Array(samples)];

	const run = async (from: number, until: number) => {
		for (let t = from + STEP; t <= until; t += STEP) {
			await video.advance(t, STEP);
			ring.write((t - STEP) * 1000, [new Float32Array(samples).fill(0.5)]);
			inserted += samples;
			const count = ring.read(output);
			played += count;
			if (count < samples) silent++;
		}
	};

	try {
		playback.delay.set("auto");

		// Long enough for the estimate to settle on the lateness this path shows.
		await run(0, 20_000);
		const delay = playback.sync.out.delay.peek();
		expect(delay.asMillis()).toBeGreaterThan(300);

		const before = { inserted, played, buffered: ring.length };
		silent = 0;

		(playback.track as Moq.Track.Producer).finish();
		(playback.track as Moq.Track.Producer).close();
		playback.switchRendition("video/1");
		video.replace(
			defined(
				playback.producer.createTrack("video/1", {
					timescale: Moq.Time.Timescale.MILLI,
					maxAge: Container.MAX_AGE,
				}),
			),
		);
		await run(20_000, 26_000);

		// The replacement read the new track and showed it.
		expect(playback.decoder.out.timestamp.peek()?.asMillis()).toBeGreaterThan(25_000);
		const skipped = inserted - before.inserted - (played - before.played) - (ring.length - before.buffered);
		expect({ skipped, silent }).toEqual({ skipped: 0, silent: 0 });
		expect(playback.sync.out.delay.peek().ge(delay)).toBe(true);
	} finally {
		follow.close();
		playback.close();
		clock.installed.close();
	}
});

it("blames a stall on eviction only until a picture shows past the lost media", async () => {
	using clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true);
	const track = defined(playback.track);
	const { cause, out } = playback.decoder;
	const write = (group: Moq.Group.Producer, at: number) =>
		group.writeFrame({
			payload: Container.Legacy.encodeFrame(new Uint8Array([1]), Duration.millis(at)),
			timestamp: Moq.Time.Timestamp.fromMillis(at),
		});
	try {
		const lost = hooks.createEmpty(track, 0n);
		write(lost, 0);
		await waitFor(out.timestamp, (value) => value?.isZero() === true);
		expect(cause.peek()).toBe("network");

		hooks.abortGroup(lost, new Moq.Errors.Stream(Moq.StreamCode.Evicted));
		await waitFor(cause, (value) => value === "evicted");
		await clock.advance(1000);
		expect(out.stalled.peek()).toBe(true);
		expect(cause.peek()).toBe("evicted");

		write(hooks.createEmpty(track, 1000n), 1000);
		await waitFor(out.timestamp, (value) => value?.asMillis() === 1000);
		await waitFor(cause, (value) => value === "network");
		expect(out.stalled.peek()).toBe(false);
	} finally {
		playback.close();
	}
});

it.each(["keyframe", "group"])("holds the picture when the cached %s arrives before the first paint", async (first) => {
	using clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true, 0, {
		fields: { codec: "av01.0.04M.08", description: undefined },
		initial: "auto",
	});
	const frame = playback.decoder.out.frame;
	const presented: number[] = [];
	const remove = frame.subscribe((picture) => {
		if (picture) presented.push(picture.timestamp);
	});
	try {
		const group = hooks.createEmpty(defined(playback.track), 0n);
		for (let i = 0; i <= 36; i++) {
			await clock.advance(33);
			const timestamp = Duration.millis(i * 33);
			playback.audio.received(timestamp, now());
			group.writeFrame(legacyFrame(timestamp));
			await clock.advance(0);
		}
		const retained = defined(frame.peek());
		expect(retained.timestamp).toBe(1_122_000);
		playback.enabled.set(false);
		await clock.advance(10);
		expect(frame.peek()).toBe(retained);

		// Hold the deltas inside the resumed codec to force a paint opportunity after the keyframe.
		if (first === "keyframe") {
			for (const timestamp of playback.decoded[0].slice(1)) playback.owed.add(timestamp);
		}
		presented.length = 0;
		playback.enabled.set(true);
		await clock.advance(0);
		expect(playback.decoded[1]).toEqual(playback.decoded[0]);
		if (first === "keyframe") {
			expect(frame.peek()).toBe(retained);
			playback.release();
			await clock.advance(0);
		}
		// Hiding video dropped its delay, and the playhead eases toward that instead of jumping: 10 ms at
		// 110% speed past the 1148 ms it paused at.
		expect(frame.peek()?.timestamp).toBe(1_155_000);
		expect(presented.every((timestamp) => timestamp > retained.timestamp)).toBe(true);
		expect(presented.every((timestamp, index) => index === 0 || timestamp > presented[index - 1])).toBe(true);
	} finally {
		remove();
		playback.close();
	}
});

it.each(["reselection", "cached end"])("keeps the retained picture through a %s during resume", async (change) => {
	using clock = manualAt(0);
	const feeds = new Feeds();
	feeds.push(0, sample(1n, 500_000), sample(1n, 1_000_000, false));
	const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds });
	try {
		await clock.advance(0);
		playback.enabled.set(false);
		await clock.advance(10);
		playback.enabled.set(true);
		await clock.advance(0);
		// A fresh selection can arrive before the resumed rendition has shown anything.
		if (change === "reselection") playback.switchRendition();
		else feeds.push(1, marker(0n, 100_000));
		const index = change === "reselection" ? 2 : 1;
		feeds.push(index, sample(1n, 500_000));
		await clock.advance(0);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(1_000_000);
		feeds.push(index, sample(1n, 1_000_000, false), sample(1n, 1_100_000, false));
		await clock.advance(0);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(1_100_000);
	} finally {
		playback.close();
	}
});

it.each(["republish", "restart"])("presents video from zero on resume after a %s", async (change) => {
	using clock = manualAt(0);
	const feeds = new Feeds();
	feeds.push(0, sample(0n, 1_000_000));
	const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds });
	try {
		await clock.advance(0);
		playback.enabled.set(false);
		await clock.advance(10);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(1_000_000);
		if (change === "republish") playback.republishMedia();
		else feeds.push(1, marker(0n, 1_000_000));
		feeds.push(1, sample(1n, 0));
		playback.enabled.set(true);
		await clock.advance(0);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(0);
	} finally {
		playback.close();
	}
});

// A pause releases the rendition and a resume subscribes again on the same path. Restarting its
// arrival estimate from the cold-start prior gave the first outage after the resume a tenth of the
// histogram, so one late keyframe group held the shared delay near a second and froze the picture.
it("a resumed video track keeps its estimate, so one late burst does not raise the delay", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true);
	const track = playback.track as Moq.Track.Producer;
	// One frame every 33ms in one-second groups, each written as it is due unless `held`.
	const FRAME = 33;
	const GOP = 30;
	let frame = 0;
	let group: Moq.Group.Producer | undefined;
	let held = false;
	const queued: number[] = [];
	const run = async (until: number) => {
		while (frame * FRAME <= until) {
			await clock.advance(FRAME);
			queued.push(frame * FRAME);
			frame++;
			if (!held) {
				for (const media of queued.splice(0)) {
					if (media % (FRAME * GOP) === 0) {
						group?.finish();
						group = hooks.createEmpty(track, BigInt(media / (FRAME * GOP)));
					}
					group?.writeFrame(legacyFrame(Duration.millis(media)));
				}
			}
			await clock.advance(0);
		}
	};

	try {
		playback.delay.set("auto");

		// Long enough for the estimate to settle on a path where every frame lands on time.
		await run(20_000);
		const warm = playback.sync.out.delay.peek();

		playback.enabled.set(false);
		await run(23_000);
		playback.enabled.set(true);
		// Past the join, so the outage below is measured as the path's.
		await run(25_000);

		// One outage: the frames from a keyframe on held back for 800ms and flushed at once.
		held = true;
		await run(25_740 + 800);
		held = false;
		await run(28_000);

		expect(playback.decoder.out.timestamp.peek()?.asMillis()).toBeGreaterThan(27_000);
		expect(playback.sync.out.delay.peek().asMillis()).toBeLessThan(warm.asMillis() + 100);
	} finally {
		playback.close();
		clock.installed.close();
	}
});

// Another path's arrivals say nothing about this one's, so a rendition read from elsewhere, such as
// through a `broadcast` override, learns its own estimate instead of inheriting the outgoing one.
it("a video track read from another path does not inherit the outgoing delay", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true);
	const video = liveVideo(clock, playback.track as Moq.Track.Producer, 12);
	const run = async (from: number, until: number) => {
		for (let t = from + 20; t <= until; t += 20) await video.advance(t, 20);
	};

	try {
		playback.delay.set("auto");

		await run(0, 20_000);
		const warm = playback.sync.out.delay.peek();
		expect(warm.asMillis()).toBeGreaterThan(300);

		// The same media from another path, where every frame lands on time.
		video.replace(playback.republishMedia("elsewhere") as Moq.Track.Producer);
		video.burst = 1;
		await run(20_000, 22_000);

		expect(playback.decoder.out.timestamp.peek()?.asMillis()).toBeGreaterThan(21_000);
		expect(playback.sync.out.delay.peek().lt(warm)).toBe(true);
	} finally {
		playback.close();
		clock.installed.close();
	}
});

describe("Decoder rendition switch", () => {
	const STEP = 50;

	// Plays `video` on feed 0 up to 700 ms, one picture every 50 ms. `advance` moves in small steps so
	// no pictures coalesce.
	async function playing(delay: Delay, mode?: "dvr") {
		const clock = manualAt(1000);
		const feeds = new Feeds();
		const effect = new Effect();
		const playback = await guardedPlayback("legacy", [], [], false, 0, {
			initial: delay,
			feeds,
			mode,
			fields: { jitter: Catalog.u53(STEP) },
		});
		const { decoder } = playback;
		const canvas: number[] = [];
		const timestamps: number[] = [];
		const readers: number[] = [];
		effect.watch(decoder.out.frame, (frame) => {
			// A poster repeats once it is due.
			const ms = frame && frame.timestamp / 1000;
			if (ms !== undefined && ms !== canvas.at(-1)) canvas.push(ms);
		});
		effect.watch(decoder.out.timestamp, (timestamp) => {
			const ms = timestamp?.asMillis();
			if (ms !== undefined && ms !== timestamps.at(-1)) timestamps.push(ms);
		});
		const reader = decoder.frames.subscribe(effect).getReader();
		void (async () => {
			for (;;) {
				const { value } = await reader.read();
				if (!value) return;
				readers.push(value.timestamp / 1000);
				value.close();
			}
		})();
		const advance = async (ms: number) => {
			for (let at = 0; at < ms; at += 10) await clock.advance(10);
		};
		const outgoing = async (from: number, to: number) => {
			for (let ms = from; ms <= to; ms += STEP) {
				feeds.push(0, sample(0n, ms * 1000, ms === 0));
				await advance(STEP);
			}
			await advance(300);
			expect(decoder.out.timestamp.peek()).toEqual(Duration.millis(to));
		};
		await outgoing(0, 700);
		return {
			playback,
			decoder,
			feeds,
			advance,
			// What the canvas and the frame readers got since the last call, in milliseconds.
			shown() {
				const seen = canvas.splice(0);
				expect(timestamps.splice(0)).toEqual(seen);
				return { canvas: seen, readers: readers.splice(0) };
			},
			// Opens a replacement on feed 1 while the outgoing rendition plays on to 1000 ms.
			async replace() {
				playback.switchRendition();
				await waitFor(playback.codecs, (count) => count === 2);
				await outgoing(750, 1000);
				canvas.length = timestamps.length = readers.length = 0;
			},
			async close() {
				effect.close();
				playback.close();
				await clock.advance(0);
			},
		};
	}

	for (const delay of ["auto", Duration.millis(100), "instant"] as const) {
		it(`holds the picture until a trailing replacement passes it, with delay ${delay}`, async () => {
			const { decoder, playback, feeds, advance, shown, replace, close } = await playing(delay);
			try {
				await replace();
				// Too far behind to promote.
				feeds.push(1, sample(5n, 850_000));
				await advance(STEP);
				expect(playback.closed.has(0)).toBe(false);
				// Within the slack, so it takes over and keeps trailing real time from there.
				feeds.push(1, sample(5n, 920_000, false));
				await advance(STEP);
				expect(playback.closed.has(0)).toBe(true);
				feeds.push(1, sample(5n, 970_000, false));
				await advance(STEP);
				expect(shown()).toEqual({ canvas: [], readers: [] });
				expect(decoder.out.timestamp.peek()).toEqual(Duration.millis(1000));

				for (const ms of [1020, 1070, 1120]) {
					feeds.push(1, sample(5n, ms * 1000, false));
					await advance(STEP);
				}
				await advance(300);
				expect(shown()).toEqual({ canvas: [1020, 1070, 1120], readers: [1020, 1070, 1120] });
			} finally {
				await close();
			}
		});

		it(`completes a switch to a rendition that ends behind the picture, with delay ${delay}`, async () => {
			const { decoder, playback, feeds, advance, shown, replace, close } = await playing(delay);
			try {
				await replace();
				feeds.push(1, sample(5n, 920_000), sample(5n, 970_000, false), undefined);
				await advance(1000);
				expect(playback.closed.has(0)).toBe(true);
				expect(decoder.out.ended.peek()).toBe(true);
				expect(decoder.out.stalled.peek()).toBe(false);
				expect(shown()).toEqual({ canvas: [], readers: [] });
				expect(decoder.out.frame.peek()?.timestamp).toBe(1_000_000);
			} finally {
				await close();
			}
		});
	}

	it("does not publish the handoff timestamp twice", async () => {
		const { playback, feeds, advance, shown, replace, close } = await playing("instant");
		try {
			await replace();
			feeds.push(1, sample(5n, 1_000_000));
			await advance(STEP);
			expect(playback.closed.has(0)).toBe(true);
			expect(shown()).toEqual({ canvas: [], readers: [] });
			feeds.push(1, sample(5n, 1_050_000, false));
			await advance(STEP);
			expect(shown()).toEqual({ canvas: [1050], readers: [1050] });
		} finally {
			await close();
		}
	});

	it("compares a queued promotion against a picture published just before it", async () => {
		const { playback, feeds, advance, shown, replace, close } = await playing("instant");
		try {
			await replace();
			// The replacement's picture queues its promotion, and the outgoing one's comes out before it runs.
			playback.emit(1_020_000, 1);
			playback.emit(1_050_000, 0);
			await advance(STEP);
			expect(playback.closed.has(0)).toBe(true);
			expect(shown().readers).toEqual([1050]);
			feeds.push(1, sample(5n, 1_100_000));
			await advance(STEP);
			expect(shown()).toEqual({ canvas: [1100], readers: [1100] });
		} finally {
			await close();
		}
	});

	it("shows a republish's older picture at once", async () => {
		const { playback, feeds, advance, shown, close } = await playing(Duration.millis(100));
		try {
			shown();
			feeds.push(1, sample(0n, 650_000));
			playback.republish();
			await advance(300);
			expect(shown()).toEqual({ canvas: [650], readers: [650] });
		} finally {
			await close();
		}
	});

	it("shows an older picture after seeking backwards", async () => {
		const { playback, feeds, advance, shown, close } = await playing(Duration.millis(100), "dvr");
		try {
			shown();
			feeds.push(1, sample(0n, 600_000), sample(0n, 650_000, false), sample(0n, 700_000, false));
			playback.sync.seek(Duration.millis(600));
			await advance(300);
			expect(shown()).toEqual({ canvas: [600, 650, 700], readers: [600, 650, 700] });
		} finally {
			await close();
		}
	});

	it("shows lower timestamps after a declared end, even while still holding a switch", async () => {
		const { playback, feeds, advance, shown, replace, close } = await playing(Duration.millis(100));
		try {
			await replace();
			feeds.push(1, sample(5n, 920_000));
			await advance(STEP);
			expect(playback.closed.has(0)).toBe(true);
			expect(shown()).toEqual({ canvas: [], readers: [] });

			// The new timeline starts below the picture the switch was holding.
			feeds.push(1, marker(5n, 970_000), sample(6n, 500_000), sample(6n, 550_000, false));
			await advance(300);
			expect(shown()).toEqual({ canvas: [500, 550], readers: [500, 550] });
		} finally {
			await close();
		}
	});

	it("shows whatever a replacement has once the outgoing rendition failed and cleared", async () => {
		const { decoder, playback, feeds, advance, shown, replace, close } = await playing("instant");
		try {
			await replace();
			playback.emit(850_000, 1);
			await advance(STEP);
			await failTwice(playback, feeds, new DOMException("outgoing decoder failed", "EncodingError"), {
				index: 0,
				at: 1_050_000,
			});
			await advance(STEP);
			expect(shown().canvas.at(-1)).toBe(850);
			expect(decoder.out.error.peek()).toBeUndefined();
		} finally {
			await close();
		}
	});
});

// The first picture is useful before the startup floor, but elapsed wall time is not buffered media.
describe("Decoder stalls", () => {
	// A second of delay, past the buffering timeout, so the poster waits longer than a stall takes.
	async function cold() {
		const clock = manualAt(1000);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { initial: Duration.millis(1000), feeds });
		const stalls = () => playback.decoder.out.stats.peek()?.stalls ?? 0;
		const feedback = () => playback.decoder.feedback(Moq.Path.from("watched")).video?.stalls ?? 0;
		const close = () => {
			playback.close();
			clock.installed.close();
		};
		return { clock, feeds, playback, stalls, feedback, close };
	}

	it("counts only a picture that played and then froze, not the poster's wait", async () => {
		const { clock, feeds, playback, stalls, feedback, close } = await cold();
		try {
			// Frames arrive in real time, each presenting a second after it arrives.
			feeds.push(0, sample(0n, 0));
			await waitFor(playback.decoder.out.frame, (value) => value?.timestamp === 0);
			expect(playback.decoder.out.frame.peek()?.timestamp).toBe(0);
			for (let ms = 100; ms <= 2000; ms += 100) {
				await clock.advance(100);
				feeds.push(0, sample(0n, ms * 1000, false));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.arrival?.timestamp.asMicros(),
					(value) => value === ms * 1000,
				);
				// The poster waits a second for its turn, which is a startup.
				if (ms === 900) expect(playback.decoder.out.stalled.peek()).toBe(true);
			}
			expect(playback.decoder.out.frame.peek()?.timestamp).toBe(1_000_000);
			expect(stalls()).toBe(0);

			// The frames stop, and the last picture freezes past the buffering timeout.
			for (let i = 0; i < 16; i++) await clock.advance(100);
			expect(playback.decoder.out.stalled.peek()).toBe(true);
			expect(stalls()).toBe(1);
			expect(feedback()).toBe(1);
		} finally {
			await close();
		}
	});

	// A publisher repeats a still screen at a 4 Hz floor rather than its frame rate.
	it("a still picture repeated every 250 ms plays without a stall", async () => {
		const { clock, feeds, playback, stalls, close } = await cold();
		try {
			feeds.push(0, sample(0n, 0));
			await waitFor(playback.decoder.out.frame, (value) => value?.timestamp === 0);
			for (let ms = 250; ms <= 5000; ms += 250) {
				await clock.advance(250);
				feeds.push(0, sample(0n, ms * 1000, false));
				await waitFor(
					() => playback.submitted.at(-1),
					(value) => value === ms * 1000,
				);
				// Past the poster's second-long wait, the picture plays.
				if (ms >= 1500) expect(playback.decoder.out.stalled.peek()).toBe(false);
			}
			expect(playback.decoder.out.frame.peek()?.timestamp).toBe(4_000_000);
			expect(stalls()).toBe(0);
		} finally {
			await close();
		}
	});

	it("holds the last picture through a declared end without a stall", async () => {
		const { clock, feeds, playback, stalls, feedback, close } = await cold();
		try {
			feeds.push(0, sample(0n, 0));
			for (let ms = 100; ms <= 2000; ms += 100) {
				await clock.advance(100);
				feeds.push(0, sample(0n, ms * 1000, false));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.arrival?.timestamp.asMicros(),
					(value) => value === ms * 1000,
				);
			}
			// The publisher ends the media, and the last picture holds well past the buffering timeout.
			feeds.push(0, marker(0n, 2_100_000));
			for (let i = 0; i < 30; i++) await clock.advance(100);
			expect(playback.decoder.out.frame.peek()?.timestamp).toBe(2_000_000);
			expect(playback.decoder.out.stalled.peek()).toBe(false);
			expect(stalls()).toBe(0);
			expect(feedback()).toBe(0);
		} finally {
			await close();
		}
	});

	// A publisher that stops cleanly finishes the track instead of writing an end marker.
	it("a finished track holds its last picture without a stall, and ends once that picture is due", async () => {
		const { clock, feeds, playback, stalls, close } = await cold();
		try {
			feeds.push(0, sample(0n, 0));
			for (let ms = 100; ms <= 2000; ms += 100) {
				await clock.advance(100);
				feeds.push(0, sample(0n, ms * 1000, false));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.arrival?.timestamp.asMicros(),
					(value) => value === ms * 1000,
				);
			}
			feeds.push(0, undefined);
			// A track end should leave the previously queued tail playing.
			await clock.advance(0);
			expect(playback.decoder.out.stalled.peek()).toBe(false);

			// The tail still plays out a second behind.
			await clock.advance(900);
			expect(playback.decoder.out.ended.peek()).toBe(false);
			await clock.advance(100);
			expect(playback.decoder.out.frame.peek()?.timestamp).toBe(2_000_000);
			expect(playback.decoder.out.ended.peek()).toBe(true);

			for (let i = 0; i < 30; i++) await clock.advance(100);
			expect(playback.decoder.out.stalled.peek()).toBe(false);
			expect(stalls()).toBe(0);
		} finally {
			await close();
		}
	});

	it("a pending rendition finishing before its first picture leaves the active one live on the clock", async () => {
		const { clock, feeds, playback, close } = await cold();
		// Every track on the clock shares the audio track's class; only video's could finish here.
		const finish = spyOn(Object.getPrototypeOf(playback.audio), "finish");
		try {
			feeds.push(0, sample(0n, 0));
			await yieldNow();
			// A quality switch subscribes to a rendition whose publisher finishes before it supplies a picture.
			playback.switchRendition();
			await yieldNow();
			feeds.push(1, undefined);
			await yieldNow();
			expect(playback.decoder.out.ended.peek()).toBe(false);
			expect(finish).not.toHaveBeenCalled();
			// The active rendition finishing ends video's timeline once its last picture is due.
			feeds.push(0, undefined);
			for (let i = 0; i < 12; i++) await clock.advance(100);
			await waitFor(playback.decoder.out.ended, (ended) => ended);
			expect(finish).toHaveBeenCalledTimes(1);
		} finally {
			finish.mockRestore();
			await close();
		}
	});

	it("a declared end clears a stall already raised and stops its stalled time", async () => {
		const { clock, feeds, playback, stalls, feedback, close } = await cold();
		const stalled = () => playback.decoder.out.stats.peek()?.stalled.asMillis() ?? 0;
		try {
			feeds.push(0, sample(0n, 0));
			for (let ms = 100; ms <= 2000; ms += 100) {
				await clock.advance(100);
				feeds.push(0, sample(0n, ms * 1000, false));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.arrival?.timestamp.asMicros(),
					(value) => value === ms * 1000,
				);
			}
			// The frames stop, and the last picture freezes into a stall.
			for (let i = 0; i < 16; i++) await clock.advance(100);
			expect(playback.decoder.out.stalled.peek()).toBe(true);
			expect(stalls()).toBe(1);
			expect(stalled()).toBe(0);

			// The publisher then declares the end: the stall closes and its time stops growing.
			feeds.push(0, marker(0n, 2_100_000));
			await waitFor(playback.decoder.out.stalled, (value) => value === false);
			expect(playback.decoder.out.stalled.peek()).toBe(false);
			const closed = stalled();
			expect(closed).toBeGreaterThan(0);
			for (let i = 0; i < 30; i++) await clock.advance(100);
			expect(playback.decoder.out.stalled.peek()).toBe(false);
			expect(stalled()).toBe(closed);
			expect(stalls()).toBe(1);
			expect(feedback()).toBe(1);
		} finally {
			await close();
		}
	});

	it("a declared end before the first picture ends startup buffering", async () => {
		const { feeds, playback, stalls, close } = await cold();
		try {
			expect(playback.decoder.out.stalled.peek()).toBe(true);
			feeds.push(0, marker(0n, 0));
			await waitFor(playback.decoder.out.stalled, (value) => value === false);
			expect(playback.decoder.out.frame.peek()).toBeUndefined();
			expect(playback.decoder.out.stalled.peek()).toBe(false);
			expect(stalls()).toBe(0);
		} finally {
			await close();
		}
	});

	it("clears the buffering state while disabled", async () => {
		const { playback, close } = await cold();
		try {
			expect(playback.decoder.out.stalled.peek()).toBe(true);
			playback.enabled.set(false);
			await waitFor(playback.decoder.out.stalled, (value) => value === false);
			expect(playback.decoder.out.stalled.peek()).toBe(false);
		} finally {
			await close();
		}
	});
});

it("buffered video holds its poster until its own span reaches the floor", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true, 1000);
	if (!playback.track) throw new Error("missing video track");
	const group = hooks.createEmpty(playback.track, 0n);
	const effect = new Effect();
	const reader = playback.decoder.frames.subscribe(effect).getReader();
	try {
		group.writeFrame(legacyFrame(Duration.micros(0)));
		await waitFor(playback.decoder.out.frame, (value) => value?.timestamp === 0);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(0);
		expect(playback.sync.playing.peek()).toBe(false);
		group.writeFrame(legacyFrame(Duration.micros(40_000)));
		await clock.advance(500);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(0);
		group.writeFrame(legacyFrame(Duration.micros(100_000)));
		await clock.advance(40);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(40_000);
		// Only the two paced pictures, with no extra copy of the startup poster.
		for (const timestamp of [0, 40_000]) {
			const frame = defined((await reader.read()).value);
			expect(frame.timestamp).toBe(timestamp);
			frame.close();
		}
	} finally {
		effect.close();
		group.finish();
		playback.close();
		clock.installed.close();
	}
});

// A rendition that declares no bitrate is priced at what its size typically costs until it plays,
// then never below what its media was measured to need, so the viewer's ceiling rises to afford it.
it("video tells its source the rate an unlabelled rendition's media needs", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true);
	const track = defined(playback.track);
	const ceiling = playback.decoder.source.out.ceiling;
	try {
		// A 16x16 picture typically costs a few kb/s.
		const sized = defined(ceiling.peek());
		expect(sized).toBeLessThan(10_000);
		// A 10 kB picture every 100 ms, each its own group: 800 kb/s.
		for (let ms = 0; ms <= 1000; ms += 100) {
			const group = hooks.createEmpty(track, BigInt(ms / 100));
			group.writeFrame(legacyFrame(Duration.millis(ms), 10_000));
			group.finish();
			await clock.advance(100);
		}
		await waitFor(ceiling, (value) => value !== sized);
		expect(ceiling.peek()).toBe(Math.ceil(800_000 / 0.8));
	} finally {
		playback.close();
		clock.installed.close();
	}
});

// Switching off a referenced rendition releases its broadcast consumer, closing that logical
// handle while the publisher stays live; selection must keep the measured rate so it doesn't
// immediately reprice at its size estimate and bounce back.
it("switching away from a referenced rendition keeps its measured bitrate", async () => {
	const clock = manualAt(0);
	const pictures: Picture[] = [];
	const globals = stubGlobals({
		VideoDecoder: class {
			static async isConfigSupported(config: VideoDecoderConfig) {
				return { supported: true, config };
			}
			state = "unconfigured";
			readonly callbacks: VideoDecoderInit;
			constructor(callbacks: VideoDecoderInit) {
				this.callbacks = callbacks;
			}
			configure() {
				this.state = "configured";
			}
			decode(chunk: EncodedVideoChunk) {
				void this.callbacks.output(new Picture(chunk.timestamp, pictures) as unknown as VideoFrame);
			}
			async flush() {}
			reset() {
				this.state = "unconfigured";
			}
			close() {
				this.state = "closed";
			}
		},
		EncodedVideoChunk: class {
			timestamp: number;
			type: EncodedVideoChunkType;
			data: Uint8Array;
			constructor(init: EncodedVideoChunkInit) {
				this.timestamp = init.timestamp;
				this.type = init.type;
				this.data = new Uint8Array(init.data as Uint8Array);
			}
		},
	});
	const rawProducer = new Moq.Broadcast.Producer();
	const ladderProducer = new Moq.Broadcast.Producer();
	const rawTrack = defined(
		rawProducer.createTrack("source", { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }),
	);
	const rungTrack = defined(
		ladderProducer.createTrack("720p", { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }),
	);
	const ladderConsumer = ladderProducer.consume();
	const rawClosed = new Signal<null | undefined>(undefined);
	const catalog = new Signal<Catalog.Root>({
		video: {
			renditions: {
				source: config({ codedWidth: 1920, codedHeight: 1080, broadcast: "../raw" }),
				"720p": config({ codedWidth: 1280, codedHeight: 720, bitrate: 2_500_000 }),
			},
		},
	});
	const broadcast = new Signal<Broadcast | undefined>({
		path: new Signal(Moq.Path.from("room/ladder")),
		sync: new Signal(undefined),
		out: { catalog, active: new Signal<Moq.Broadcast.Consumer | undefined>(ladderConsumer) },
		relativeBroadcast: (effect: Effect, rel?: Moq.Path.Relative) => {
			if (!rel) return ladderConsumer;
			const consumer = rawProducer.consume();
			// Like a broadcast consumed from a session, releasing the last handle settles `closed`
			// even while the remote publisher stays live.
			Object.defineProperty(consumer, "closed", { get: () => rawClosed });
			effect.cleanup(() => {
				consumer.close();
				rawClosed.set(null);
			});
			return consumer;
		},
		origin: new Signal(undefined),
		snapshot: new Signal(undefined),
	} as unknown as Broadcast);
	const source = new Source({ broadcast, rate: 10_000_000 });
	const sync = new Sync({ delay: "instant" });
	const decoder = new Decoder({ source, sync });
	try {
		await waitFor(source.out.track, (value) => value === "source");
		await waitFor(rawTrack.demand().wanted, Boolean);

		// 187.5 kB every 100 ms, each its own group: 15 Mb/s, above the 10 Mb/s budget.
		for (let ms = 0; ms <= 1000; ms += 100) {
			const group = hooks.createEmpty(rawTrack, BigInt(ms / 100));
			group.writeFrame(legacyFrame(Duration.millis(ms), 187_500));
			group.finish();
			await clock.advance(100);
		}
		await waitFor(source.out.track, (value) => value === "720p");
		await waitFor(rungTrack.demand().wanted, Boolean);
		// Releasing the referenced rendition closed its consumer handle, yet selection stays on 720p.
		expect(rawClosed.peek()).toBeNull();
		await yieldNow();
		expect(source.out.track.peek()).toBe("720p");
		expect(source.out.ceiling.peek()).toBe(Math.ceil(15_000_000 / 0.8));
	} finally {
		decoder.close();
		sync.close();
		source.close();
		ladderConsumer.close();
		rawProducer.close();
		ladderProducer.close();
		globals[Symbol.dispose]();
		clock.installed.close();
	}
});

// A reply written in one burst before the viewer subscribes has its future-dated end as the live
// edge, so a join only the delay behind it would start at the reply's last 100ms.
it("buffered video joins a reply written in one burst from its opening", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true, 1000, {
		prefill: (track) => {
			for (let i = 0; i < 10; i++) {
				const group = hooks.createEmpty(track, BigInt(i));
				group.writeFrame(legacyFrame(Duration.millis(i * 100)));
				group.finish();
			}
		},
	});
	try {
		await waitFor(
			() => playback.decoder.out.stats.peek()?.frames,
			(count) => count === 10,
		);
		// Frame 0 presented immediately once startup released, leaving 4 parked pictures decoded ahead.
		expect(playback.submitted).toEqual([0, 100_000, 200_000, 300_000, 400_000]);
		for (let i = 0; i < 10; i++) await clock.advance(100);
		expect(playback.submitted).toEqual(Array.from({ length: 10 }, (_, i) => i * 100_000));
	} finally {
		playback.close();
		clock.installed.close();
	}
});

it("buffered video switches inside the playhead group while the serving hop is ahead", async () => {
	const clock = manualAt(0);
	const burst = (track: Moq.Track.Producer, end: number) => {
		for (let ms = 0; ms < end; ms += 100) {
			const group = track.appendGroup(legacyFrame(Duration.millis(ms)));
			group.writeFrame(legacyFrame(Duration.millis(ms + 50)));
			group.finishAt(BigInt(ms + 100));
		}
	};
	const playback = await guardedPlayback("legacy", [], [], true, 1000, {
		fields: { interlaced: false },
		prefill: (track) => burst(track, 600),
	});
	try {
		const replacement = defined(
			playback.producer.createTrack("replacement", {
				timescale: Moq.Time.Timescale.MILLI,
				maxAge: Container.MAX_AGE,
			}),
		);
		burst(replacement, 1000);
		await waitFor(
			() => playback.decoder.out.stats.peek()?.arrival?.timestamp.asMicros(),
			(last) => last === 550_000,
		);
		await clock.advance(375);
		expect(playback.sync.now()?.asMillis()).toBe(375);
		expect(playback.decoder.out.timestamp.peek()?.asMillis()).toBe(350);

		playback.switchRendition("replacement", { interlaced: true });
		await clock.advance(0);
		// The live edge would give us the opening, or skip ahead if we used the outgoing lag.
		expect(playback.decoded.at(-1)?.[0]).toBe(300_000);
		expect(playback.decoder.out.interlaced.peek()).toBe(false);
		expect(playback.decoder.out.timestamp.peek()?.asMillis()).toBe(350);
		for (let ms = 400; ms < 1000; ms += 50) {
			await clock.advance(ms === 400 ? 25 : 50);
			// Both renditions deliver 400 ms. Keep the outgoing picture and its
			// metadata until the replacement presents the next timestamp.
			expect(playback.decoder.out.interlaced.peek()).toBe(ms > 400);
			expect(playback.decoder.out.timestamp.peek()?.asMillis()).toBe(ms);
		}
	} finally {
		playback.close();
		clock.installed.close();
	}
});

// A buffered player joining a finished track shorter than its floor plays what exists.
it("buffered video starts on a finished track shorter than its floor, and ends", async () => {
	const clock = manualAt(1000);
	const feeds = new Feeds();
	const playback = await guardedPlayback("legacy", [], [], false, 1000, { feeds, initial: Duration.millis(1000) });
	try {
		feeds.push(0, sample(0n, 0), sample(0n, 100_000, false));
		await clock.advance(100);
		expect(playback.sync.playing.peek()).toBe(false);

		feeds.push(0, undefined);
		await clock.advance(0);
		expect(playback.sync.playing.peek()).toBe(true);
		for (let i = 0; i < 15; i++) await clock.advance(100);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(100_000);
		expect(playback.decoder.out.ended.peek()).toBe(true);
	} finally {
		playback.close();
		clock.installed.close();
	}
});

// Holes keep coverage short of the floor while the max delay parks the read loop before it reaches the
// finish, so startup has to learn of it from the subscription.
it("buffered video starts on a finished track whose holes park it at the max delay, and ends", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true, 1000);
	if (!playback.track) throw new Error("missing video track");
	try {
		const first = hooks.createEmpty(playback.track, 0n);
		first.writeFrame(legacyFrame(Duration.micros(0)));
		first.finish();
		// Group 1 never arrives.
		const second = hooks.createEmpty(playback.track, 2n);
		second.writeFrame(legacyFrame(Duration.micros(2_000_000)));
		second.finish();
		await clock.advance(100);
		expect(playback.sync.playing.peek()).toBe(false);

		playback.track.finish();
		await clock.advance(0);
		expect(playback.sync.playing.peek()).toBe(true);
		for (let i = 0; i < 40; i++) await clock.advance(100);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(2_000_000);
		expect(playback.decoder.out.ended.peek()).toBe(true);
	} finally {
		playback.close();
		clock.installed.close();
	}
});

for (const kind of ["legacy", "cmaf"] as const) {
	it(`${kind} bounds startup across disconnected ranges, then starts on the retained timeline`, async () => {
		const clock = manualAt(0);
		const reads: Read[] = [];
		const playback = await guardedPlayback(kind, reads, [], false, 1000);
		const audio = new Signal<{ start: Duration; end: Duration } | null>(null);
		const remove = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: audio });
		const reset = spyOn(playback.sync, "reset");
		try {
			playback.enabled.set(false);
			await waitFor(playback.decoder.out.stalled, (value) => value === false);
			for (let group = 0n; group < 10n; group++) {
				if (group) reads.push(gap);
				reads.push(
					sample(group, Number(group) * 100_000),
					sample(group, Number(group) * 100_000 + 40_000, false),
				);
			}
			playback.enabled.set(true);
			await clock.advance(0);
			// Three received 40ms spans cover the 100ms floor; their holes count for nothing, while
			// only MAX_DECODED (4) pictures decode ahead and the rest wait encoded.
			expect(playback.decoder.out.stats.peek()?.frames).toBe(6);
			expect(playback.decoder.out.stats.peek()?.arrival?.timestamp).toEqual(Duration.millis(240));
			expect(playback.submitted).toEqual([0, 40_000, 100_000, 140_000]);
			expect(playback.sync.playing.peek()).toBe(false);
			expect(reset).not.toHaveBeenCalled();
			audio.set({ start: Duration.millis(0), end: Duration.millis(100) });
			await clock.advance(0);
			expect(playback.sync.playing.peek()).toBe(true);
			// Frame 0 presented at t=0, freeing one decoded slot immediately; the rest decode as time moves.
			expect(playback.submitted).toEqual([0, 40_000, 100_000, 140_000, 200_000]);
			await clock.advance(1000);
			expect(playback.submitted).toHaveLength(20);
			expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(940));
			expect(reset).not.toHaveBeenCalled();
		} finally {
			remove.close();
			reset.mockRestore();
			playback.close();
			clock.installed.close();
		}
	});
}

// Single-picture groups split by holes never build a received span, so coverage alone never stops
// startup decoding. Parked pictures must stay within the max delay of the opening one instead.
for (const kind of ["legacy", "cmaf"] as const) {
	it(`${kind} bounds startup pictures by the max delay when holes keep coverage empty`, async () => {
		const clock = manualAt(0);
		const reads: Read[] = [];
		for (let group = 0n; group < 64n; group++) {
			if (group) reads.push(gap);
			reads.push(sample(group * 2n, Number(group) * 40_000));
		}
		const playback = await guardedPlayback(kind, reads, [], false, 1000);
		const remove = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: new Signal(null) });
		try {
			await clock.advance(0);
			// The 1100ms max delay bounds encoded startup ingestion through the first picture past it,
			// while decoded VideoFrames stay capped at MAX_DECODED (4).
			expect(playback.decoder.out.stats.peek()?.frames).toBe(29);
			expect(playback.decoder.out.stats.peek()?.arrival?.timestamp).toEqual(Duration.millis(1120));
			expect(playback.submitted).toHaveLength(4);
			expect(playback.sync.playing.peek()).toBe(false);
		} finally {
			remove.close();
			playback.close();
			clock.installed.close();
		}
	});
}

it("bounds startup decoding while another track is missing and releases it on close", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true, 1000);
	const remove = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: new Signal(null) });
	if (!playback.track) throw new Error("missing video track");
	const group = hooks.appendEmpty(playback.track, Moq.Time.Timestamp.fromMillis(0));
	try {
		for (let i = 0; i < 20; i++) group.writeFrame(legacyFrame(Duration.micros(i * 40_000)));
		await clock.advance(1000);
		expect(playback.submitted).toEqual([0, 40_000, 80_000, 120_000]);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(0);
		playback.close();
		await waitFor(
			() => playback.pictures,
			(value) => value.every((picture) => picture.closed),
		);
		expect(playback.pictures.every((frame) => frame.closed)).toBe(true);
	} finally {
		remove.close();
		group.finish();
		playback.close();
		clock.installed.close();
	}
});

// Resuming only once the held floor has played out would leave no decoded lookahead.
it("resumes decoding the moment shared startup releases", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true, 1000);
	const audio = new Signal<{ start: Duration; end: Duration } | null>(null);
	const remove = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: audio });
	if (!playback.track) throw new Error("missing video track");
	const group = hooks.appendEmpty(playback.track, Moq.Time.Timestamp.fromMillis(0));
	try {
		for (let i = 0; i < 8; i++) group.writeFrame(legacyFrame(Duration.micros(i * 40_000)));
		await clock.advance(0);
		expect(playback.submitted).toEqual([0, 40_000, 80_000, 120_000]);
		audio.set({ start: Duration.millis(0), end: Duration.millis(100) });
		await clock.advance(0);
		// Startup release immediately presents frame 0 and decodes the next queued frame, without
		// waiting for the whole floor to play out or decoding past MAX_DECODED parked pictures.
		expect(playback.submitted).toEqual([0, 40_000, 80_000, 120_000, 160_000]);
		expect(playback.decoder.out.stats.peek()?.frames).toBe(8);
	} finally {
		remove.close();
		group.finish();
		playback.close();
		clock.installed.close();
	}
});

it("refills the video floor after a discontinuity instead of waiting on the previous poster timestamp", async () => {
	const clock = manualAt(0);
	const reads: Read[] = [
		sample(0n, 0),
		sample(0n, 100_000),
		marker(0n, 100_000),
		sample(1n, 1_000_000),
		sample(1n, 1_100_000),
	];
	const playback = await guardedPlayback("legacy", reads, [], false, 1000);
	try {
		await clock.advance(100);
		await clock.advance(100);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBeGreaterThanOrEqual(1_000_000);
	} finally {
		playback.close();
		clock.installed.close();
	}
});

it("continues filling when the shared floor rises while video waits on audio", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [], true, 1000);
	const audio = new Signal<{ start: Duration; end: Duration } | null>(null);
	const remove = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: audio });
	if (!playback.track) throw new Error("missing video track");
	const group = hooks.appendEmpty(playback.track, Moq.Time.Timestamp.fromMillis(0));
	try {
		for (let i = 0; i < 7; i++) group.writeFrame(legacyFrame(Duration.micros(i * 40_000)));
		await clock.advance(0);
		expect(playback.submitted).toEqual([0, 40_000, 80_000, 120_000]);
		playback.delay.set(Duration.millis(200));
		audio.set({ start: Duration.millis(0), end: Duration.millis(200) });
		await clock.advance(240);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBeGreaterThanOrEqual(200_000);
	} finally {
		remove.close();
		group.finish();
		playback.close();
		clock.installed.close();
	}
});

it("keeps feeding a decoder that has not output its first picture yet", async () => {
	const clock = manualAt(0);
	const playback = await guardedPlayback("legacy", [], [0, 40_000, 80_000, 120_000], true, 1000);
	if (!playback.track) throw new Error("missing video track");
	const group = hooks.appendEmpty(playback.track, Moq.Time.Timestamp.fromMillis(0));
	try {
		for (let i = 0; i < 5; i++) group.writeFrame(legacyFrame(Duration.micros(i * 40_000)));
		await clock.advance(160);
		expect(playback.decoder.out.frame.peek()?.timestamp).toBe(160_000);
	} finally {
		group.finish();
		playback.close();
		clock.installed.close();
	}
});

for (const kind of ["legacy", "cmaf"] as const) {
	it(`cancels a ${kind} startup wait on disable and can enable a fresh decoder`, async () => {
		const clock = manualAt(0);
		const playback = await guardedPlayback(kind, [sample(0n, 0), sample(0n, 100_000)], [0, 100_000], false, 1000);
		const other = new Signal<{ start: Duration; end: Duration } | null>(null);
		const remove = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: other });
		try {
			playback.release();
			// Releasing the held output should leave startup parked at the poster.
			await clock.advance(0);
			expect(playback.sync.playing.peek()).toBe(false);
			expect(playback.decoder.out.frame.peek()?.timestamp).toBe(0);
			playback.enabled.set(false);
			await waitFor(() => playback.closed.has(0), Boolean);
			const poster = playback.decoder.out.frame.peek() as unknown as Picture;
			expect(playback.pictures.filter((frame) => !frame.closed)).toEqual([poster]);
			const codecs = playback.codecs.peek();
			playback.enabled.set(true);
			await waitFor(playback.codecs, (value) => value === codecs + 1);
			expect(playback.codecs.peek()).toBe(codecs + 1);
			// A late output from the cancelled codec must not replace the retained poster.
			playback.emit(900_000, 0);
			// Output from the retired codec should leave the poster unchanged.
			await yieldNow();
			expect(playback.decoder.out.frame.peek()?.timestamp).toBe(0);
			playback.close();
			await waitFor(
				() => playback.pictures,
				(value) => value.every((picture) => picture.closed),
			);
			expect(playback.pictures.filter((frame) => !frame.closed)).toEqual([]);
		} finally {
			remove.close();
			playback.close();
			clock.installed.close();
		}
	});
}

describe("live decode-ahead backpressure", () => {
	it("bounds live unclosed VideoFrames when audio raises the shared playout delay", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		// 60fps video while audio pushes the shared Sync delay to 300ms (18+ frames ahead of playout).
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(300) });
		// Count distinct unclosed frame timestamps (clones of the currently displayed frame share one GPU surface).
		let peakSurfaces = 0;
		const sampleOpen = () => {
			peakSurfaces = Math.max(
				peakSurfaces,
				new Set(playback.pictures.filter((p) => !p.closed).map((p) => p.timestamp)).size,
			);
		};
		try {
			const stepMs = 16;
			// Feed 30 frames (480ms) in real time; every frame should be ingested on arrival while live
			// VideoFrames stay bounded to MAX_DECODED (4) parked + 1 displayed.
			for (let i = 0; i < 30; i++) {
				feeds.push(0, sample(0n, i * stepMs * 1000, i === 0));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === i + 1,
				);
				sampleOpen();
				// Before frame 0 is due (300ms), only 4 frames have been submitted to WebCodecs.
				if (i === 15) expect(playback.submitted).toHaveLength(4);
				await clock.advance(stepMs);
				sampleOpen();
			}
			// Drain the remaining 300ms delay so every received picture renders in order.
			for (let i = 0; i < 25; i++) {
				await clock.advance(stepMs);
				sampleOpen();
			}
			expect(playback.submitted).toHaveLength(30);
			expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(29 * stepMs));
			// At most 4 parked + 1 displayed distinct GPU surfaces open at any point (well below hardware pool limits).
			expect(peakSurfaces).toBeLessThanOrEqual(5);
		} finally {
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("keeps feeding a reordering codec whose DPB holds frames before output", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		// Hold the first 3 frames inside the codec (simulating 3-frame B-frame reorder depth) before
		// emitting output on the 4th frame.
		const playback = await guardedPlayback("legacy", [], [0, 16_000, 32_000], false, 0, {
			feeds,
			initial: Duration.millis(300),
		});
		try {
			for (let i = 0; i < 8; i++) feeds.push(0, sample(0n, i * 16_000, i === 0));
			await waitFor(
				() => playback.submitted.length,
				(count) => count >= 4,
			);
			await yieldNow();
			// All 4 frames were fed to satisfy the reorder depth; once those 4 emit and park, frames
			// 4..7 wait encoded rather than overflowing MAX_DECODED.
			expect(playback.submitted).toEqual([0, 16_000, 32_000, 48_000]);
			expect(playback.decoder.out.stats.peek()?.frames).toBe(8);
		} finally {
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("respects async decodeQueueSize and wakes on dequeue events", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(300) });
		// Replace the mock VideoDecoder on a fresh rendition with one that queues chunks asynchronously
		// and exposes WebCodecs's decodeQueueSize + dequeue EventTarget contract.
		const PrevDecoder = globalThis.VideoDecoder;
		const queued: Array<() => void> = [];
		const asyncSubmitted: number[] = [];
		const listeners = new Set<() => void>();
		class AsyncCodec {
			static isConfigSupported = PrevDecoder.isConfigSupported;
			state = "unconfigured";
			decodeQueueSize = 0;
			readonly #callbacks: VideoDecoderInit;
			constructor(callbacks: VideoDecoderInit) {
				this.#callbacks = callbacks;
			}
			configure() {
				this.state = "configured";
			}
			addEventListener(type: string, fn: () => void) {
				if (type === "dequeue") listeners.add(fn);
			}
			removeEventListener(type: string, fn: () => void) {
				if (type === "dequeue") listeners.delete(fn);
			}
			decode(chunk: EncodedVideoChunk) {
				asyncSubmitted.push(chunk.timestamp);
				this.decodeQueueSize++;
				queued.push(() => {
					this.decodeQueueSize--;
					// Simulate DPB ingestion without emitting output yet (like B-frame reorder).
					for (const fn of listeners) fn();
					void this.#callbacks.output;
				});
			}
			flush() {
				return Promise.resolve();
			}
			reset() {
				queued.length = 0;
				this.decodeQueueSize = 0;
				this.state = "unconfigured";
			}
			close() {
				this.state = "closed";
			}
		}
		const globals = stubGlobals({ VideoDecoder: AsyncCodec });
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);
			// Wait for the new rendition's reader to start (feeds index 1).
			for (let i = 0; i < 6; i++) feeds.push(1, sample(0n, i * 16_000, i === 0));
			await waitFor(
				() => asyncSubmitted.length,
				(count) => count === 4,
			);
			await yieldNow();
			// Burst stopped at MAX_DECODED (4) while decodeQueueSize === 4.
			expect(asyncSubmitted).toEqual([0, 16_000, 32_000, 48_000]);
			// Two frames wait on a codec that has shown nothing for the four it holds.
			await waitFor(playback.decoder.cause, (value) => value === "decoder");
			// Dequeuing one chunk wakes the decode loop to submit the 5th chunk.
			queued.shift()?.();
			await waitFor(
				() => asyncSubmitted.length,
				(count) => count === 5,
			);
			expect(asyncSubmitted).toEqual([0, 16_000, 32_000, 48_000, 64_000]);
			// Once it takes everything that arrived, only the network can supply more.
			for (let i = 0; i < 5; i++) queued.shift()?.();
			await waitFor(playback.decoder.cause, (value) => value === "network");
		} finally {
			globals[Symbol.dispose]();
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("wakes a full encoded queue once the playhead makes it trailing under saturated decodeQueueSize", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(300) });
		const PrevDecoder = globalThis.VideoDecoder;
		const asyncSubmitted: number[] = [];
		class StalledCodec {
			static isConfigSupported = PrevDecoder.isConfigSupported;
			state = "unconfigured";
			decodeQueueSize = 0;
			configure() {
				this.state = "configured";
			}
			addEventListener() {}
			removeEventListener() {}
			decode(chunk: EncodedVideoChunk) {
				asyncSubmitted.push(chunk.timestamp);
				// Never dequeues or emits output: decodeQueueSize stays at MAX_DECODED with #parked === 0.
				this.decodeQueueSize++;
			}
			flush() {
				return Promise.resolve();
			}
			reset() {
				this.decodeQueueSize = 0;
				this.state = "unconfigured";
			}
			close() {
				this.state = "closed";
			}
		}
		const globals = stubGlobals({ VideoDecoder: StalledCodec });
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);

			// Fill decodeQueueSize to MAX_DECODED (4).
			for (let i = 0; i < 4; i++) feeds.push(1, sample(0n, i * 16_000, i === 0));
			await waitFor(
				() => asyncSubmitted.length,
				(count) => count === 4,
			);
			// Fill #queue past half of QUEUE_BYTES (24 MiB) before #trailing() becomes true:
			// frame 4 (13 MiB) enters #queue, frame 5 (13 MiB) parks on #waitForDequeue because
			// #queueBytes + frameBytes > QUEUE_BYTES while sync.now() (0) <= head (64ms) + maxDelay (300ms).
			const large = new Uint8Array(13 * 1024 * 1024);
			feeds.push(1, sample(1n, 64_000, true, large));
			feeds.push(1, sample(2n, 80_000, true, new Uint8Array(13 * 1024 * 1024)));
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 5,
			);
			await yieldNow();
			expect(playback.decoder.out.stats.peek()?.frames).toBe(5);

			// Advance wall clock past delay (300ms) + head (64ms) + maxDelay (300ms) = 664ms.
			// Without a staleness wakeup, #waitForDequeue stays parked forever even though #trailing() is now true.
			await clock.advance(700);
			await yieldNow();
			expect(playback.decoder.out.stats.peek()?.frames).toBe(6);
		} finally {
			globals[Symbol.dispose]();
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("discards queued encoded frames on a timeline break and decodes the new keyframe", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(300) });
		try {
			// Fill MAX_DECODED (4) parked pictures plus 4 more queued encoded frames, then declare end
			// and start a new encoder in group 1.
			for (let i = 0; i < 8; i++) feeds.push(0, sample(0n, i * 20_000, i === 0));
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 8,
			);
			expect(playback.submitted).toEqual([0, 20_000, 40_000, 60_000]);
			feeds.push(0, marker(0n, 160_000), sample(1n, 0, true));
			await waitFor(
				() => playback.resets,
				(count) => count === 1,
			);
			// The 4 obsolete queued frames (80..140ms) were discarded; group 1's keyframe reset and decoded.
			expect(playback.submitted).toEqual([0, 20_000, 40_000, 60_000, 0]);
		} finally {
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("skips superseded live GOPs to the newest keyframe at or before now without resetting the codec", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		// delay 500ms keeps the first 4 frames (0..150ms) parked until wall t=500ms.
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(500) });
		try {
			// Deliver 6 frames of GOP 0 (0..250ms) at their real-time timestamps so reference stays 0.
			for (let i = 0; i < 6; i++) {
				if (i > 0) await clock.advance(50);
				feeds.push(0, sample(0n, i * 50_000, i === 0));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === i + 1,
				);
			}
			// At t=250ms, sync.now() === 0; 0..150ms are parked (MAX_DECODED=4) and 200..250ms wait in #queue.
			expect(playback.submitted).toEqual([0, 50_000, 100_000, 150_000]);

			// Keep the codec blocked on its 4 parked frames while GOP 1 (300..350ms), GOP 2 (400..450ms),
			// and GOP 3 (475..490ms) arrive at their real-time timestamps before t=500ms (still no skip
			// while sync.now() === 0).
			await clock.advance(50); // t=300ms
			feeds.push(0, sample(1n, 300_000, true));
			await clock.advance(50); // t=350ms
			feeds.push(0, sample(1n, 350_000, false));
			await clock.advance(50); // t=400ms
			feeds.push(0, sample(2n, 400_000, true));
			await clock.advance(50); // t=450ms
			feeds.push(0, sample(2n, 450_000, false));
			await clock.advance(25); // t=475ms
			feeds.push(0, sample(3n, 475_000, true));
			await clock.advance(15); // t=490ms
			feeds.push(0, sample(3n, 490_000, false));
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 12,
			);
			expect(playback.submitted).toEqual([0, 50_000, 100_000, 150_000]);

			// Simulate a main-thread freeze: jump wall clock from t=490ms to t=1450ms (sync.now() === 950ms).
			// Head 200ms trails by 750ms > 500ms maxDelay; skip before submit lands on GOP 3 (475ms),
			// the newest queued keyframe <= 950ms, without submitting 200, 250, 300, 350, 400, or 450ms.
			clock.jump(960);
			await clock.advance(0);
			await waitFor(
				() => playback.submitted.includes(490_000),
				(ok) => ok,
			);
			expect(playback.submitted).toEqual([0, 50_000, 100_000, 150_000, 475_000, 490_000]);
			expect(playback.resets).toBe(0);

			// Subsequent on-time live frames present normally without any decoder reset.
			feeds.push(0, sample(4n, 1_450_000, true));
			await clock.advance(500);
			await waitFor(
				() => playback.decoder.out.timestamp.peek()?.asMicros(),
				(ts) => ts === 1_450_000,
			);
			expect(playback.resets).toBe(0);
		} finally {
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	// Installs a VideoDecoder that stalls chunks in `decodeQueueSize` until drained by the test.
	function installStalledCodec(pictures: Picture[], immediate = new Set<number>()) {
		const PrevDecoder = globalThis.VideoDecoder;
		const queued: Array<() => void> = [];
		const submitted: number[] = [];
		let resets = 0;
		let failCodec: ((error: DOMException) => void) | undefined;
		const listeners = new Set<() => void>();
		class StalledCodec {
			static isConfigSupported = PrevDecoder.isConfigSupported;
			state = "unconfigured";
			decodeQueueSize = 0;
			readonly #callbacks: VideoDecoderInit;
			constructor(callbacks: VideoDecoderInit) {
				this.#callbacks = callbacks;
				failCodec = (error) => callbacks.error?.(error);
			}
			configure() {
				this.state = "configured";
			}
			addEventListener(type: string, fn: () => void) {
				if (type === "dequeue") listeners.add(fn);
			}
			removeEventListener(type: string, fn: () => void) {
				if (type === "dequeue") listeners.delete(fn);
			}
			decode(chunk: EncodedVideoChunk) {
				submitted.push(chunk.timestamp);
				const ts = chunk.timestamp;
				if (immediate.has(ts)) {
					void this.#callbacks.output(new Picture(ts, pictures) as unknown as VideoFrame);
					return;
				}
				this.decodeQueueSize++;
				queued.push(() => {
					this.decodeQueueSize--;
					for (const fn of listeners) fn();
					void this.#callbacks.output(new Picture(ts, pictures) as unknown as VideoFrame);
				});
			}
			fail(error: DOMException) {
				this.#callbacks.error?.(error);
			}
			flush() {
				return Promise.resolve();
			}
			reset() {
				resets++;
				queued.length = 0;
				this.decodeQueueSize = 0;
				this.state = "unconfigured";
			}
			close() {
				this.state = "closed";
			}
		}
		const globals = stubGlobals({ VideoDecoder: StalledCodec });
		return {
			submitted,
			fail(error: DOMException) {
				failCodec?.(error);
			},
			get resets() {
				return resets;
			},
			async drain() {
				while (queued.length > 0) {
					queued.shift()?.();
					await yieldNow();
				}
			},
			restore() {
				globals[Symbol.dispose]();
			},
		};
	}

	it("bounds the live queue on keyframe enqueue while blocked at MAX_DECODED and reconciles buffered ranges", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(200) });
		const codec = installStalledCodec(playback.pictures);
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);

			// Deliver GOP 0 (0..250ms) at real-time timestamps so reference stays 0.
			// Frames 0..150ms stall inside decodeQueueSize === MAX_DECODED (4); 200..250ms wait in #queue.
			for (let i = 0; i < 6; i++) {
				if (i > 0) await clock.advance(50);
				feeds.push(1, sample(0n, i * 50_000, i === 0));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === i + 1,
				);
			}
			expect(codec.submitted).toEqual([0, 50_000, 100_000, 150_000]);

			// Advance wall clock to t=1200ms (sync.now() === 1000ms) while the codec stays blocked at MAX_DECODED.
			await clock.advance(950);
			// Enqueue GOP 1 (400..450ms), GOP 2 (800..850ms), and GOP 3 (1200..1250ms) while still blocked.
			feeds.push(
				1,
				sample(1n, 400_000, true),
				sample(1n, 450_000, false),
				sample(2n, 800_000, true),
				sample(2n, 850_000, false),
				sample(3n, 1_200_000, true),
				sample(3n, 1_250_000, false),
			);
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 12,
			);
			await yieldNow();

			// Buffered ranges must not report the skipped span (150ms..800ms) as decoded.
			const ranges = playback.decoder.out.buffered.peek();
			for (const range of ranges) {
				expect(range.start.asMicros() <= 150_000 && range.end.asMicros() > 150_000).toBe(false);
				expect(range.start.asMicros() < 800_000 && range.end.asMicros() >= 800_000).toBe(false);
			}
			expect(ranges.some((r) => r.start.asMicros() === 800_000 && r.end.asMicros() === 1_250_000)).toBe(true);

			// Unblock the codec: only GOP 2 (800..850ms, newest keyframe <= 1000ms) and GOP 3 remain queued.
			await codec.drain();
			await waitFor(
				() => codec.submitted.length,
				(count) => count === 8,
			);
			expect(codec.submitted).toEqual([0, 50_000, 100_000, 150_000, 800_000, 850_000, 1_200_000, 1_250_000]);
			expect(codec.resets).toBe(0);
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it.each([1, 2])("keeps playable open-GOP pictures across the soft limit with %i queued GOPs", async (groups) => {
		using clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(200) });
		const codec = installStalledCodec(playback.pictures);
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);
			for (let i = 0; i < 4; i++) {
				if (i > 0) await clock.advance(50);
				feeds.push(1, sample(0n, i * 50_000, i === 0));
				await waitFor(
					() => codec.submitted.length,
					(count) => count === i + 1,
				);
			}
			// The first GOP is already in the codec. Crossing the soft frame limit
			// (1224 at this delay) loses no reference, even with another keyframe ahead.
			feeds.push(1, sample(1n, 400_000), sample(1n, 350_000, false));
			for (let i = 1; i <= 1300; i++) {
				const second = groups === 2 && i >= 1000;
				feeds.push(1, sample(second ? 2n : 1n, 400_000 + i, second && i === 1000));
			}
			await waitFor(
				() => playback.decoder.out.stats.peek()?.bytes,
				(bytes) => bytes === 1306,
			);
			await codec.drain();
			expect(codec.submitted.slice(4, 6)).toEqual([400_000, 350_000]);
			// Bring the last picture due without making the head stale.
			await clock.advance(200);
			await codec.drain();
			expect(codec.submitted).toHaveLength(1306);
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
		}
	});

	it("drops old complete GOPs while retaining a bounded newest GOP", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(200) });
		const codec = installStalledCodec(playback.pictures);
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);
			for (let i = 0; i < 6; i++) {
				if (i > 0) await clock.advance(50);
				feeds.push(1, sample(0n, i * 50_000, i === 0));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === i + 1,
				);
			}
			expect(codec.submitted).toEqual([0, 50_000, 100_000, 150_000]);
			feeds.push(1, sample(1n, 400_000, true), sample(1n, 450_000, false));
			feeds.push(1, sample(2n, 800_000, true), sample(2n, 850_000, false));
			const burst = 1_300;
			for (let i = 0; i < burst; i++) feeds.push(1, sample(2n, 1_000_000 + i * 10_000, false));
			await waitFor(
				() => playback.decoder.out.stats.peek()?.bytes,
				(bytes) => (bytes ?? 0) >= burst + 4,
			);
			expect(codec.submitted).toHaveLength(4);
			await codec.drain();
			await waitFor(
				() => codec.submitted.includes(800_000),
				(ok) => ok,
			);
			expect(codec.submitted.length).toBeGreaterThan(1_224);
			expect(codec.submitted).not.toContain(400_000);
			expect(codec.submitted.at(-1)).toBeGreaterThan(13_000_000);
			expect(codec.resets).toBe(0);
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("keeps a long live GOP after its keyframe leaves the queue", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(200) });
		const codec = installStalledCodec(playback.pictures);
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);
			for (let i = 0; i < 6; i++) {
				if (i > 0) await clock.advance(50);
				feeds.push(1, sample(0n, i * 50_000, i === 0));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === i + 1,
				);
			}
			expect(codec.submitted).toEqual([0, 50_000, 100_000, 150_000]);
			const burst = 1_300;
			for (let i = 0; i < burst; i++) feeds.push(1, sample(0n, 300_000 + i * 10_000, false));
			await waitFor(
				() => playback.decoder.out.stats.peek()?.bytes,
				(bytes) => (bytes ?? 0) >= burst + 6,
			);
			expect(codec.submitted).toHaveLength(4);
			await codec.drain();
			await waitFor(
				() => codec.submitted.at(-1),
				(timestamp) => (timestamp ?? 0) > 12_000_000,
			);
			expect(codec.submitted.length).toBeGreaterThan(1_224);
			expect(playback.decoder.out.error.peek()).toBeUndefined();
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it.each([
		["bytes", 0],
		["bytes", 1],
		["frames", 0],
		["frames", 1],
	] as const)("bounds queued deltas without a keyframe by %s at deadline + %i ms", async (limit, past) => {
		using clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(200) });
		const codec = installStalledCodec(playback.pictures);
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);
			for (let i = 0; i < 6; i++) {
				if (i > 0) await clock.advance(50);
				feeds.push(1, sample(0n, i * 50_000, i === 0));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === i + 1,
				);
			}
			expect(codec.submitted).toEqual([0, 50_000, 100_000, 150_000]);

			// The 200 ms head remains playable through a playhead of 400 ms. The
			// burst sits behind the playhead so its arrivals cannot move the clock.
			await clock.advance(350 + past);
			expect(playback.sync.now()).toEqual(Duration.millis(400 + past));
			// One-byte LOC views pin the entire backing allocation. Tiny standalone deltas
			// hit the hard frame count instead, even after the keyframe left the queue.
			const burst = limit === "bytes" ? 12 : 2400;
			for (let i = 0; i < burst; i++) {
				const view = new Uint8Array(limit === "bytes" ? 2 * 1024 * 1024 : 1).subarray(0, 1);
				feeds.push(1, sample(0n, 300_000 + i, false, view));
			}
			await clock.advance(0);
			// At the deadline, leave the overflow upstream. Only 11 backing buffers
			// fit alongside metadata, or 2400 small frames including the two deltas.
			const capacity = limit === "bytes" ? 6 + 11 : 4 + 2400;
			expect(playback.decoder.out.stats.peek()?.bytes).toBe(past ? burst + 6 : capacity);
			await codec.drain();
			expect(playback.decoder.out.stats.peek()?.bytes).toBe(burst + 6);
			expect(codec.submitted).toHaveLength(past ? 4 : burst + 6);
			expect(playback.decoder.out.error.peek()).toBeUndefined();
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
		}
	});

	it("preserves a full fixed delay of live video beyond the byte limit", async () => {
		using clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.secs(10) });
		try {
			// Ten seconds at 24 Mbps. The decoder parks four pictures while the remaining
			// GOPs arrive at real time, before even the opening picture is due.
			const timestamps = Array.from({ length: 100 }, (_, i) => i * 100_000);
			for (const [i, timestamp] of timestamps.entries()) {
				feeds.push(0, sample(BigInt(Math.floor(i / 20)), timestamp, i % 20 === 0, 300_000));
				await clock.advance(100);
			}
			expect(playback.submitted.slice(0, 4)).toEqual(timestamps.slice(0, 4));
			for (let i = 0; i < 100; i++) await clock.advance(100);
			expect(playback.submitted).toEqual(timestamps);
			expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(9900));
		} finally {
			feeds.close();
			playback.close();
		}
	});

	it.each([
		// At 24 Mbps the consumer can hold the rest of the 10 s startup floor.
		["delay", 300_000, 101],
		// At 1 MiB per frame, four pictures park, 23 fit alongside their metadata
		// in 24 MiB, one waits for room and 32 fill the consumer's 32 MiB.
		["capacity", 1024 * 1024, 4 + 23 + 1 + 32],
	] as const)("fills to %s from upstream during buffered startup beyond the byte limit", async (_, bytes, count) => {
		using clock = manualAt(0);
		const playback = await guardedPlayback("legacy", [], [], true, 1000, { initial: Duration.secs(10) });
		const track = defined(playback.track);
		try {
			// The consumer keeps buffering while the decoder queue is full.
			const timestamps = Array.from({ length: count }, (_, i) => i * 100_000);
			let group: Moq.Group.Producer | undefined;
			for (const [i, timestamp] of timestamps.entries()) {
				const frame = legacyFrame(Duration.micros(timestamp), bytes);
				if (i % 20 === 0) {
					group?.finish();
					group = track.appendGroup(frame);
				} else defined(group).writeFrame(frame);
				await clock.advance(100);
				if (i === count - 2) expect(playback.sync.playing.peek()).toBe(false);
			}
			expect(playback.sync.playing.peek()).toBe(true);
			await clock.advance(10_000);
			expect(playback.submitted).toEqual(timestamps);
			expect(playback.decoder.out.timestamp.peek()?.asMicros()).toBe(timestamps.at(-1));
		} finally {
			playback.close();
		}
	});

	it("reaches a malformed frame behind a full decoder queue during buffered startup", async () => {
		using clock = manualAt(0);
		const playback = await guardedPlayback("legacy", [], [], true, 1000, { initial: Duration.secs(10) });
		const group = hooks.createEmpty(defined(playback.track), 0n);
		try {
			// Four parked pictures, 83 queued, one held read and two more in the consumer.
			for (let i = 0; i < 90; i++) {
				group.writeFrame(legacyFrame(Duration.millis(i * 100), 300_000));
				await clock.advance(100);
			}
			expect(playback.sync.playing.peek()).toBe(false);
			expect(playback.submitted).toHaveLength(4);

			// A truncated timestamp in this still-open group prevents reaching the 10 s floor.
			group.writeFrame({ payload: new Uint8Array([0x80]), timestamp: Moq.Time.Timestamp.fromMillis(9000) });
			await clock.advance(0);
			expect(playback.decoder.out.error.peek()).toBeUndefined();
			await clock.advance(200);
			expect(playback.decoder.out.error.peek()?.message).toContain("buffer too short");
		} finally {
			group.finish();
			playback.close();
		}
	});

	it("keeps future pictures when a 500 ms hitch drains the parked video at the byte limit", async () => {
		using clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.secs(10) });
		const timestamps = Array.from({ length: 100 }, (_, i) => i * 100_000);
		const immediate = new Set(timestamps);
		const codec = installStalledCodec(playback.pictures, immediate);
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);
			for (const [i, timestamp] of timestamps.entries()) {
				feeds.push(1, sample(BigInt(Math.floor(i / 20)), timestamp, i % 20 === 0, 300_000));
				await clock.advance(100);
			}

			// The first picture is due. The next four are parked until the hitch releases
			// them together, and the codec holds their replacements in decodeQueueSize.
			expect(codec.submitted).toEqual(timestamps.slice(0, 5));
			for (const timestamp of timestamps.slice(5, 9)) immediate.delete(timestamp);
			clock.jump(500);
			await clock.advance(0);
			expect(codec.submitted).toEqual(timestamps.slice(0, 9));
			await codec.drain();
			await clock.advance(9500);
			expect(codec.submitted).toEqual(timestamps);
			expect(playback.decoder.out.timestamp.peek()).toEqual(Duration.millis(9900));
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
		}
	});

	it.each([0, 30_000])("keeps the next playable frame across a burst with %i ms lookahead", async (lookahead) => {
		using clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, lookahead, {
			feeds,
			initial: Duration.millis(100),
		});
		const codec = installStalledCodec(playback.pictures, new Set([0]));
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);
			// Four pictures park in the decoder. A shared transport chunk counts once.
			// With explicit lookahead, even distinct buffers must wait for space.
			const shared = new Uint8Array(1024 * 1024);
			for (let i = 0; i < 36; i++) {
				const data = lookahead ? new Uint8Array(shared.length) : shared;
				feeds.push(1, sample(0n, i * 25_000, i === 0, data.subarray(0, 4096)));
			}
			await clock.advance(0);
			expect(codec.submitted).toHaveLength(5);
			await clock.advance(1000);
			await codec.drain();
			expect(codec.submitted).toEqual(Array.from({ length: 36 }, (_, i) => i * 25_000));
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
		}
	});

	it("keeps a truncated-tail recovery barrier across codec restart", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(200) });
		const codec = installStalledCodec(playback.pictures);
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);
			for (let i = 0; i < 6; i++) {
				if (i > 0) await clock.advance(50);
				feeds.push(1, sample(0n, i * 50_000, i === 0));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === i + 1,
				);
			}
			feeds.push(1, sample(1n, 400_000, true), sample(1n, 450_000, false));
			feeds.push(1, sample(2n, 800_000, true), sample(2n, 850_000, false));
			for (let i = 0; i < 100; i++) feeds.push(1, sample(2n, 1_000_000 + i * 10_000, false, 300_000));
			await waitFor(
				() => playback.decoder.out.stats.peek()?.bytes,
				(bytes) => (bytes ?? 0) >= 100 * 300_000,
			);
			const accepted = playback.decoder.out.stats.peek()?.frames;
			codec.fail(new DOMException("decoder restart", "EncodingError"));
			await yieldNow();
			feeds.push(1, sample(3n, 14_000_000, false));
			await yieldNow();
			expect(playback.decoder.out.stats.peek()?.frames).toBe(accepted);
			feeds.push(1, sample(4n, 15_000_000, true));
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(frames) => frames === (accepted ?? 0) + 1,
			);
			expect(
				playback.decoder.out.buffered
					.peek()
					.some((range) => range.start.lt(Duration.millis(12_000)) && range.end.ge(Duration.millis(15_000))),
			).toBe(false);
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("lands on the newest keyframe at or before now, or the earliest after now, when lookahead queues future GOPs", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		// delay 500ms + lookahead 1000ms => maxDelay 1500ms.
		const playback = await guardedPlayback("legacy", [], [], false, 1000, { feeds, initial: Duration.millis(500) });
		const codec = installStalledCodec(playback.pictures, new Set([0]));
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);

			// Fill the 500ms startup floor: 0 emits and starts playback, 250..1000ms stall at MAX_DECODED (4),
			// and 1250ms (delta) waits at the head of #queue.
			for (let i = 0; i < 6; i++) feeds.push(1, sample(0n, i * 250_000, i === 0));
			await waitFor(
				() => playback.sync.now(),
				(now) => now !== undefined,
			);
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 6,
			);
			expect(codec.submitted).toEqual([0, 250_000, 500_000, 750_000, 1_000_000]);

			// Advance wall clock while the codec remains stalled, queueing both in-window GOPs (2000ms, 2500ms)
			// and future GOPs (3200ms, 3400ms) within lookahead.
			await clock.advance(1000); // sync.now() === 1000ms
			feeds.push(1, sample(1n, 2_000_000, true), sample(1n, 2_250_000, false));
			await clock.advance(1000); // sync.now() === 2000ms
			feeds.push(
				1,
				sample(2n, 2_500_000, true),
				sample(2n, 2_750_000, false),
				sample(3n, 3_200_000, true),
				sample(3n, 3_400_000, false),
			);
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 12,
			);

			// Advance to sync.now() === 2900ms: head 1250ms trails by 1650ms > 1500ms maxDelay.
			// Unblock the codec: skip must land on 2500ms (newest keyframe <= 2900ms), NOT 3200ms (future).
			await clock.advance(900);
			await codec.drain();
			await waitFor(
				() => codec.submitted.includes(2_500_000),
				(ok) => ok,
			);
			expect(codec.submitted).not.toContain(1_250_000);
			expect(codec.submitted).not.toContain(2_000_000);
			expect(codec.submitted).not.toContain(2_250_000);
			expect(codec.submitted[5]).toBe(2_500_000);
			expect(codec.resets).toBe(0);
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("falls back to the earliest queued keyframe after now when none is at or before now", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		// delay 500ms + lookahead 1000ms => maxDelay 1500ms.
		const playback = await guardedPlayback("legacy", [], [], false, 1000, { feeds, initial: Duration.millis(500) });
		const codec = installStalledCodec(playback.pictures, new Set([0]));
		try {
			playback.enabled.set(false);
			await yieldNow();
			playback.enabled.set(true);

			// Fill 500ms startup floor: 0 emits and starts playback, 250..1000ms stall at MAX_DECODED (4),
			// and 1250ms (delta) waits at the head of #queue.
			for (let i = 0; i < 6; i++) feeds.push(1, sample(0n, i * 250_000, i === 0));
			await waitFor(
				() => playback.sync.now(),
				(now) => now !== undefined,
			);
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 6,
			);
			expect(codec.submitted).toEqual([0, 250_000, 500_000, 750_000, 1_000_000]);

			// Advance to sync.now() === 2300ms while stalled, queue only future keyframes (3200ms, 3600ms)
			// within lookahead, then advance to sync.now() === 2900ms (1250ms trails by 1650ms > 1500ms).
			await clock.advance(2300);
			feeds.push(
				1,
				sample(1n, 3_200_000, true),
				sample(1n, 3_400_000, false),
				sample(2n, 3_600_000, true),
				sample(2n, 3_700_000, false),
			);
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 10,
			);
			await clock.advance(600);
			await codec.drain();
			await waitFor(
				() => codec.submitted.includes(3_200_000),
				(ok) => ok,
			);
			// No keyframe <= 2900ms exists in #queue, so skip lands on 3200ms (earliest after now), not 3600ms.
			expect(codec.submitted).not.toContain(1_250_000);
			expect(codec.submitted[5]).toBe(3_200_000);
			expect(codec.resets).toBe(0);
		} finally {
			codec.restore();
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});

	it("does not skip within a single long GOP, within maxDelay, or in DVR mode", async () => {
		// 1. Single long GOP with no later keyframe: keep decoding deltas.
		{
			const clock = manualAt(0);
			const feeds = new Feeds();
			const playback = await guardedPlayback("legacy", [], [], false, 0, {
				feeds,
				initial: Duration.millis(200),
			});
			try {
				for (let i = 0; i < 8; i++) {
					if (i > 0) await clock.advance(50);
					feeds.push(0, sample(0n, i * 50_000, i === 0));
					await waitFor(
						() => playback.decoder.out.stats.peek()?.frames,
						(count) => count === i + 1,
					);
				}
				await clock.advance(1200);
				await waitFor(
					() => playback.submitted.length,
					(count) => count === 8,
				);
				expect(playback.submitted).toEqual([0, 50_000, 100_000, 150_000, 200_000, 250_000, 300_000, 350_000]);
			} finally {
				feeds.close();
				playback.close();
				clock.installed.close();
			}
		}

		// 2. Lag within maxDelay (delay 200ms + lookahead 600ms = 800ms): no skip.
		{
			const clock = manualAt(0);
			const feeds = new Feeds();
			const playback = await guardedPlayback("legacy", [], [], false, 600, {
				feeds,
				initial: Duration.millis(200),
			});
			try {
				for (let i = 0; i < 5; i++) feeds.push(0, sample(0n, i * 100_000, i === 0));
				await waitFor(
					() => playback.sync.now(),
					(now) => now !== undefined,
				);
				feeds.push(0, sample(1n, 600_000, true), sample(1n, 700_000, false));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === 7,
				);
				// Advance so sync.now() === 1100ms; head 400ms trails by 700ms <= 800ms maxDelay.
				await clock.advance(1300);
				await waitFor(
					() => playback.submitted.length,
					(count) => count === 7,
				);
				expect(playback.submitted).toEqual([0, 100_000, 200_000, 300_000, 400_000, 600_000, 700_000]);
			} finally {
				feeds.close();
				playback.close();
				clock.installed.close();
			}
		}

		// 3. DVR mode: never skip trailing GOPs.
		{
			const clock = manualAt(0);
			const feeds = new Feeds();
			const playback = await guardedPlayback("legacy", [], [], false, 0, {
				feeds,
				initial: Duration.millis(200),
				mode: "dvr",
			});
			try {
				for (let i = 0; i < 6; i++) feeds.push(0, sample(0n, i * 50_000, i === 0));
				feeds.push(0, sample(1n, 1_000_000, true), sample(1n, 1_050_000, false));
				await waitFor(
					() => playback.sync.now(),
					(now) => now !== undefined,
				);
				await clock.advance(2000);
				await waitFor(
					() => playback.submitted.length,
					(count) => count === 8,
				);
				expect(playback.submitted).toEqual([
					0, 50_000, 100_000, 150_000, 200_000, 250_000, 1_000_000, 1_050_000,
				]);
			} finally {
				feeds.close();
				playback.close();
				clock.installed.close();
			}
		}
	});

	it("refuses open-GOP leading pictures after a skipped-to keyframe", async () => {
		const clock = manualAt(0);
		const feeds = new Feeds();
		const playback = await guardedPlayback("legacy", [], [], false, 0, { feeds, initial: Duration.millis(500) });
		try {
			// Fill MAX_DECODED (4) parked frames (0..150ms) and queue GOP 0 tail at real-time timestamps.
			for (let i = 0; i < 6; i++) {
				if (i > 0) await clock.advance(50);
				feeds.push(0, sample(0n, i * 50_000, i === 0));
				await waitFor(
					() => playback.decoder.out.stats.peek()?.frames,
					(count) => count === i + 1,
				);
			}
			// Queue GOP 1 (300..350ms) and open-GOP GOP 2 (400ms keyframe + 360ms/380ms leading B-frames + 450ms).
			await clock.advance(50); // t=300ms
			feeds.push(0, sample(1n, 300_000, true));
			await clock.advance(50); // t=350ms
			feeds.push(0, sample(1n, 350_000, false));
			await clock.advance(50); // t=400ms
			feeds.push(0, sample(2n, 400_000, true), sample(2n, 360_000, false), sample(2n, 380_000, false));
			await clock.advance(50); // t=450ms
			feeds.push(0, sample(2n, 450_000, false));
			await waitFor(
				() => playback.decoder.out.stats.peek()?.frames,
				(count) => count === 12,
			);
			expect(playback.submitted).toEqual([0, 50_000, 100_000, 150_000]);

			// Simulate a main-thread freeze to t=1350ms (sync.now() === 850ms): head 200ms trails by 650ms > 500ms.
			// Skips to GOP 2 (400ms); queued leading pictures 360ms and 380ms must be refused.
			clock.jump(900);
			await clock.advance(0);
			await waitFor(
				() => playback.submitted.includes(450_000),
				(ok) => ok,
			);
			expect(playback.submitted).toEqual([0, 50_000, 100_000, 150_000, 400_000, 450_000]);

			// A late-arriving open-GOP leading picture for GOP 2 after the skip is also refused.
			feeds.push(0, sample(2n, 390_000, false), sample(2n, 480_000, false));
			await waitFor(
				() => playback.submitted.includes(480_000),
				(ok) => ok,
			);
			expect(playback.submitted).toEqual([0, 50_000, 100_000, 150_000, 400_000, 450_000, 480_000]);
			expect(playback.resets).toBe(0);
		} finally {
			feeds.close();
			playback.close();
			clock.installed.close();
		}
	});
});

describe("Decoder in a group", () => {
	// The existing decode-ahead limit keeps the gap to a slower player encoded, including
	// when a decoder holds its first output for reordering.
	it.each([
		["at once", 0],
		["after a fifth chunk", 4],
	] as const)("holds a tile's wait for a slower one encoded, a codec answering %s", async (_, deferred) => {
		const clock = manualAt(1000);
		const group = new Timeline();
		const zero = { wall: Catalog.u53(0), timescale: 1_000_000 };
		const slow = new Sync({ timeline: group, clock: zero });
		const behind = slow.track({ target: new Signal<Duration | undefined>(Duration.millis(20)), video: true });
		const feeds = new Feeds();
		const owed = Array.from({ length: deferred }, (_, i) => (Math.round((i * 1000) / 30) + 3000) * 1000);
		const playback = await guardedPlayback("legacy", [], owed, false, 0, {
			initial: "auto",
			feeds,
			timeline: group,
			clock: zero,
		});
		// Clones of the poster and the frame on screen share their original GPU surface.
		const held = () =>
			new Set(playback.pictures.filter((picture) => !picture.closed).map((picture) => picture.timestamp)).size;
		const shown = new Set<number>();
		const unsubscribe = playback.decoder.out.timestamp.subscribe((timestamp) => {
			if (timestamp !== undefined) shown.add(timestamp.asMillis());
		});
		try {
			let most = 0;
			const sent: number[] = [];
			// Six seconds at 30 fps, a keyframe each second: the slow member receives each capture 3 s
			// after the tile does.
			for (let i = 0; i < 180; i++) {
				const ms = Math.round((i * 1000) / 30);
				feeds.push(0, sample(BigInt(Math.floor(i / 30)), (ms + 3000) * 1000, i % 30 === 0));
				sent.push(ms + 3000);
				behind.received(Duration.millis(ms));
				await clock.advance(1000 / 30);
				most = Math.max(most, held());
			}
			expect(playback.sync.out.timeline.peek()).toEqual({ kind: "joined" });
			expect(playback.sync.out.delay.peek().asMillis()).toBeGreaterThan(2900);
			// It plays on: past its first picture by the 3 s it waited less the 6 s it received.
			expect(playback.decoder.out.timestamp.peek()?.asMillis()).toBeGreaterThan(5500);
			// Four parked plus one displayed, including a codec emitting five at once on startup.
			expect(most).toBe(5);
			// Every frame from its first picture on presented in turn: decoding later drops none.
			const last = Math.max(...shown);
			expect([...shown].sort((a, b) => a - b)).toEqual(
				sent.filter((ms) => ms >= Math.min(...shown) && ms <= last),
			);
		} finally {
			unsubscribe();
			feeds.close();
			playback.close();
			slow.close();
			group.close();
			clock.installed.close();
		}
	});
});
