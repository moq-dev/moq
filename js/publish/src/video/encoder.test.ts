import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { Distributor } from "@moq/browser/video";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FakeVideoEncoder, FakeVideoFrame, stubGlobals } from "@moq/common/media.test";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { cut } from "../../../net/src/bandwidth.ts";
import { Budget } from "../../../net/src/connection/budget.ts";
import { CUT, Drop, readings, SWELL } from "../../../net/src/connection/drop.test-util.ts";
import type { Upload } from "../../../net/src/connection/uplink.test-util.ts";
import type { Newest } from "../../../net/src/egress.ts";
import { Broadcast, type OnDemand } from "../broadcast.ts";
import { serveCatalog } from "../catalog.ts";
import { Slot } from "../publication.ts";
import { type Config, Encoder } from "./encoder.ts";

// A live join reaching `ms` back, whose groups stay wanted that long.
const within = (ms: number): Moq.Track.Subscription => ({
	ranges: [{ start: { live: { min: null, max: Duration.millis(ms) } } }],
});

// A probe chunk's bytes: an Annex B start code, which the probe requires of H.264 and HEVC.
const ANNEX_B = { byteLength: 4, copyTo: (dest: Uint8Array) => dest.set([0, 0, 0, 1]) };

// How long a fake hardware probe takes on the installed clock.
const PROBE = Duration.millis(5);

let clock = new Manual();
let installed: Installed | undefined;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => installed?.close());

function installFakeVideoEncoder() {
	FakeVideoEncoder.instances = [];
	const globals = stubGlobals({ VideoEncoder: FakeVideoEncoder, VideoFrame: FakeVideoFrame });
	return {
		[Symbol.dispose]() {
			FakeVideoEncoder.report = (codec) => codec;
			FakeVideoEncoder.reorders = () => false;
			FakeVideoEncoder.lengthPrefixed = () => undefined;
			FakeVideoEncoder.quantizer = "refused";
			FakeVideoEncoder.rekeys = true;
			FakeVideoEncoder.coded = () => undefined;
			FakeVideoEncoder.size = undefined;
			FakeVideoEncoder.delay = () => Number.POSITIVE_INFINITY;
			globals[Symbol.dispose]();
		},
	};
}

for (const stage of ["support", "flush"] as const) {
	test(`a cancelled ${stage} probe cannot block the next capture`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		const pending = Promise.withResolvers<never>();
		const held =
			stage === "support"
				? spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementationOnce(() => pending.promise)
				: spyOn(FakeVideoEncoder.prototype, "flush").mockImplementationOnce(() => pending.promise);
		const enabled = new Signal(true);
		const encoder = new Encoder("video", {
			enabled,
			capture: {
				in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
				out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(undefined) },
			} as never,
			config: { codec: "avc1" },
		});
		try {
			await settle();
			expect(held).toHaveBeenCalledTimes(1);
			enabled.set(false);
			await settle();
			if (stage === "flush") expect(FakeVideoEncoder.instances[0]?.state).toBe("closed");
			enabled.set(true);
			await settle();
			expect(encoder.out.catalog.peek()?.codec).toStartWith("avc3");
			// The abandoned browser promise still has not resolved.
			expect(held.mock.calls.length).toBeGreaterThan(1);
		} finally {
			encoder.close();
			held.mockRestore();
			pending.reject(new DOMException("closed", "AbortError"));
			await settle();
		}
	});
}

test("encoding tracks encoder config in its child effect", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const warn = spyOn(console, "warn").mockImplementation(() => {});

	const track = new Moq.Track.Producer("video/hd", { timescale: Moq.Time.Timescale.MICRO });
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const broadcast = {
		video: () => rendition,
		in: { bandwidth: new Signal(undefined) },
		out: { join: new Signal(undefined) },
	};
	const capture = {
		in: { source: new Signal(undefined) },
		out: {
			display: new Signal<{ width: number; height: number } | undefined>(undefined),
			frames: new Signal(undefined),
		},
	};
	const encoder = new Encoder("video/hd", {
		enabled: true,
		broadcast: broadcast as never,
		capture: capture as never,
	});

	try {
		for (let i = 0; i < 5; i++) await Promise.resolve();

		expect(warn).not.toHaveBeenCalledWith(
			"Effect did not subscribe to any signals; it will never rerun.",
			expect.anything(),
		);
	} finally {
		encoder.close();
		warn.mockRestore();
	}
});

test("an on-demand gap marks a discontinuity and leaves the broadcast-owned track open for resume", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");

	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO, priority: 60 });
	const live = new Signal<Moq.Track.Producer | undefined>(track);
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: live,
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const capture = {
		in: { source: new Signal(undefined) },
		out: {
			display: new Signal({ width: 640, height: 480 }),
			frames: new Signal(undefined),
		},
	};
	const encoder = new Encoder("video", {
		enabled: true,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: capture as never,
	});

	try {
		await settle();
		live.set(undefined);
		await settle();
		expect(track.closed.peek()).toBeUndefined();
		expect(discontinuity).toHaveBeenCalledTimes(1);

		live.set(track);
		await settle();
		expect(track.closed.peek()).toBeUndefined();

		discontinuity.mockClear();
		track.finish();
		track.close();
		encoder.close();
		expect(discontinuity).not.toHaveBeenCalled();
	} finally {
		encoder.close();
		track.finish();
		track.close();
		discontinuity.mockRestore();
	}
});

// A bandwidth sample used to rerun the whole resolve effect, which blanked the resolved config (and
// with it the catalog entry) and re-probed the hardware for a codec. A subscriber returning during
// that window got a VideoEncoder that was never configured, so every captured frame was dropped.
// https://github.com/moq-dev/moq/issues/2635
test.each(["encoder", "broadcast"])(
	"a bandwidth estimate from the %s updates the bitrate without blanking the config or re-probing",
	async (from) => {
		using _videoEncoder = installFakeVideoEncoder();

		const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO, priority: 60 });
		const sub = track.subscribe();
		const rendition = {
			slot: new Signal(undefined),
			config: new Signal(undefined),
			stats: new Signal(undefined),
			failure: new Signal(undefined),
			track: new Signal<Moq.Track.Producer | undefined>(track),
			join: new Signal(undefined),
			close: () => {
				track.finish();
				track.close();
			},
		};
		const capture = {
			in: {
				source: new Signal({
					getSettings: () => ({ frameRate: 30 }),
					getConstraints: () => ({}),
				} as never),
			},
			out: {
				display: new Signal({ width: 640, height: 480 }),
				frames: new Signal(undefined),
			},
		};
		const estimate = new Signal<number | undefined>(10_000_000);
		const bandwidth = new Moq.Bandwidth.Allocator(estimate);

		const encoder = new Encoder("video", {
			enabled: true,
			broadcast: {
				video: () => rendition,
				in: { bandwidth: new Signal(from === "broadcast" ? bandwidth : undefined) },
				out: { join: new Signal(undefined) },
			} as never,
			capture: capture as never,
			bandwidth: from === "encoder" ? bandwidth : undefined,
		});

		try {
			await settle();

			const resolved = encoder.out.resolved.peek();
			expect(resolved).toBeDefined();
			expect(encoder.out.catalog.peek()).toBeDefined();

			const probes = FakeVideoEncoder.probes;
			expect(probes).toBeGreaterThan(0);

			// A poll lands with an estimate low enough to cap the bitrate. The grant
			// is the whole estimate: the 10% headroom was the old stand-in for audio.
			estimate.set(200_000);
			await settle();

			// The cap applied, and nothing went blank on the way there.
			expect(encoder.out.resolved.peek()?.bitrate).toBe(200_000);
			expect(encoder.out.resolved.peek()?.codec).toBe(resolved?.codec);
			expect(encoder.out.catalog.peek()).toBeDefined();

			// The codec doesn't depend on bandwidth, so the hardware is not asked again.
			expect(FakeVideoEncoder.probes).toBe(probes);

			// Repeated samples, as the 100ms poll delivers. The config stays live throughout.
			for (let i = 0; i < 20; i++) {
				estimate.set(1_000_000 + i * 13_000);
				await Promise.resolve();
				await Promise.resolve();
				expect(encoder.out.resolved.peek()).toBeDefined();
				expect(encoder.out.catalog.peek()).toBeDefined();
			}

			expect(FakeVideoEncoder.probes).toBe(probes);
		} finally {
			encoder.close();
			bandwidth.close();
			sub.close();
		}
	},
);

// The encoder runs constant quality under the cap only where the browser honors a per-frame
// quantizer; one that accepts the mode and ignores the value, as Firefox does, or refuses it, as
// Chrome's software H.264 does, runs a constant bitrate at the cap instead.
for (const quantizer of ["honored", "ignored", "refused"] as const) {
	test(`an encoder that ${quantizer} a per-frame quantizer follows a grant down to zero and back`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		FakeVideoEncoder.quantizer = quantizer;

		let controller!: ReadableStreamDefaultController<VideoFrame>;
		const fanout = new Distributor(
			new ReadableStream<VideoFrame>({
				start: (c) => {
					controller = c;
				},
			}),
			{ clone: (frame) => frame, release: () => {} },
		);
		const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MILLI, priority: 60 });
		const sub = track.subscribe();
		const rendition = {
			slot: new Signal(undefined),
			config: new Signal(undefined),
			stats: new Signal(undefined),
			failure: new Signal(undefined),
			track: new Signal<Moq.Track.Producer | undefined>(track),
			join: new Signal(undefined),
			close: () => track.close(),
		};
		const capture = {
			in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) } as never) },
			out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(fanout) },
		};
		const estimate = new Signal<number | undefined>(10_000_000);
		const bandwidth = new Moq.Bandwidth.Allocator(estimate);
		const encoder = new Encoder("video", {
			enabled: true,
			broadcast: {
				video: () => rendition,
				in: { bandwidth: new Signal(undefined) },
				out: { join: new Signal(undefined) },
			} as never,
			capture: capture as never,
			bandwidth,
		});

		try {
			await settle();
			const live = FakeVideoEncoder.instances.find((instance) => instance.state === "configured");
			if (!live) throw new Error("expected a live video encoder");
			const cap = encoder.out.resolved.peek()?.bitrate;
			if (!cap) throw new Error("expected a resolved bitrate");

			const mode = quantizer === "honored" ? "quantizer" : "constant";
			expect(encoder.out.resolved.peek()?.bitrateMode).toBe(mode);
			// Quantizer mode reads the budget per frame rather than configuring a bitrate.
			expect(live.configs.map((config) => config.bitrate)).toEqual([mode === "quantizer" ? undefined : cap]);

			controller.enqueue({ timestamp: 0, close: () => {} } as unknown as VideoFrame);
			await clock.advance(PROBE);
			const first = live.options.at(-1);
			if (mode === "quantizer") expect(first?.avc?.quantizer).toBe(26);
			else expect(first?.avc).toBeUndefined();

			// A grant below the cap: quantizer mode spends less immediately.
			estimate.set(200_000);
			await settle();
			const applied = mode === "quantizer" ? 200_000 : cap;
			expect(encoder.out.resolved.peek()?.bitrate).toBe(applied);
			expect(encoder.out.stats.peek().bitrate).toBe(applied);
			if (mode === "quantizer") {
				expect(live.configs).toHaveLength(1);
				// The first keyframe, never output by this fake, still fills the smaller bucket, so the
				// next frame waits rather than overshoot.
				const skipped = encoder.out.stats.peek().skipped;
				controller.enqueue({ timestamp: 33_333, close: () => {} } as unknown as VideoFrame);
				await clock.advance(PROBE);
				expect(live.options).toHaveLength(1);
				expect(encoder.out.stats.peek().skipped).toBe(skipped + 1);
			} else {
				controller.enqueue({ timestamp: 33_333, close: () => {} } as unknown as VideoFrame);
				await clock.advance(PROBE);
				expect(live.options.at(-1)?.keyFrame).toBe(false);
				expect(live.configs.map((config) => config.bitrate)).toEqual([cap]);
			}

			// A zero grant, as higher priorities taking the whole estimate leave: every frame is held
			// back, and constant mode can't be configured at zero, so it keeps its last config.
			estimate.set(0);
			await settle();
			expect(encoder.out.resolved.peek()?.bitrate).toBe(0);
			const configs = live.configs.length;
			const encoded = live.options.length;
			const skipped = encoder.out.stats.peek().skipped;
			controller.enqueue({ timestamp: 66_666, close: () => {} } as unknown as VideoFrame);
			await clock.advance(PROBE);
			expect(encoder.out.error.peek()).toBeUndefined();
			expect(live.configs).toHaveLength(configs);
			expect(live.options).toHaveLength(encoded);
			expect(encoder.out.stats.peek().skipped).toBe(skipped + 1);

			// Recovery allows the next frame through. The next planned keyframe takes the latest grant.
			const recovered = mode === "constant" ? 400_000 : 10_000_000;
			estimate.set(recovered);
			await settle();
			expect(encoder.out.resolved.peek()?.bitrate).toBe(cap);
			controller.enqueue({ timestamp: 100_000, close: () => {} } as unknown as VideoFrame);
			await clock.advance(PROBE);
			expect(encoder.out.error.peek()).toBeUndefined();
			expect(live.options).toHaveLength(encoded + 1);
			expect(live.options.at(-1)?.keyFrame).toBe(false);
			expect(live.configs).toHaveLength(1);

			if (mode === "constant") {
				estimate.set(300_000);
				await settle();
				expect(live.configs.map((config) => config.bitrate)).toEqual([cap]);
				controller.enqueue({ timestamp: 2_000_000, close: () => {} } as unknown as VideoFrame);
				await clock.advance(PROBE);
				expect(live.options).toHaveLength(encoded + 2);
				expect(live.options.at(-1)?.keyFrame).toBe(true);
				expect(live.configs.map((config) => config.bitrate)).toEqual([cap, 300_000]);
				expect(encoder.out.resolved.peek()?.bitrate).toBe(300_000);
				expect(encoder.out.stats.peek().bitrate).toBe(300_000);

				// A user cap still takes effect before the next frame, even without an estimate.
				estimate.set(undefined);
				encoder.config.set({ maxBitrate: 150_000 });
				await settle();
				expect(live.configs.map((config) => config.bitrate)).toEqual([cap, 300_000, 150_000]);
				expect(encoder.out.resolved.peek()?.bitrate).toBe(150_000);

				// An increase uses the grant from the raised ceiling before the next frame too.
				estimate.set(1_000_000);
				await settle();
				encoder.config.set({ maxBitrate: 400_000 });
				await settle();
				expect(live.configs.at(-1)?.bitrate).toBe(400_000);
			}
		} finally {
			encoder.close();
			fanout.close();
			bandwidth.close();
			sub.close();
		}
	});
}

/** An encoder serving one subscriber through a constant-bitrate fake, with a frame to feed it. */
async function constantMode({
	picture = { width: 640, height: 480 },
	config,
}: {
	picture?: { width: number; height: number };
	config?: Config;
} = {}) {
	let controller!: ReadableStreamDefaultController<VideoFrame>;
	const source = new ReadableStream<VideoFrame>({
		start: (c) => {
			controller = c;
		},
	});
	const fanout = new Distributor(source, { clone: (frame) => frame, release: () => {} });
	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MILLI, priority: 60 });
	const sub = track.subscribe();
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => track.close(),
	};
	const estimate = new Signal<number | undefined>(100_000_000);
	const bandwidth = new Moq.Bandwidth.Allocator(estimate);
	const display = new Signal<{ width: number; height: number } | undefined>(picture);
	const encoder = new Encoder("video", {
		config,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: {
			in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
			out: { display, frames: new Signal(fanout) },
		} as never,
		bandwidth,
	});
	await settle();
	const live = FakeVideoEncoder.instances.find((instance) => instance.state === "configured");
	if (!live) throw new Error("expected a live video encoder");
	let index = 0;
	return {
		display,
		encoder,
		estimate,
		live,
		/** Capture `count` frames at 30 fps. */
		async capture(count: number) {
			for (let i = 0; i < count; i++) {
				const timestamp = Math.round((index++ * 1_000_000) / 30);
				const { width: codedWidth, height: codedHeight } = picture;
				controller.enqueue({ timestamp, codedWidth, codedHeight, close: () => {} } as unknown as VideoFrame);
				await settle();
			}
		},
		[Symbol.dispose]() {
			encoder.close();
			fanout.close();
			bandwidth.close();
			sub.close();
		},
	};
}

for (const rekeys of [true, false]) {
	const when = rekeys ? "waits for the keyframe" : "is followed at once";
	test(`a grant ${when} where a new bitrate ${rekeys ? "costs" : "costs no"} keyframe`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		FakeVideoEncoder.rekeys = rekeys;
		using session = await constantMode();
		const { live, estimate, encoder } = session;
		await session.capture(2);
		const cap = live.configs[0].bitrate;
		for (const grant of [500_000, 300_000, 400_000]) {
			estimate.set(grant);
			await settle();
			await session.capture(1);
		}
		expect(live.options.filter(({ keyFrame }) => keyFrame)).toHaveLength(1);
		const rates = live.configs.map(({ bitrate }) => bitrate);
		expect(rates).toEqual(rekeys ? [cap] : [cap, 500_000, 300_000, 400_000]);
		expect(encoder.out.stats.peek().bitrate).toBe(rekeys ? cap : 400_000);
	});
}

/** Constant-mode Chrome: a new bitrate costs a keyframe only while it scales the input, and so does starting or stopping. */
class ScalingVideoEncoder extends FakeVideoEncoder {
	/** Every picture the live encoder took, oldest first. */
	static pictures: { key: boolean; bytes: number; scaled: boolean }[] = [];
	static readonly KEY = 8_000;
	static readonly DELTA = 1_500;

	#emitTo: VideoEncoderInit["output"];
	#applied = 0;
	#scaled?: boolean;

	constructor(init: VideoEncoderInit) {
		super(init);
		this.#emitTo = init.output;
	}

	override encode(frame: unknown, options: VideoEncoderEncodeOptions): void {
		// The probe's own pictures.
		if (frame instanceof FakeVideoFrame && !("drawn" in frame)) {
			super.encode(frame, options);
			return;
		}
		this.options.push(options);
		const { codedWidth, codedHeight, timestamp } = frame as VideoFrame;
		const config = this.configs[this.configs.length - 1];
		const scaled = codedWidth !== config.width || codedHeight !== config.height;
		const retuned = this.#applied !== 0 && this.#applied !== this.configs.length;
		const switched = this.#scaled !== undefined && this.#scaled !== scaled;
		this.#applied = this.configs.length;
		this.#scaled = scaled;
		const key = options.keyFrame === true || switched || (scaled && retuned);
		const byteLength = key ? ScalingVideoEncoder.KEY : ScalingVideoEncoder.DELTA;
		ScalingVideoEncoder.pictures.push({ key, bytes: byteLength, scaled });
		this.#emitTo({ type: key ? "key" : "delta", timestamp, byteLength, copyTo: () => {} } as never, {} as never);
	}
}

/** The grants `video/mid` and `video/high` got on `cellular-step` before its drop, in bits per second. */
const TRACED = [620_171, 689_597, 612_000, 674_000, 771_000, 636_000, 608_000, 670_000, 756_000, 639_000];

for (const [name, maxScale] of [
	["scaled down from", 0.25],
	["at the size of", 1],
] as const) {
	test(`a rendition ${name} the capture follows each traced grant without a keyframe`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		FakeVideoEncoder.rekeys = false;
		ScalingVideoEncoder.pictures = [];
		const draws: [number, number][] = [];
		class Canvas {
			width: number;
			height: number;
			constructor(width: number, height: number) {
				this.width = width;
				this.height = height;
			}
			getContext() {
				return { drawImage: (...[, , , w, h]: number[]) => draws.push([w, h]) };
			}
		}
		let drawn = 0;
		let closed = 0;
		// Built from a canvas only for the live encoder; the probe builds from pixels.
		class Frame extends FakeVideoFrame {
			constructor(source: unknown, init: { timestamp?: number }) {
				super(source instanceof Canvas ? undefined : (source as never), init);
				if (!(source instanceof Canvas)) return;
				Object.assign(this, { drawn: true, codedWidth: source.width, codedHeight: source.height });
				drawn++;
			}
			override close() {
				super.close();
				if ("drawn" in this) closed++;
			}
		}
		using _globals = stubGlobals({
			VideoEncoder: ScalingVideoEncoder,
			VideoFrame: Frame,
			OffscreenCanvas: Canvas,
		});
		using session = await constantMode({
			picture: { width: 1280, height: 720 },
			config: { codec: "avc1", maxScale },
		});
		const { live, estimate, encoder } = session;
		const { pictures } = ScalingVideoEncoder;
		await session.capture(3);

		// Ten seconds of a new grant every three frames, as the connection samples its estimate.
		for (let i = 0; i < 100; i++) {
			estimate.set(TRACED[i % TRACED.length]);
			await settle();
			await session.capture(3);
		}

		// Every grant still reached the encoder at once.
		expect(live.configs.slice(1, 11).map(({ bitrate }) => bitrate)).toEqual(TRACED);
		expect(live.configs).toHaveLength(101);
		// One for each 2 s group, plus the keyframe that gives the scaling away and the one that ends it.
		// Without drawing, all hundred grants cost one, and the frames behind them were held.
		const keyframes = pictures.filter(({ key }) => key).length;
		expect(keyframes).toBeLessThanOrEqual(maxScale === 1 ? 6 : 8);
		expect(encoder.out.stats.peek()).toMatchObject({ skipped: 0, keyframes });

		if (maxScale === 1) {
			expect(drawn).toBe(0);
			return;
		}
		// From the one after the first costly grant on, every frame arrives at the encoder's size.
		expect(pictures.findLastIndex(({ scaled }) => scaled)).toBe(3);
		expect(new Set(draws.map(String))).toEqual(new Set(["640,360"]));
		expect(closed).toBe(drawn);
	});
}

test("an encoder that can't get down to its grant drops frames to stay on it", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.rekeys = false;
	// 480 kbps at 30 fps, whatever the encoder is told.
	FakeVideoEncoder.size = 2_000;
	using session = await constantMode();
	const { estimate, encoder } = session;

	// Overrunning its own cap costs nothing while no grant limits it.
	encoder.config.set({ maxBitrate: 100_000 });
	await session.capture(150);
	expect(encoder.out.stats.peek().skipped).toBe(0);
	encoder.config.set(undefined);

	// Nor does it count against the first grant.
	estimate.set(120_000);
	await settle();
	const before = encoder.out.stats.peek().frames;
	await session.capture(30);
	expect(encoder.out.stats.peek().frames - before).toBeGreaterThan(5);
	const { bytes } = encoder.out.stats.peek();
	await session.capture(300);
	const rate = ((encoder.out.stats.peek().bytes - bytes) * 8) / 10;
	expect(rate).toBeGreaterThan(100_000);
	expect(rate).toBeLessThan(140_000);

	// A grant it can meet takes every frame again.
	estimate.set(700_000);
	await session.capture(30);
	const { skipped } = encoder.out.stats.peek();
	await session.capture(150);
	expect(encoder.out.stats.peek().skipped).toBe(skipped);
});

test("a grant that waits for the keyframe holds no frames until then", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.rekeys = true;
	using session = await constantMode();
	const { estimate, encoder, live } = session;
	estimate.set(500_000);
	await settle();
	// 480 kbps, then a grant for half that.
	FakeVideoEncoder.size = 2_000;
	await session.capture(10);
	estimate.set(240_000);
	await settle();
	await session.capture(50);
	expect(encoder.out.stats.peek()).toMatchObject({ frames: 60, skipped: 0 });

	// The next group takes it, and the overrun with it.
	await session.capture(60);
	expect(live.configs.at(-1)?.bitrate).toBe(240_000);
	expect(encoder.out.stats.peek().skipped).toBeGreaterThan(10);
});

test("a frame encoded before a grant doesn't count against it", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.rekeys = false;
	using session = await constantMode();
	const { estimate, encoder } = session;
	// Far over what any grant allows in its window.
	FakeVideoEncoder.size = 200_000;
	await session.capture(2);
	FakeVideoEncoder.size = 500;
	estimate.set(300_000);
	await settle();
	await session.capture(5);
	expect(encoder.out.stats.peek().frames).toBe(7);
	expect(encoder.out.stats.peek().skipped).toBe(0);
});

test("a zero grant holds every frame while the capture has no size", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.rekeys = false;
	FakeVideoEncoder.size = 500;
	using session = await constantMode();
	const { estimate, encoder, display } = session;
	await session.capture(1);
	estimate.set(0);
	await settle();
	display.set(undefined);
	await settle();
	await session.capture(90);
	expect(encoder.out.error.peek()).toBeUndefined();
	expect(encoder.out.stats.peek().frames).toBe(1);

	display.set({ width: 640, height: 480 });
	estimate.set(500_000);
	await settle();
	await session.capture(5);
	expect(encoder.out.stats.peek().frames).toBe(6);
});

test("a grant that rises pays off an overrun sooner", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.rekeys = false;
	using session = await constantMode();
	const { estimate, encoder } = session;
	const encoded = async (frames: number) => {
		const before = encoder.out.stats.peek().frames;
		await session.capture(frames);
		return encoder.out.stats.peek().frames - before;
	};

	// A 240 kb keyframe is 4 s of a 60 kbps grant.
	estimate.set(60_000);
	await settle();
	FakeVideoEncoder.size = 30_000;
	expect(await encoded(1)).toBe(1);
	FakeVideoEncoder.size = 1_000;
	expect(await encoded(30)).toBe(0);

	// But what is left of it is under a quarter second of a 1.2 Mbps one.
	estimate.set(1_200_000);
	await settle();
	expect(await encoded(30)).toBe(30);
});

test("a browser that throws on quantizer mode runs a constant bitrate", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	// Safari 26 rejects the enum value instead of reporting it unsupported.
	using _probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => {
		if (config.bitrateMode === "quantizer") throw new TypeError("invalid bitrateMode");
		return { supported: config.codec.startsWith("avc1") };
	});
	const encoder = new Encoder("video", {
		capture: {
			in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
			out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(undefined) },
		} as never,
	});
	try {
		await settle();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(encoder.out.resolved.peek()?.bitrateMode).toBe("constant");
	} finally {
		encoder.close();
	}
});

test("a codec without a constant bitrate is skipped, since a variable one has no peak", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	using probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported:
			config.codec.startsWith("avc1") && !(config.codec === "avc1.640028" && config.bitrateMode === "constant"),
	}));
	const encoder = new Encoder("video", {
		capture: {
			in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
			out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(undefined) },
		} as never,
	});
	try {
		await settle();
		expect(encoder.out.resolved.peek()?.codec).toBe("avc1.4D401F");
		expect(probe.mock.calls.some(([config]) => config.codec === "avc1.640028")).toBe(true);
	} finally {
		encoder.close();
	}
});

// The broadcast's current catalog, read through a fresh subscriber, which the producer seeds.
async function readCatalog(broadcast: Broadcast): Promise<Catalog.Root | undefined> {
	const track = new Moq.Track.Producer("catalog.json", { timescale: Moq.Time.Timescale.MILLI });
	const effect = new Effect();
	serveCatalog(broadcast.catalog, track, effect);
	try {
		return (await new Json.Snapshot.Consumer<Catalog.Root>({ track }).latest())?.value;
	} finally {
		effect.close();
	}
}

// Step through 40 back-to-back probes, which outlasts any chain of re-probes a test triggers.
async function settle(times = 40): Promise<void> {
	for (let i = 0; i < times; i++) await clock.advance(PROBE);
}

// The codec probe only speaks for the codec and coded-size ceiling it ran against. Those live in
// separate effects, which observe a change in whatever order they happen to be subscribed in, so
// the resolved config must never pair a fresh dimension with a stale probe it outgrew.
// https://github.com/moq-dev/moq/issues/2635
test("every published config fits a probe for its own codec", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.accepted = [];

	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO, priority: 60 });
	const sub = track.subscribe();
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const capture = {
		in: {
			source: new Signal({
				getSettings: () => ({ frameRate: 30 }),
				getConstraints: () => ({}),
			} as never),
		},
		out: {
			display: new Signal({ width: 1280, height: 720 }),
			frames: new Signal(undefined),
		},
	};
	const estimate = new Signal<number | undefined>(10_000_000);
	const bandwidth = new Moq.Bandwidth.Allocator(estimate);

	const encoder = new Encoder("video", {
		enabled: true,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: capture as never,
		bandwidth,
	});

	// Check at emission time, not afterwards: a probe that lands later would otherwise excuse a
	// config that was already handed to a subscriber against a stale one.
	const published: string[] = [];
	const violations: string[] = [];
	const unsubscribe = encoder.out.resolved.subscribe((config) => {
		if (!config) return;

		const key = probeKey(config);
		published.push(key);
		const fits = FakeVideoEncoder.accepted.some(
			(probe) => probe.codec === config.codec && probe.width >= config.width && probe.height >= config.height,
		);
		if (!fits) violations.push(key);
	});

	try {
		encoder.config.set({ maxScale: 0.25 });
		await settle();
		expect(published.length).toBeGreaterThan(0);

		// A resize landing in the same batch as a bandwidth sample, which is likely given the
		// connection polls the estimate every 100ms. The resize schedules the dimensions effect and
		// the sample schedules the resolve effect, so the resolve effect runs with the new
		// dimensions already written while the probe still holds the result for the old ones.
		capture.out.display.set({ width: 640, height: 480 });
		estimate.set(3_000_000);
		await settle();
		expect(published.length).toBeGreaterThan(1);

		// Outgrowing the ceiling the same way, while the re-probe at the new ceiling runs.
		encoder.config.set({});
		capture.out.display.set({ width: 1920, height: 1080 });
		estimate.set(4_000_000);
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 1920, height: 1080 });

		expect(violations).toEqual([]);
	} finally {
		unsubscribe();
		encoder.close();
		bandwidth.close();
		sub.close();
	}
});

function probeKey(config: { codec: string; width: number; height: number }): string {
	return `${config.codec}@${config.width}x${config.height}`;
}

test("hardware encoding takes priority over software H.264", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("avc1"),
	}));
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1920, height: 1080 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	try {
		await settle();
		expect(encoder.out.resolved.peek()?.hardwareAcceleration).toBe("prefer-hardware");
		expect(probe.mock.calls.every(([config]) => config.hardwareAcceleration === "prefer-hardware")).toBe(true);
		expect(encoder.settled.peek()).toBe(true);
	} finally {
		encoder.close();
		probe.mockRestore();
	}
});

// The held config keeps `settled` true through both, so only `failed` tells a slow probe from a refused one.
test("a re-enabled encoder reports a refused probe as failed, not a running one", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const error = spyOn(console, "error").mockImplementation(() => {});
	const enabled = new Signal(true);
	const encoder = new Encoder("video", { enabled, capture: stillCapture() as never });
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported");
	try {
		await settle();
		expect(encoder.out.catalog.peek()?.enabled).toBeUndefined();
		expect(encoder.failed.peek()).toBe(false);

		enabled.set(false);
		await settle();
		const pending = Promise.withResolvers<{ supported: boolean }>();
		probe.mockImplementation(() => pending.promise as never);
		enabled.set(true);
		await settle();
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);
		expect(encoder.failed.peek()).toBe(false);

		pending.resolve({ supported: false });
		await settle();
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);
		expect(encoder.failed.peek()).toBe(true);
		expect(encoder.out.error.peek()?.message).toBe("no supported codec");

		// Hiding and showing the video again probes once more.
		probe.mockRestore();
		enabled.set(false);
		await settle();
		enabled.set(true);
		await settle();
		expect(encoder.failed.peek()).toBe(false);
		expect(encoder.out.catalog.peek()?.enabled).toBeUndefined();
	} finally {
		encoder.close();
		probe.mockRestore();
		error.mockRestore();
	}
});

test("an encoder that reorders frames is skipped for the next codec", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.reorders = (codec) => codec === "avc1.640028" || codec === "avc1.4D401F";
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	try {
		await settle();
		expect(encoder.out.resolved.peek()?.codec).toBe("avc1.42E01E");
		expect(warn).toHaveBeenCalledWith(expect.stringContaining("avc1.640028"));
	} finally {
		encoder.close();
		warn.mockRestore();
	}
});

// A camera or screen of `width`x`height`.
function sizedCapture(width: number, height: number) {
	return {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width, height }) },
	};
}

for (const [from, config, to] of [
	[[1920, 1080], {}, [1920, 1080]],
	[[1280, 720], { maxScale: 0.25 }, [640, 360]],
	[[1920, 1080], { maxScale: 0.25 }, [960, 540]],
	[[1080, 1920], { maxPixels: 720 * 1280 }, [720, 1280]],
	// The square root's float error must not cost a step.
	[[1920, 1080], { maxPixels: 1664 * 936 }, [1664, 936]],
	[[1281, 721], {}, [1280, 720]],
	// Exactly scaled, padding to macroblocks would exceed H.264 level 4.0.
	[[2560, 1600], { maxPixels: 1920 * 1080 }, [1808, 1130]],
] as [[number, number], Config, [number, number]][]) {
	test(`${from.join("x")} with ${JSON.stringify(config)} encodes at ${to.join("x")}`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		const encoder = new Encoder("video", { capture: sizedCapture(...from) as never, config });
		try {
			await settle();
			const [width, height] = to;
			expect(encoder.out.resolved.peek()).toMatchObject({ width, height });
			expect(encoder.out.catalog.peek()).toMatchObject({ codedWidth: width, codedHeight: height });
		} finally {
			encoder.close();
		}
	});
}

test("a size that rounds to nothing is refused", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const error = spyOn(console, "error").mockImplementation(() => {});
	const encoder = new Encoder("video", { capture: sizedCapture(1920, 1080) as never, config: { maxPixels: 4 } });
	try {
		await settle();
		expect(encoder.out.error.peek()?.message).toContain("too small");
		expect(encoder.settled.peek()).toBe(true);
		expect(encoder.out.catalog.peek()).toBeUndefined();

		encoder.config.set({});
		await settle();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 1920, height: 1080 });
	} finally {
		encoder.close();
		error.mockRestore();
	}
});

for (const [name, userAgent, touch, full, scaled] of [
	["Android Chromium", "Mozilla/5.0 (Linux; Android 16) Chrome/151.0.0.0 Mobile Safari/537.36", 5, 1072, 352],
	["Android desktop site mode", "Mozilla/5.0 (X11; Linux x86_64) Chrome/151.0.0.0 Safari/537.36", 5, 1072, 352],
	["desktop Linux Chromium", "Mozilla/5.0 (X11; Linux x86_64) Chrome/151.0.0.0 Safari/537.36", 0, 1080, 360],
	["Android Firefox", "Mozilla/5.0 (Android 16; Mobile; rv:157.0) Gecko/157.0 Firefox/157.0", 5, 1080, 360],
] as const) {
	test(`${name} encodes 1080p at ${full} rows`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		const original = Object.getOwnPropertyDescriptor(navigator, "userAgent");
		Object.defineProperty(navigator, "userAgent", { configurable: true, value: userAgent });
		Object.defineProperty(navigator, "maxTouchPoints", { configurable: true, value: touch });
		FakeVideoEncoder.delay = () => 0;
		const capture = sizedCapture(1920, 1080);
		const encoder = new Encoder("video", { capture: capture as never });
		try {
			await settle();
			expect(encoder.out.resolved.peek()).toMatchObject({ width: 1920, height: full });
			capture.out.display.set({ width: 640, height: 360 });
			await settle();
			expect(encoder.out.resolved.peek()).toMatchObject({ width: 640, height: scaled });
		} finally {
			encoder.close();
			Reflect.deleteProperty(navigator, "maxTouchPoints");
			if (original) Object.defineProperty(navigator, "userAgent", original);
			else Reflect.deleteProperty(navigator, "userAgent");
		}
	});
}

// An encoder that needs multiples of 16 may refuse the config, fail the encode, or silently crop.
for (const [failure, first] of [
	["refuses", 1080],
	["fails", 1080],
	["crops", 1080],
	// A first size that is a multiple of 16 doesn't show the need until a resize.
	["refuses", 1072],
	["fails", 1072],
	["crops", 1072],
] as const) {
	test(`an encoder that ${failure} other sizes gets multiples of 16 from 1920x${first}`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		const unaligned = ({ width, height }: { width: number; height: number }) => width % 16 > 0 || height % 16 > 0;
		const flush = FakeVideoEncoder.prototype.flush;
		const mocks = [spyOn(console, "warn").mockImplementation(() => {})] as { mockRestore(): void }[];
		if (failure === "refuses") {
			mocks.push(
				spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
					supported: config.codec.startsWith("avc1") && !unaligned(config),
				})),
			);
		} else if (failure === "fails") {
			mocks.push(
				spyOn(FakeVideoEncoder.prototype, "flush").mockImplementation(async function (this: FakeVideoEncoder) {
					if (this.configs.some(unaligned)) throw new Error("encoding error");
					return flush.call(this);
				}),
			);
		} else {
			FakeVideoEncoder.coded = ({ width, height }) => ({
				codedWidth: width - (width % 16),
				codedHeight: height - (height % 16),
			});
		}
		const capture = sizedCapture(1920, first);
		const encoder = new Encoder("video", { capture: capture as never });
		const live: string[] = [];
		const unsubscribe = encoder.out.resolved.subscribe((config) => {
			if (config && unaligned(config)) live.push(`${config.width}x${config.height}`);
		});
		try {
			await settle();
			expect(encoder.out.resolved.peek()).toMatchObject({ width: 1920, height: 1072 });
			const before = encoder.out.catalog.peek();
			expect(before).toMatchObject({ codedWidth: 1920, codedHeight: 1072 });

			// Resizing in band keeps the alignment, though the re-probed ceiling is a multiple of 16 itself.
			capture.out.display.set({ width: 640, height: 360 });
			await settle();
			expect(encoder.out.resolved.peek()).toMatchObject({ width: 640, height: 352 });
			expect(encoder.out.catalog.peek()).toEqual(before);

			capture.out.display.set({ width: 1920, height: 1080 });
			await settle();
			expect(encoder.out.resolved.peek()).toMatchObject({ width: 1920, height: 1072 });
			expect(encoder.out.catalog.peek()).toEqual(before);
			// The live encoder never saw a size it can't take, even while that was being tested.
			expect(live).toEqual([]);
		} finally {
			unsubscribe();
			encoder.close();
			for (const mock of mocks) mock.mockRestore();
		}
	});
}

// Run `fn` as Firefox 157, whose encoders only work in software here, with H.264 and VP8 available.
async function asFirefox(fn: () => Promise<void>): Promise<void> {
	const userAgent = Object.getOwnPropertyDescriptor(navigator, "userAgent");
	Object.defineProperty(navigator, "userAgent", { configurable: true, value: "Mozilla/5.0 Firefox/157.0" });
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported:
			config.hardwareAcceleration === "prefer-software" &&
			(config.codec.startsWith("avc1") || config.codec === "vp8"),
	}));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const error = spyOn(console, "error").mockImplementation(() => {});
	try {
		await fn();
	} finally {
		probe.mockRestore();
		warn.mockRestore();
		error.mockRestore();
		if (userAgent) Object.defineProperty(navigator, "userAgent", userAgent);
		else Reflect.deleteProperty(navigator, "userAgent");
	}
}

// A capture that only needs a codec chosen.
function stillCapture() {
	return {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
}

test("Firefox software H.264 that emits nothing before flush is skipped for VP8", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.delay = (codec) => (codec === "vp8" ? 0 : Number.POSITIVE_INFINITY);
	await asFirefox(async () => {
		const encoder = new Encoder("video", { enabled: true, capture: stillCapture() as never });
		try {
			await settle();
			expect(encoder.out.resolved.peek()?.codec).toBe("vp8");
			expect(console.warn).toHaveBeenCalledWith(expect.stringContaining("avc1.42E01E"));
			// Trying a new bitrate first could flush what they held back, and hide it.
			const refused = FakeVideoEncoder.instances.filter(({ configs }) => configs[0]?.codec.startsWith("avc1"));
			expect(refused.length).toBeGreaterThan(0);
			expect(refused.filter(({ configs }) => configs.length > 1)).toEqual([]);
		} finally {
			encoder.close();
		}
	});
});

test("Firefox software H.264 that emits while the probe still feeds it is kept", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.delay = () => 3;
	await asFirefox(async () => {
		const encoder = new Encoder("video", { enabled: true, capture: stillCapture() as never });
		try {
			await settle();
			expect(encoder.out.resolved.peek()?.codec).toBe("avc1.640028");
		} finally {
			encoder.close();
		}
	});
});

test("an explicit H.264 request on Firefox leaves no codec when every profile buffers", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.delay = (codec) => (codec === "vp8" ? 0 : Number.POSITIVE_INFINITY);
	await asFirefox(async () => {
		const encoder = new Encoder("video", {
			enabled: true,
			capture: stillCapture() as never,
			config: { codec: "avc1" },
		});
		try {
			await settle();
			expect(encoder.out.resolved.peek()).toBeUndefined();
			// No codec fits, so `<moq-publish>` must stop waiting on this rendition to announce.
			expect(encoder.settled.peek()).toBe(true);
		} finally {
			encoder.close();
		}
	});
});

test("another browser's software H.264 that emits only at flush is kept", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	// A hardware encoder may emit only once it has taken several frames, so outside Firefox's
	// software H.264 emitting nothing before flush proves nothing.
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.hardwareAcceleration === "prefer-software" && config.codec.startsWith("avc1"),
	}));
	const encoder = new Encoder("video", { enabled: true, capture: stillCapture() as never });
	try {
		await settle();
		expect(encoder.out.resolved.peek()?.codec).toBe("avc1.640028");
	} finally {
		encoder.close();
		probe.mockRestore();
	}
});

test("an encoder that ignores the requested Annex B format is skipped for the next codec", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	// Safari 26: HEVC is supported, but its chunks come out length-prefixed (a 59-byte first NAL in the
	// recorded sample). H.264 honors Annex B.
	FakeVideoEncoder.lengthPrefixed = (codec) => (codec.startsWith("hev1") ? 59 : undefined);
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("hev1") || config.codec === "vp8",
	}));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	try {
		await settle();
		expect(probe.mock.calls.some(([config]) => config.codec.startsWith("hev1"))).toBe(true);
		expect(encoder.out.resolved.peek()?.codec).toBe("vp8");
		expect(warn).toHaveBeenCalledWith(expect.stringContaining("Annex B"));
	} finally {
		encoder.close();
		probe.mockRestore();
		warn.mockRestore();
	}
});

// A 256-511 byte first NAL has a length prefix of `00 00 01 xx`, which reads as an Annex B start code.
// The description still marks the output as length-prefixed.
test("a length prefix that reads as a start code is still refused", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.lengthPrefixed = (codec) => (codec.startsWith("hev1") ? 300 : undefined);
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("hev1") || config.codec === "vp8",
	}));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	try {
		await settle();
		expect(probe.mock.calls.some(([config]) => config.codec.startsWith("hev1"))).toBe(true);
		expect(encoder.out.resolved.peek()?.codec).toBe("vp8");
		expect(warn).toHaveBeenCalledWith(expect.stringContaining("Annex B"));
	} finally {
		encoder.close();
		probe.mockRestore();
		warn.mockRestore();
	}
});

test("an HEVC-only encoder that ignores Annex B leaves no codec rather than falling back at runtime", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.lengthPrefixed = (codec) => (codec.startsWith("hev1") ? 59 : undefined);
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("hev1"),
	}));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const error = spyOn(console, "error").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never, config: { codec: "hev1" } });
	try {
		await settle();
		expect(encoder.out.resolved.peek()).toBeUndefined();
		expect(encoder.settled.peek()).toBe(true);
	} finally {
		encoder.close();
		probe.mockRestore();
		warn.mockRestore();
		error.mockRestore();
	}
});

test("software-only AV1 is refused even when explicitly requested", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("av01") && config.hardwareAcceleration === "prefer-software",
	}));
	const error = spyOn(console, "error").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1920, height: 1080 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never, config: { codec: "av01" } });
	try {
		await settle();
		expect(probe).toHaveBeenCalled();
		expect(probe.mock.calls.some(([config]) => config.hardwareAcceleration === "prefer-software")).toBe(false);
		expect(encoder.out.resolved.peek()).toBeUndefined();
		expect(error).toHaveBeenCalled();
		// No codec fits, so `<moq-publish>` must stop waiting on this rendition to announce.
		expect(encoder.settled.peek()).toBe(true);
	} finally {
		encoder.close();
		probe.mockRestore();
		error.mockRestore();
	}
});

test.each([
	["a manual canvas track", { getSettings: () => ({ frameRate: 0 }), getConstraints: () => ({}) }],
	["a frame stream with no nominal rate", { frames: new ReadableStream<VideoFrame>(), frameRate: 0 }],
] as const)("%s defaults to 30 fps", async (_, source) => {
	using _videoEncoder = installFakeVideoEncoder();
	const capture = {
		in: { source: new Signal(source) },
		out: { display: new Signal({ width: 320, height: 180 }) },
	};
	const encoder = new Encoder("video", { capture: capture as never });
	try {
		await settle();
		expect(encoder.out.resolved.peek()?.framerate).toBe(30);

		encoder.config.set({ frameRate: 23.976 });
		await settle();
		expect(encoder.out.resolved.peek()?.framerate).toBe(23.976);
	} finally {
		encoder.close();
	}
});

test.each([0, -1, NaN, Infinity])("refuses an explicit frameRate of %p before probing", async (frameRate) => {
	using _videoEncoder = installFakeVideoEncoder();
	using error = spyOn(console, "error").mockImplementation(() => {});
	using probe = spyOn(FakeVideoEncoder, "isConfigSupported");
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 320, height: 180 }) },
	};
	const encoder = new Encoder("video", { capture: capture as never, config: { frameRate } });
	try {
		await settle();
		expect(encoder.settled.peek()).toBe(true);
		expect(encoder.out.resolved.peek()).toBeUndefined();
		expect(error.mock.calls.flat()).toContainEqual(
			new Error(`frameRate must be a finite number greater than 0: ${frameRate}`),
		);
		expect(probe).not.toHaveBeenCalled();

		encoder.config.set({ frameRate: 24 });
		await settle();
		expect(encoder.out.resolved.peek()?.framerate).toBe(24);

		probe.mockClear();
		encoder.config.set({ frameRate });
		await settle();
		expect(encoder.out.resolved.peek()).toBeUndefined();
		expect(probe).not.toHaveBeenCalled();
	} finally {
		encoder.close();
	}
});

// Regression: only the codec probe and `maxScale` settled the encoder on failure, so a knob that broke
// resolution later (a negative bitrate) held `<moq-publish>`'s announce forever.
for (const invalid of [{ bitrateScale: -1 }, { join: Duration.millis(0) }] satisfies Config[]) {
	test(`an invalid knob settles the encoder without a config: ${Object.keys(invalid)[0]}`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		const error = spyOn(console, "error").mockImplementation(() => {});
		const capture = {
			in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
			out: { display: new Signal({ width: 1920, height: 1080 }) },
		};
		const config = new Signal<Config | undefined>(invalid);
		const probe = spyOn(FakeVideoEncoder, "isConfigSupported");
		const encoder = new Encoder("video", { enabled: true, capture: capture as never, config });
		try {
			await settle();
			expect(encoder.out.catalog.peek()).toBeUndefined();
			expect(encoder.settled.peek()).toBe(true);
			expect(error).toHaveBeenCalled();
			// Refused before the browser could coerce it into an unsigned bitrate.
			expect(probe).not.toHaveBeenCalled();

			// Fixing the knob clears the failure and resolves a config.
			config.set(undefined);
			await settle();
			expect(encoder.out.catalog.peek()).toBeDefined();
			expect(encoder.settled.peek()).toBe(true);
		} finally {
			encoder.close();
			error.mockRestore();
			probe.mockRestore();
		}
	});
}

test("screen encoders default to logical pixels without scaling an already reduced capture twice", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const capture = {
		in: {
			source: new Signal({
				scale: 2,
				track: {
					getSettings: () => ({ frameRate: 30 }),
					getConstraints: () => ({}),
					getCapabilities: () => ({ width: { max: 5120 }, height: { max: 2880 } }),
				},
			}),
		},
		out: { display: new Signal({ width: 5120, height: 2880, scale: 2 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	try {
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 2560, height: 1440 });
		capture.out.display.set({ width: 2560, height: 1440, scale: 2 });
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 2560, height: 1440 });

		capture.out.display.set({ width: 5120, height: 2880, scale: 2 });
		await settle();
		capture.out.display.set({ width: 5120, height: 2880, scale: 1 });
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 5120, height: 2880 });
		capture.out.display.set({ width: 5120, height: 2880, scale: 2 });
		encoder.config.set({ maxScale: 1 });
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 5120, height: 2880 });
		encoder.config.set({ maxPixels: 1920 * 1080 });
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 1920, height: 1080 });
	} finally {
		encoder.close();
	}
});

for (const version of [140, 142, 143, 152]) {
	test(`Firefox ${version} uses trustworthy hardware probes only`, async () => {
		using _videoEncoder = installFakeVideoEncoder();
		const userAgent = Object.getOwnPropertyDescriptor(navigator, "userAgent");
		Object.defineProperty(navigator, "userAgent", {
			configurable: true,
			value: `Mozilla/5.0 Firefox/${version}.0`,
		});
		FakeVideoEncoder.delay = () => 0;
		const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async () => ({
			supported: true,
		}));
		const capture = {
			in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
			out: { display: new Signal({ width: 1920, height: 1080 }) },
		};
		const encoder = new Encoder("video", { enabled: true, capture: capture as never });
		try {
			await settle();
			expect(encoder.out.resolved.peek()?.hardwareAcceleration).toBe(
				version < 143 ? "prefer-software" : "prefer-hardware",
			);
			if (version < 143) expect(encoder.out.resolved.peek()?.codec.startsWith("avc1")).toBe(true);
		} finally {
			encoder.close();
			probe.mockRestore();
			if (userAgent) Object.defineProperty(navigator, "userAgent", userAgent);
			else Reflect.deleteProperty(navigator, "userAgent");
		}
	});
}

test("frame sources retain their dimensions and nominal frame rate", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const frames = new ReadableStream<VideoFrame>();
	const capture = {
		in: { source: new Signal({ frames, frameRate: 24 }) },
		out: { display: new Signal({ width: 1920, height: 1080 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	try {
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 1920, height: 1080, framerate: 24 });
	} finally {
		encoder.close();
		await frames.cancel();
	}
});

// A viewer released before `enabled` keeps selecting a disabled rendition, so the last picture it
// decodes has to be black rather than a frozen frame. The rendition stays in the catalog with its last
// config, even once the capture is released.
test.each(["sent", "dropped", "switch"])("disable reserves the black keyframe timestamp (%s)", async (mode) => {
	const encoded: { timestamp: number; keyFrame: boolean; black: boolean }[] = [];

	class RecordingVideoFrame {
		readonly timestamp: number;
		readonly black: boolean;
		constructor(data: unknown, init?: { timestamp?: number }) {
			this.timestamp = init?.timestamp ?? 0;
			this.black = data instanceof Uint8Array && data[0] === 0x10;
		}
		close(): void {}
	}

	class RecordingVideoEncoder {
		state: CodecState = "unconfigured";
		#output: VideoEncoderInit["output"];
		#codec?: string;
		#last = 0;

		constructor(init: VideoEncoderInit) {
			this.#output = init.output;
		}

		static async isConfigSupported(config: VideoEncoderConfig): Promise<{ supported: boolean }> {
			return { supported: config.codec.startsWith("avc1") };
		}

		configure(config: VideoEncoderConfig): void {
			this.state = "configured";
			this.#codec = config.codec;
		}

		encode(frame: { timestamp: number; black?: boolean }, options?: VideoEncoderEncodeOptions): void {
			this.#last = frame.timestamp;
			encoded.push({ timestamp: frame.timestamp, keyFrame: !!options?.keyFrame, black: !!frame.black });
		}

		// Emits the newest frame, and reports the configured codec as Chrome does.
		async flush(): Promise<void> {
			if (mode === "dropped" && encoded.at(-1)?.black) return;
			const chunk = { type: "key", timestamp: this.#last, ...ANNEX_B };
			this.#output(chunk as never, { decoderConfig: { codec: this.#codec } } as never);
		}

		close(): void {
			this.state = "closed";
		}
	}

	const original = Object.getOwnPropertyDescriptor(globalThis, "VideoEncoder");
	Object.defineProperty(globalThis, "VideoEncoder", {
		configurable: true,
		value: RecordingVideoEncoder,
		writable: true,
	});
	const videoFrame = Object.getOwnPropertyDescriptor(globalThis, "VideoFrame");
	Object.defineProperty(globalThis, "VideoFrame", {
		configurable: true,
		value: RecordingVideoFrame,
		writable: true,
	});

	class Frame {
		readonly timestamp: number;
		constructor(timestamp: number) {
			this.timestamp = timestamp;
		}
		clone(): Frame {
			return new Frame(this.timestamp);
		}
		close(): void {}
	}

	let controller!: ReadableStreamDefaultController<VideoFrame>;
	const fanout = new Distributor(
		new ReadableStream<VideoFrame>({
			start: (c) => {
				controller = c;
			},
		}),
		{ clone: (frame) => frame.clone(), release: (frame) => frame.close() },
	);

	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO });
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const source = new Signal<unknown>({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) });
	const capture = {
		in: { source },
		out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(fanout) },
	};
	const enabled = new Signal(true);
	const encoder = new Encoder("video", {
		enabled,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: capture as never,
	});

	try {
		await settle();
		const before = encoder.out.catalog.peek();
		expect(before?.codedWidth).toBe(Catalog.u53(640));
		expect(before?.enabled).toBeUndefined();

		for (const millis of [0, 33, 66]) {
			controller.enqueue(new Frame(millis * 1000) as unknown as VideoFrame);
			await clock.advance(PROBE);
		}
		expect(encoded.filter((frame) => frame.black)).toEqual([]);

		if (mode === "switch") {
			// Disable before the new camera delivers its opening picture.
			capture.out.frames.set(new Distributor<VideoFrame>());
			await settle();
		}
		enabled.set(false);
		await settle();
		expect(encoded.filter((frame) => frame.black)).toEqual([
			{ timestamp: 66_000 + 33_333, keyFrame: true, black: true },
		]);
		expect(encoder.out.active.peek()).toBe(false);

		// Muting releases the capture; the rendition keeps advertising what it last published.
		source.set(undefined);
		if (mode === "switch") {
			capture.out.frames.peek().close();
			capture.out.frames.set(fanout);
		}
		await settle();
		const disabled = encoder.out.catalog.peek();
		expect(disabled?.enabled).toBe(false);
		expect(disabled?.codec).toBe(before?.codec);
		expect(disabled?.codedWidth).toBe(before?.codedWidth);

		// Re-enabled before the capture reopens: still the same rendition, still disabled.
		enabled.set(true);
		await settle();
		expect(encoder.out.catalog.peek()).toEqual(disabled);

		source.set({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) });
		await settle();
		expect(encoder.out.catalog.peek()?.enabled).toBeUndefined();
		expect(encoded.filter((frame) => frame.black)).toHaveLength(1);
		controller.enqueue(new Frame(0) as unknown as VideoFrame);
		await clock.advance(PROBE);
		expect(encoded.at(-1)?.timestamp).toBeGreaterThan(99_333);
	} finally {
		encoder.close();
		fanout.close();
		track.finish();
		track.close();
		if (original) Object.defineProperty(globalThis, "VideoEncoder", original);
		else Reflect.deleteProperty(globalThis, "VideoEncoder");
		if (videoFrame) Object.defineProperty(globalThis, "VideoFrame", videoFrame);
		else Reflect.deleteProperty(globalThis, "VideoFrame");
	}
});

// Every browser refuses a bare hint, so probing one only delays the fallback, and a browser that
// accepted it would publish a codec no native player can decode.
test("the probe only offers full codec strings", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async () => ({ supported: false }));
	const error = spyOn(console, "error").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	try {
		await settle();
		const probed = probe.mock.calls.map(([config]) => config.codec);
		expect(probed.length).toBeGreaterThan(0);
		expect(probed.filter((codec) => codec !== "vp8" && !codec.includes("."))).toEqual([]);
		expect(encoder.settled.peek()).toBe(true);
	} finally {
		encoder.close();
		probe.mockRestore();
		error.mockRestore();
	}
});

// The catalog is written before any subscriber starts the real encoder, so it has to carry what the
// bitstream will say from the first announce, not a probe input a native player may refuse.
test("the catalog advertises the codec string a probe encode reports", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	// Refine the configured string, as an encoder that picks its own level would.
	const REPORTED: Record<string, string> = {
		"vp09.00.10.08": "vp09.00.31.08",
		"avc1.640028": "avc1.64001F",
	};
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec in REPORTED,
	}));
	FakeVideoEncoder.report = (codec) => REPORTED[codec];

	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	const advertised: string[] = [];
	const unsubscribe = encoder.out.catalog.subscribe((catalog) => {
		if (catalog) advertised.push(catalog.codec);
	});

	try {
		await settle();
		expect(encoder.out.resolved.peek()?.codec).toBe("vp09.00.10.08");
		expect(encoder.out.catalog.peek()?.codec).toBe("vp09.00.31.08");

		// A codec change re-probes and advertises the new encoder's string.
		encoder.config.set({ codec: "avc1" });
		await settle();
		expect(encoder.out.resolved.peek()?.codec).toBe("avc1.640028");
		// Annex B carries its parameter sets in band, so the catalog says avc3 rather than the
		// avc1 the encoder reports.
		expect(encoder.out.catalog.peek()?.codec).toBe("avc3.64001F");

		// The configured strings were never advertised, not even briefly.
		expect([...new Set(advertised)]).toEqual(["vp09.00.31.08", "avc3.64001F"]);
	} finally {
		unsubscribe();
		encoder.close();
		probe.mockRestore();
	}
});

test("a probe encode that reports no codec string fails loud", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	FakeVideoEncoder.report = () => undefined;
	const error = spyOn(console, "error").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });
	try {
		await settle();
		expect(encoder.out.catalog.peek()).toBeUndefined();
		expect(encoder.settled.peek()).toBe(true);
		expect(error).toHaveBeenCalled();
	} finally {
		encoder.close();
		error.mockRestore();
	}
});

// An encoder may pick its level from the frame rate or bitrate, so the probe encodes with both. The
// bitrate is the ceiling, so a bandwidth grant caps the live encoder without re-probing.
test("the probe encodes with the frame rate and bitrate ceiling", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported");

	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO, priority: 60 });
	const sub = track.subscribe();
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }), frames: new Signal(undefined) },
	};
	const estimate = new Signal<number | undefined>(100_000_000);
	const bandwidth = new Moq.Bandwidth.Allocator(estimate);
	const encoder = new Encoder("video", {
		enabled: true,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: capture as never,
		bandwidth,
	});
	const accepted = () =>
		probe.mock.calls.map(([config]) => config).filter((config) => config.codec.startsWith("avc1"));

	try {
		await settle();
		const first = accepted().at(-1);
		expect(first).toMatchObject({ framerate: 30 });
		// The default cap, the formula moq-video shares: 720p30 H.264 is 4 Mbps.
		expect(first?.bitrate).toBe(3_978_544);
		expect(encoder.out.resolved.peek()?.bitrate).toBe(first?.bitrate);

		// A grant below the ceiling caps the live config but leaves the probe alone.
		const probes = probe.mock.calls.length;
		estimate.set(500_000);
		await settle();
		expect(encoder.out.resolved.peek()?.bitrate).toBe(500_000);
		expect(probe.mock.calls.length).toBe(probes);

		// A frame rate change re-probes with the new rate and its larger ceiling.
		encoder.config.set({ frameRate: 60 });
		await settle();
		expect(probe.mock.calls.length).toBeGreaterThan(probes);
		const second = accepted().at(-1);
		expect(second).toMatchObject({ framerate: 60 });
		// 60 fps costs 1.5x the 30 fps cap.
		expect(second?.bitrate).toBe(5_967_816);
		expect(encoder.out.catalog.peek()?.framerate).toBe(60);
	} finally {
		encoder.close();
		bandwidth.close();
		sub.close();
		probe.mockRestore();
	}
});

// A re-probe keeps the rendition advertised while it runs: dropping it, even for a moment, would
// tell every subscriber the track went away.
test("a re-probe swaps the catalog entry in one update", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported");
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });

	try {
		await settle();
		expect(encoder.out.catalog.peek()?.framerate).toBe(30);

		const published: (number | undefined)[] = [];
		const unsubscribe = encoder.out.catalog.subscribe((catalog) => published.push(catalog?.framerate));
		try {
			// A frame rate change re-probes, and the catalog goes straight from the old entry to the new.
			let probes = probe.mock.calls.length;
			encoder.config.set({ frameRate: 60 });
			await settle();
			expect(probe.mock.calls.length).toBeGreaterThan(probes);
			expect(published).toEqual([60]);

			// A re-probe that lands on the same config leaves the catalog untouched.
			probes = probe.mock.calls.length;
			encoder.config.set({ frameRate: 60, maxPixels: 1280 * 720 });
			await settle();
			expect(probe.mock.calls.length).toBeGreaterThan(probes);
			expect(published).toEqual([60]);
		} finally {
			unsubscribe();
		}
	} finally {
		encoder.close();
		probe.mockRestore();
	}
});

// Drive a live encoder over a recording `VideoEncoder` that outputs every frame it is handed, so the
// track holds real groups: a keyframe of 100 bytes, each delta 60. `run` sends one frame per call
// at `millis` of media time and reads back which frames were forced to be keyframes.
// A captured frame, stamped in microseconds.
class Frame {
	readonly timestamp: number;
	constructor(timestamp: number) {
		this.timestamp = timestamp;
	}
	clone(): Frame {
		return new Frame(this.timestamp);
	}
	close(): void {}
}

class RecordingVideoEncoder {
	// The timestamps (ms) of the test frames the encoder was asked to make keyframes.
	static keys: number[] = [];
	// The bytes of each keyframe and of each other frame.
	static sizes = { key: 100, delta: 60 };

	state: CodecState = "unconfigured";
	#output: VideoEncoderInit["output"];
	#codec?: string;

	constructor(init: VideoEncoderInit) {
		this.#output = init.output;
	}

	static async isConfigSupported(config: VideoEncoderConfig): Promise<{ supported: boolean }> {
		return { supported: config.codec.startsWith("avc1") };
	}

	configure(config: VideoEncoderConfig): void {
		this.state = "configured";
		this.#codec = config.codec;
	}

	// Records the test's frames only, not the probe's, and outputs each a task later as WebCodecs does.
	encode(frame: VideoFrame, options?: VideoEncoderEncodeOptions): void {
		if (!(frame instanceof Frame) && !(frame instanceof FakeVideoFrame && frame.timestamp > 0)) return;
		const key = !!options?.keyFrame;
		if (key) RecordingVideoEncoder.keys.push(frame.timestamp / 1000);
		const type = key ? "key" : "delta";
		const chunk = { type, timestamp: frame.timestamp, byteLength: RecordingVideoEncoder.sizes[type] };
		queueMicrotask(() => this.#output({ ...chunk, copyTo: () => {} } as never, {} as never));
	}

	// Only the probe flushes; report the configured codec, as Chrome does.
	async flush(): Promise<void> {
		const chunk = { type: "key", timestamp: 0, ...ANNEX_B };
		this.#output(chunk as never, { decoderConfig: { codec: this.#codec } } as never);
	}

	close(): void {
		this.state = "closed";
	}
}

// Install the recording encoder and a capture whose frames `send` feeds, one per call.
async function installRecording() {
	RecordingVideoEncoder.keys = [];
	RecordingVideoEncoder.sizes = { key: 100, delta: 60 };
	const original = Object.getOwnPropertyDescriptor(globalThis, "VideoEncoder");
	Object.defineProperty(globalThis, "VideoEncoder", {
		configurable: true,
		value: RecordingVideoEncoder,
		writable: true,
	});
	const videoFrame = Object.getOwnPropertyDescriptor(globalThis, "VideoFrame");
	Object.defineProperty(globalThis, "VideoFrame", { configurable: true, value: FakeVideoFrame, writable: true });

	let controller!: ReadableStreamDefaultController<VideoFrame>;
	const fanout = new Distributor(
		new ReadableStream<VideoFrame>({
			start: (c) => {
				controller = c;
			},
		}),
		{ clone: (frame) => frame.clone(), release: (frame) => frame.close() },
	);

	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) } as never) },
		out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(fanout) },
	};

	const send = async (millis: number) => {
		controller.enqueue(new Frame(millis * 1000) as unknown as VideoFrame);
		await clock.advance(PROBE);
	};

	return {
		capture,
		send,
		keys: RecordingVideoEncoder.keys,
		[Symbol.dispose]() {
			fanout.close();
			if (original) Object.defineProperty(globalThis, "VideoEncoder", original);
			else Reflect.deleteProperty(globalThis, "VideoEncoder");
			if (videoFrame) Object.defineProperty(globalThis, "VideoFrame", videoFrame);
			else Reflect.deleteProperty(globalThis, "VideoFrame");
		},
	};
}

function manualRecordingFanout() {
	let controller!: ReadableStreamDefaultController<VideoFrame>;
	const fanout = new Distributor(
		new ReadableStream<VideoFrame>({
			start: (c) => {
				controller = c;
			},
		}),
		{ clone: (frame) => frame.clone(), release: (frame) => frame.close() },
	);
	return {
		fanout,
		push(timestamp: number) {
			controller.enqueue(new Frame(timestamp) as unknown as VideoFrame);
		},
	};
}

test("camera reopen and device switch keep HD and SD groups monotonic", async () => {
	using _recording = await installRecording();
	const first = manualRecordingFanout();
	const frames = new Signal<Distributor<VideoFrame> | undefined>(first.fanout);
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }), frames },
	};
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("camera-switch.hang"),
		thumbnail: false,
	});
	const hd = new Encoder("hd", { broadcast, capture: capture as never, config: { frameRate: 30 } });
	const sd = new Encoder("sd", {
		broadcast,
		capture: capture as never,
		config: { maxScale: 0.25, frameRate: 15 },
	});
	let current = first;
	let hdViewer: Moq.Track.Subscriber | undefined;
	let sdViewer: Moq.Track.Subscriber | undefined;
	try {
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected a network broadcast");
		hdViewer = net.track("hd").subscribe({ ranges: [{}] });
		sdViewer = net.track("sd").subscribe({ ranges: [{}] });

		first.push(10_000_000);
		await clock.advance(PROBE);
		const firstHd = await hdViewer.recvGroup();
		const firstSd = await sdViewer.recvGroup();
		if (!firstHd || !firstSd) throw new Error("expected the opening groups");
		const firstHdFrame = await firstHd.readFrame();
		const firstSdFrame = await firstSd.readFrame();
		expect(firstHdFrame && Moq.Varint.decode(firstHdFrame.payload)[0]).toBe(10_000_000);
		expect(firstSdFrame && Moq.Varint.decode(firstSdFrame.payload)[0]).toBe(10_000_000);

		// Only HD admits the final picture. Both must still map the new camera onto one timeline.
		first.push(10_020_000);
		await clock.advance(PROBE);
		expect(hd.out.stats.peek().frames).toBe(2);
		expect(sd.out.stats.peek().frames).toBe(1);

		// Reopen the same camera, then switch devices. Each replacement starts its own source clock
		// below the old one, which used to wedge both renditions on their reused track identities.
		for (const [index, timestamp] of [1_000, 2_000].entries()) {
			const next = manualRecordingFanout();
			if (timestamp === 1_000) {
				frames.set(undefined);
				current.fanout.close();
				await settle(100);
			} else {
				current.fanout.close();
			}
			frames.set(next.fanout);
			await settle(100);
			await clock.advance(PROBE);
			next.push(timestamp);
			await clock.advance(PROBE);
			current = next;
			expect(RecordingVideoEncoder.keys).toHaveLength(4 + index * 2);
			const cloned = FakeVideoFrame.all.length;
			next.push(timestamp + 1_000); // Paced out, so no restamped wrapper.
			await clock.advance(PROBE);
			expect(FakeVideoFrame.all).toHaveLength(cloned);
			next.push(timestamp + 33_334);
			await clock.advance(PROBE);
			expect(hd.out.stats.peek().frames).toBe(4 + index * 2);
			expect(sd.out.stats.peek().frames).toBe(3 + index * 2);
			const hdGroup = await hdViewer.recvGroup();
			const sdGroup = await sdViewer.recvGroup();
			if (!hdGroup || !sdGroup) throw new Error("expected a replacement group");
			const hdFrame = await hdGroup.readFrame();
			const sdFrame = await sdGroup.readFrame();
			expect(hdFrame && Moq.Varint.decode(hdFrame.payload)[0]).toBeGreaterThan(10_000_000);
			expect(sdFrame && Moq.Varint.decode(sdFrame.payload)[0]).toBeGreaterThan(10_000_000);
		}

		// Both encoders accepted every replacement frame and advanced their own mapped epoch.
		const keys = RecordingVideoEncoder.keys;
		expect(keys).toHaveLength(6);
		expect(keys[0]).toBe(keys[1]);
		expect(keys[2]).toBe(keys[3]);
		expect(keys[4]).toBe(keys[5]);
		expect(keys[2]).toBeGreaterThan(keys[0]);
		expect(keys[4]).toBeGreaterThan(keys[2]);
		expect(firstHd.start).toBe(10_000_000n);
		expect(firstSd.start).toBe(10_000_000n);
		expect(hd.out.error.peek()).toBeUndefined();
		expect(sd.out.error.peek()).toBeUndefined();
	} finally {
		hdViewer?.close();
		sdViewer?.close();
		hd.close();
		sd.close();
		current.fanout.close();
		broadcast.close();
	}
});

test.each([1_000, 90_000])("a restarted keyframe advances the track at %i Hz in whole microseconds", async (scale) => {
	using _recording = await installRecording();
	const first = manualRecordingFanout();
	const frames = new Signal(first.fanout);
	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale(scale) });
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 640, height: 480 }), frames },
	};
	const encoder = new Encoder("video", {
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: capture as never,
		config: { frameRate: 30 },
	});
	const viewer = track.subscribe({ ranges: [{}] });
	let current = first;
	try {
		await settle();
		first.push(10_000_000);
		await clock.advance(PROBE);
		const opening = await viewer.recvGroup();
		if (!opening) throw new Error("expected the opening group");
		const openingFrame = await opening.readFrame();
		expect(openingFrame && Moq.Varint.decode(openingFrame.payload)[0]).toBe(10_000_000);

		first.push(10_033_333);
		await clock.advance(PROBE);
		const next = manualRecordingFanout();
		frames.set(next.fanout);
		current.fanout.close();
		await settle(100);
		await clock.advance(PROBE);
		next.push(9_999_999);
		await clock.advance(PROBE);
		current = next;
		expect(RecordingVideoEncoder.keys).toHaveLength(2);
		expect(Number.isInteger(RecordingVideoEncoder.keys[1] * 1000)).toBe(true);

		let replacementStart = 0n;
		let replacementTimestamp = 0;
		for (;;) {
			const replacement = await viewer.recvGroup();
			if (!replacement) throw new Error("expected a replacement group");
			const replacementFrame = await replacement.readFrame();
			if (!replacementFrame) continue;
			const [timestamp, payload] = Moq.Varint.decode(replacementFrame.payload);
			if (payload.byteLength === 0) continue;
			replacementStart = replacement.start;
			replacementTimestamp = timestamp;
			break;
		}
		expect(replacementStart).toBeGreaterThan(opening.start);
		expect(replacementTimestamp).toBeGreaterThan(10_000_000);
		expect(encoder.out.error.peek()).toBeUndefined();
	} finally {
		viewer.close();
		encoder.close();
		current.fanout.close();
		rendition.close();
	}
});

/** A rendition with a subscriber. */
function watched(name: string) {
	const track = new Moq.Track.Producer(name, { timescale: Moq.Time.Timescale.MICRO, priority: 60 });
	const subscriber = track.subscribe({ ranges: [{ order: "ascending" }] });
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		track: new Signal(track),
		join: new Signal(undefined),
		close: () => track.close(),
	};
	const broadcast = { video: () => rendition, out: { join: new Signal(undefined) } } as never;
	return { track, subscriber, broadcast };
}

/** Give up the group `encoder`'s track is on, as its connection does once that falls behind. */
function giveUp(bandwidth: Moq.Bandwidth.Allocator, track: Moq.Track.Producer) {
	const newest: Newest = { group: 0n, outstanding: 2, headAcked: true, afterHead: 0, waiting: false, progress: {} };
	cut(bandwidth, { limit: 1, tracks: new Map([[track.demand(), newest]]) });
}

/** One group as a session sends it. */
interface Sent {
	start: bigint;
	stream: Upload;
}

/** Send each group of a watched track over `drop`'s uplink, resetting its stream with it, as a session does. */
function send({ track, subscriber }: ReturnType<typeof watched>, drop: Drop): Sent[] {
	const groups: Sent[] = [];
	const serve = async (group: Moq.Group.Consumer, stream: Upload) => {
		try {
			for (let frame = await group.readFrame(); frame; frame = await group.readFrame()) {
				stream.write(frame.payload.byteLength);
				stream.head ??= stream.written;
			}
			stream.finish();
		} catch {
			stream.reset();
		}
	};
	void (async () => {
		for (let group = await subscriber.recvGroup(); group; group = await subscriber.recvGroup()) {
			const { start } = group;
			const stream = drop.uplink.open(Number(start), { track: track.demand(), group: start });
			groups.push({ start, stream });
			void serve(group, stream);
		}
		// The test ends the track without finishing it.
	})().catch(() => {});
	return groups;
}

// `opus` is what audio, served first, takes of the budget: a floor that leaves video a share of the cut
// rate, or enough to leave it nothing until the link recovers.
for (const [grant, opus] of [
	["a", 64_000],
	["no", 300_000],
] as const) {
	test(`a traced uplink drop resets each queued group once and restarts with ${grant} grant`, async () => {
		using recording = await installRecording();
		// A keyframe takes the new link 0.2 s, behind what already stands on it.
		RecordingVideoEncoder.sizes = { key: 12_000, delta: 600 };
		const reset = spyOn(Container.Legacy.Producer.prototype, "reset");
		const estimate = new Signal<number | undefined>(undefined);
		const bandwidth = new Moq.Bandwidth.Allocator(estimate);
		const audio = new Moq.Track.Producer("audio", { priority: 80 });
		const listener = audio.subscribe();
		const share = bandwidth.reserve(audio.demand(), opus);
		const reserve = spyOn(bandwidth, "reserve");
		const granted = () => (reserve.mock.results[0]?.value as Moq.Bandwidth.Reservation | undefined)?.peek();
		const hd = watched("hd");
		const sd = watched("sd");
		const capture = recording.capture as never;
		const encoders = [new Encoder("hd", { broadcast: hd.broadcast, capture, bandwidth })];
		const drop = new Drop();
		const sent = [send(hd, drop), send(sd, drop)];
		const budget = new Budget();
		const rates: number[] = [];
		const grants: (number | undefined)[] = [];
		/** The later cuts of the budget made with a replacement keyframe still crossing. */
		let spared = 0;
		try {
			await settle();
			for (let tick = 0; tick < readings.length; tick++) {
				if (tick === CUT - 3) {
					// A second rendition halves the first's share, which drops nothing it queued.
					const before = granted() ?? 0;
					encoders.push(new Encoder("sd", { broadcast: sd.broadcast, capture, bandwidth }));
					await settle();
					expect(granted()).toBeLessThan(before);
				}
				const queued = sent.flatMap(([first]) => (first ? [first.stream] : []));
				const reading = await drop.next(queued.map((stream) => ({ stream, share: 1 / queued.length })));
				const rate = budget.next(reading);
				estimate.set(rate);
				if (budget.limit !== undefined) {
					cut(bandwidth, { limit: budget.limit, tracks: reading.egress.tracks });
					const crossing = sent.some((groups) => {
						const { head = 0, acknowledged, over } = groups.at(-1)?.stream ?? { acknowledged: 0 };
						return groups.length > 1 && !over && acknowledged < head;
					});
					if (tick > CUT && crossing) spared++;
				}
				rates.push(rate);
				// The new shares land before the next captured frame, a task later.
				await clock.advance(PROBE);
				await recording.send(tick * 100);
				grants.push(granted());
				// Each rendition abandons its own group, on the one tick whose backlog stood.
				expect(reset).toHaveBeenCalledTimes(tick < CUT ? 0 : 2);
			}
			// The round trip alone lowered the budget first, which says nothing of what is queued here.
			expect(rates[SWELL]).toBeLessThan(rates[SWELL - 1]);
			if (grant === "no") {
				expect(grants[CUT]).toBe(0);
				expect(recording.keys).not.toContain(CUT * 100);
				// Nothing took the replacement's place on the path meanwhile, so the budget is back at once.
				expect(rates[CUT + 1]).toBeCloseTo(387_000, -4);
			} else {
				expect(grants[CUT]).toBeGreaterThan(0);
				// The replacements outlasted a cut of the budget each, and it recovered behind them.
				expect(spared).toBeGreaterThan(0);
				expect(rates.at(-1)).toBeGreaterThan(200_000);
			}
			// Both renditions restart on a keyframe as soon as they have a grant, which the peer gets.
			const restart = (grant === "no" ? CUT + 1 : CUT) * 100;
			expect(recording.keys.filter((key) => key === restart)).toHaveLength(2);
			for (const [first, second] of sent) {
				expect(first.stream.over).toBe("reset");
				expect(second.start).toBe(BigInt(restart * 1000));
				expect(second.stream.over).toBe("finished");
			}
		} finally {
			for (const encoder of encoders) encoder.close();
			share.close();
			bandwidth.close();
			listener.close();
			audio.close();
			for (const { subscriber, track } of [hd, sd]) {
				subscriber.close();
				track.close();
			}
			reset.mockRestore();
			await settle();
		}
	});
}

/** Outputs a test's frames only when told to, or never, as a realtime encoder drops one. */
class HeldVideoEncoder extends FakeVideoEncoder {
	static live: HeldVideoEncoder | undefined;
	taken: { timestamp: number; type: EncodedVideoChunkType }[] = [];
	#emit: VideoEncoderInit["output"];

	constructor(init: VideoEncoderInit) {
		super(init);
		this.#emit = init.output;
	}

	override encode(frame: unknown, options: VideoEncoderEncodeOptions): void {
		if (!(frame instanceof Frame)) {
			super.encode(frame, options);
			return;
		}
		HeldVideoEncoder.live = this;
		const { timestamp } = frame;
		this.taken.push({ timestamp, type: options.keyFrame ? "key" : "delta" });
	}

	output(millis: number, byteLength: number): void {
		const taken = this.taken.find(({ timestamp }) => timestamp === millis * 1000);
		if (!taken) throw new Error(`no frame was encoded at ${millis} ms`);
		this.#emit({ ...taken, byteLength, copyTo: () => {} } as never, {} as never);
	}
}

test("outputs from before a reset are neither published nor charged, across a dropped frame and another reset", async () => {
	using recording = await installRecording();
	using _videoEncoder = installFakeVideoEncoder();
	using _held = stubGlobals({ VideoEncoder: HeldVideoEncoder });
	FakeVideoEncoder.quantizer = "honored";
	const estimate = new Signal<number | undefined>(1_000_000);
	const bandwidth = new Moq.Bandwidth.Allocator(estimate);
	const { track, subscriber, broadcast } = watched("video");
	const encoder = new Encoder("video", { broadcast, capture: recording.capture as never, bandwidth });
	try {
		await settle();
		expect(encoder.out.resolved.peek()?.bitrateMode).toBe("quantizer");
		await recording.send(0);
		const codec = HeldVideoEncoder.live;
		if (!codec) throw new Error("expected a live video encoder");
		codec.output(0, 1_000);
		// The codec drops 100 without a word, and still holds 200 when its group is abandoned.
		await recording.send(100);
		await recording.send(200);
		giveUp(bandwidth, track);
		await settle();
		await recording.send(300);
		// Then the replacement goes too, before either came out.
		giveUp(bandwidth, track);
		await settle();
		await recording.send(400);
		expect(codec.taken.map(({ type }) => type)).toEqual(["key", "delta", "delta", "key", "key"]);

		const stats = encoder.out.stats.peek();
		codec.output(200, 1_000_000);
		codec.output(300, 1_000_000);
		expect(encoder.out.stats.peek()).toEqual(stats);
		codec.output(400, 1_000);
		await recording.send(500);
		codec.output(500, 100);
		// 2 MB would hold every frame back for 16 seconds.
		expect(codec.taken.at(-1)).toMatchObject({ timestamp: 500_000, type: "delta" });
		expect(encoder.out.stats.peek()).toMatchObject({ frames: 3, bytes: 2_100, keyframes: 2 });
		expect(encoder.out.error.peek()).toBeUndefined();

		const group = await subscriber.recvGroup();
		expect(group?.start).toBe(400_000n);
		for (const timestamp of [400_000, 500_000]) {
			const frame = await group?.readFrame();
			expect(frame && Moq.Varint.decode(frame.payload)[0]).toBe(timestamp);
		}
	} finally {
		encoder.close();
		bandwidth.close();
		subscriber.close();
		track.close();
		HeldVideoEncoder.live = undefined;
		await settle();
	}
});

for (const stop of ["resume", "close", "detach", "track closed", "track replaced"] as const) {
	test(`a stalled final black frame cannot block ${stop}`, async () => {
		using recording = await installRecording();
		const enabled = new Signal(true);
		const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO });
		const rendition = {
			slot: new Signal(undefined),
			config: new Signal(undefined),
			stats: new Signal(undefined),
			failure: new Signal(undefined),
			track: new Signal(track),
			join: new Signal(undefined),
			close: () => {},
		};
		const broadcast = new Signal<Broadcast | undefined>({
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never);
		const encoder = new Encoder("video", {
			enabled,
			capture: recording.capture as never,
			broadcast,
		});
		const pending = Promise.withResolvers<void>();
		const closed = spyOn(RecordingVideoEncoder.prototype, "close");
		let flush: ReturnType<typeof spyOn<RecordingVideoEncoder, "flush">> | undefined;
		try {
			await settle();
			await recording.send(0);
			flush = spyOn(RecordingVideoEncoder.prototype, "flush").mockImplementationOnce(() => pending.promise);
			enabled.set(false);
			await settle();
			expect(flush).toHaveBeenCalledTimes(1);
			const before = closed.mock.calls.length;
			enabled.set(false, true);
			await settle();
			expect(closed.mock.calls.length).toBe(before);
			if (stop === "close") encoder.close();
			else if (stop === "detach") broadcast.set(undefined);
			else if (stop === "track closed") track.close();
			else if (stop === "track replaced")
				rendition.track.set(new Moq.Track.Producer("replacement", { timescale: Moq.Time.Timescale.MICRO }));
			else enabled.set(true);
			await settle();
			expect(closed.mock.calls.length).toBeGreaterThan(before);
			if (stop === "resume") {
				await recording.send(300);
				expect(recording.keys).toContain(300);
			}
		} finally {
			encoder.close();
			track.finish();
			track.close();
			flush?.mockRestore();
			closed.mockRestore();
			pending.resolve();
			await settle();
		}
	});
}

// Closing the broadcast ends its tracks before the encoder hears of it, and most hardware encoders
// still hold a frame then.
for (const [name, order] of [
	["the broadcast", ["broadcast"]],
	["the broadcast, then the encoder,", ["broadcast", "encoder"]],
	["the encoder, then the broadcast,", ["encoder", "broadcast"]],
] as const) {
	for (const codec of ["idle", "holding a frame", "failing", "stuck"] as const) {
		test(`closing ${name} ends the open group with its codec ${codec}`, async () => {
			using recording = await installRecording();
			const broadcast = new Broadcast({
				origin: new Moq.Origin.Producer(),
				name: Moq.Path.from("close.hang"),
				thumbnail: false,
			});
			const encoder = new Encoder("video", { enabled: true, capture: recording.capture as never, broadcast });
			let viewer: Moq.Track.Subscriber | undefined;
			let held: (() => void) | undefined;
			let encode: ReturnType<typeof spyOn<RecordingVideoEncoder, "encode">> | undefined;
			let flush: ReturnType<typeof spyOn<RecordingVideoEncoder, "flush">> | undefined;
			try {
				await settle();
				viewer = broadcast.out.active
					.peek()
					?.track("video")
					.subscribe({ ranges: [{}] });
				await settle();
				await recording.send(0);
				await recording.send(100);
				const group = await viewer?.recvGroup();
				if (!group) throw new Error("expected the open group");

				if (codec !== "idle") {
					const original = RecordingVideoEncoder.prototype.encode;
					encode = spyOn(RecordingVideoEncoder.prototype, "encode").mockImplementation(function (
						this: RecordingVideoEncoder,
						...args
					) {
						held = () => original.apply(this, args);
					});
					await recording.send(200);
				}
				flush = spyOn(RecordingVideoEncoder.prototype, "flush").mockImplementation(async () => {
					if (codec === "failing") throw new Error("flush");
					if (codec === "stuck") await new Promise(() => {});
					held?.();
				});
				expect(group.closed.peek()).toBeUndefined();

				for (const target of order) (target === "broadcast" ? broadcast : encoder).close();
				await settle();

				if (codec === "stuck") {
					expect(group.closed.peek()).toBeUndefined();
					await clock.advance(Container.DELAY_MAX);
					await settle();
				}
				const whole = codec === "idle" || codec === "holding a frame";
				if (!whole) {
					expect(group.closed.peek()).toBeInstanceOf(Error);
					expect(group.end).toBeUndefined();
					return;
				}
				const frames = codec === "idle" ? 2 : 3;
				for (let i = 0; i < frames; i++) {
					const frame = await group.readFrame();
					expect(frame && Moq.Varint.decode(frame.payload)[0]).toBe(i * 100_000);
				}
				expect(await group.readFrame()).toBeUndefined();
				expect(group.end).toBe(BigInt(frames * 100_000));
				expect(await viewer?.recvGroup()).toBeUndefined();
				expect(await viewer?.finished()).toBeDefined();
			} finally {
				viewer?.close();
				encoder.close();
				broadcast.close();
				encode?.mockRestore();
				flush?.mockRestore();
				await settle();
			}
		});
	}
}

// The broadcast lives on, so the group ends right after the last picture written, never past one the
// codec still held.
for (const stop of ["close", "demand gap"] as const) {
	test(`a ${stop} with a frame still in the codec ends the group at the last one written`, async () => {
		using recording = await installRecording();
		const onDemand = new Signal<OnDemand>("retain");
		const broadcast = new Broadcast({
			origin: new Moq.Origin.Producer(),
			name: Moq.Path.from("alone.hang"),
			thumbnail: false,
			onDemand,
		});
		const encoder = new Encoder("video", { enabled: true, capture: recording.capture as never, broadcast });
		let viewer: Moq.Track.Subscriber | undefined;
		let encode: ReturnType<typeof spyOn<RecordingVideoEncoder, "encode">> | undefined;
		try {
			await settle();
			viewer = broadcast.out.active
				.peek()
				?.track("video")
				.subscribe({ ranges: [{}] });
			await settle();
			await recording.send(0);
			await recording.send(100);
			let group = await viewer?.recvGroup();
			if (!group) throw new Error("expected the open group");
			encode = spyOn(RecordingVideoEncoder.prototype, "encode").mockImplementation(() => {});
			await recording.send(200);
			expect(encode).toHaveBeenCalledTimes(1);

			if (stop === "close") encoder.close();
			else {
				viewer?.close();
				onDemand.set("all");
			}
			await settle();
			if (stop === "demand gap") {
				viewer = broadcast.out.active
					.peek()
					?.track("video")
					.subscribe({ ranges: [{ start: 0n }] });
				// The break's marker is delivered first.
				do group = await viewer?.recvGroup();
				while (group && group.start !== 0n);
				if (!group) throw new Error("expected the ended group");
			}
			for (const at of [0, 100_000]) {
				const frame = await group.readFrame();
				expect(frame && Moq.Varint.decode(frame.payload)[0]).toBe(at);
			}
			expect(await group.readFrame()).toBeUndefined();
			expect(group.end).toBe(100_001n);
		} finally {
			viewer?.close();
			encoder.close();
			broadcast.close();
			encode?.mockRestore();
			await settle();
		}
	});
}

test("disabling along with the broadcast ends on the last picture, not a black one", async () => {
	using recording = await installRecording();
	const enabled = new Signal(true);
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("stop.hang"),
		enabled,
		thumbnail: false,
	});
	const encoder = new Encoder("video", { enabled, capture: recording.capture as never, broadcast });
	let viewer: Moq.Track.Subscriber | undefined;
	let flush: ReturnType<typeof spyOn<RecordingVideoEncoder, "flush">> | undefined;
	const encode = spyOn(RecordingVideoEncoder.prototype, "encode");
	try {
		await settle();
		viewer = broadcast.out.active
			.peek()
			?.track("video")
			.subscribe({ ranges: [{}] });
		await settle();
		await recording.send(0);
		await recording.send(100);
		const group = await viewer?.recvGroup();
		flush = spyOn(RecordingVideoEncoder.prototype, "flush").mockImplementation(async () => {});
		encode.mockClear();

		enabled.set(false);
		await settle();
		expect(encode).not.toHaveBeenCalled();
		expect(group?.end).toBe(200_000n);
		expect(await viewer?.recvGroup()).toBeUndefined();
	} finally {
		viewer?.close();
		encoder.close();
		broadcast.close();
		encode.mockRestore();
		flush?.mockRestore();
		await settle();
	}
});

async function recordKeyframes(
	info: Moq.Track.InfoInit,
	run: (ctx: {
		encoder: Encoder;
		track: Moq.Track.Producer;
		send: (millis: number) => Promise<void>;
	}) => Promise<void>,
): Promise<number[]> {
	using recording = await installRecording();

	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO, ...info });
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const encoder = new Encoder("video", {
		enabled: true,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: recording.capture as never,
	});

	try {
		await settle();
		await run({ encoder, track, send: recording.send });
		return recording.keys;
	} finally {
		encoder.close();
		track.finish();
		track.close();
	}
}

test("cut forces a keyframe on the next frame, coalescing requests without spacing them", async () => {
	const keys = await recordKeyframes({}, async ({ encoder, send }) => {
		// The opening keyframe serves a request made before it.
		encoder.cut();
		await send(0);
		await send(100);
		// Several requests before one frame produce one keyframe.
		encoder.cut();
		encoder.cut();
		await send(200);
		// The very next frame can be cut again.
		encoder.cut();
		await send(300);
		await send(400);
	});
	expect(keys).toEqual([0, 200, 300]);
});

test("an in-place camera clock reset starts a new keyframe and keeps cadence", async () => {
	const keys = await recordKeyframes({}, async ({ encoder, send }) => {
		encoder.config.set({ frameRate: 30 });
		await settle();
		await send(10_000);
		await send(10_033);
		await send(0);
		await send(33);
		expect(encoder.out.stats.peek().frames).toBe(4);
		expect(encoder.out.error.peek()).toBeUndefined();
	});
	expect(keys).toHaveLength(2);
	expect(keys[1]).toBeGreaterThan(10_033);
});

test("a paced-out camera frame cannot move the next clock epoch", async () => {
	const reset = (dropped: boolean) =>
		recordKeyframes({}, async ({ encoder, send }) => {
			encoder.config.set({ frameRate: 30 });
			await settle();
			await send(10_000);
			if (dropped) await send(10_010);
			await send(0);
		});
	const uninterrupted = await reset(false);
	expect(uninterrupted).toHaveLength(2);
	expect(await reset(true)).toEqual(uninterrupted);
});

test("a repeated capture timestamp is dropped rather than failing the track", async () => {
	let closed: unknown;
	const keys = await recordKeyframes({}, async ({ encoder, track, send }) => {
		await send(0);
		await send(0);
		encoder.cut();
		await send(100);
		closed = track.closed.peek();
	});
	expect(keys).toEqual([0, 100]);
	expect(closed).toBeUndefined();
});

test("a join over the refresh ratio forces a keyframe on the next frame", async () => {
	const keys = await recordKeyframes({ refresh: { ratio: 2 } }, async ({ track, send }) => {
		const watching = track.subscribe();
		const joined: Moq.Track.Subscriber[] = [];
		try {
			await send(0);
			await send(50);
			// One 60 byte delta is under twice the 100 byte keyframe.
			joined.push(track.subscribe());
			await send(100);
			await send(150);
			await send(200);
			// Four deltas are over it, 200ms after the keyframe.
			joined.push(track.subscribe());
			await send(250);
			// A join after the fresh keyframe reads its group.
			joined.push(track.subscribe());
			await send(300);
		} finally {
			watching.close();
			for (const subscriber of joined) subscriber.close();
		}
	});
	expect(keys).toEqual([0, 250]);
});

test("a join that a written group serves forces no keyframe, even one encoded without a subscriber", async () => {
	const keys = await recordKeyframes({ refresh: { ratio: 2 } }, async ({ encoder, track, send }) => {
		await send(0);
		encoder.cut();
		await send(100);
		// One 60 byte delta is under twice the 100 byte keyframe, so the join reads the open group.
		await send(150);
		const joined = track.subscribe();
		try {
			await send(200);
			await send(250);
		} finally {
			joined.close();
		}
	});
	expect(keys).toEqual([0, 100]);
});

// Groups encoded with nobody watching wait in the cache for a late subscriber's maxDelay, while on
// demand a subscriber finds only what its arrival started.
test.each(["off", "all"] as const)(
	"a late subscriber reaches groups encoded before it arrived unless on demand (%p)",
	async (mode) => {
		const onDemand = mode === "all";
		using recording = await installRecording();
		const broadcast = new Broadcast({
			origin: new Moq.Origin.Producer(),
			name: Moq.Path.from("eager.hang"),
			onDemand: mode,
		});
		const encoder = new Encoder("video", { enabled: true, broadcast, capture: recording.capture as never });
		let late: Moq.Track.Subscriber | undefined;
		try {
			await settle();
			const net = broadcast.out.active.peek();
			if (!net) throw new Error("expected network broadcast");
			expect(encoder.out.active.peek()).toBe(!onDemand);

			await recording.send(0);
			encoder.cut();
			await recording.send(100);
			await recording.send(150);
			expect(recording.keys).toEqual(onDemand ? [] : [0, 100]);

			late = net.track("video").subscribe(within(10_000));
			await settle();
			expect(encoder.out.active.peek()).toBe(true);
			await recording.send(200);

			const ordered = late.ordered();
			const groups: bigint[] = [];
			const firsts: number[] = [];
			for (let i = 0; i < (onDemand ? 1 : 2); i++) {
				const group = await ordered.nextGroup();
				if (!group) throw new Error("expected a group");
				groups.push(group.start);
				const frame = await group.readFrame();
				if (!frame) throw new Error("expected a frame");
				firsts.push(Moq.Varint.decode(frame.payload)[0] / 1000);
			}
			if (onDemand) {
				// The subscriber's arrival started the encoder, so its first frame opened the only group.
				expect(recording.keys).toEqual([200]);
				expect(groups).toEqual([200_000n]);
				expect(firsts).toEqual([200]);
			} else {
				// Both groups were cached before it arrived, and its join forced no fresh keyframe.
				expect(recording.keys).toEqual([0, 100]);
				expect(groups).toEqual([0n, 100_000n]);
				expect(firsts).toEqual([0, 100]);
			}
		} finally {
			late?.close();
			encoder.close();
			broadcast.close();
		}
	},
);

// An HLS export cuts segments on the catalog's join interval and reads the media directly, so an
// on-demand rendition declares its join before anything is encoded and publishes no records.
test("an on-demand rendition declares its join, and a media subscriber starts it", async () => {
	using recording = await installRecording();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("join.hang"),
		onDemand: "all",
	});
	const config = new Signal<Config | undefined>({ join: Duration.millis(3000) });
	const encoder = new Encoder("video", {
		enabled: true,
		broadcast,
		capture: recording.capture as never,
		config,
	});
	const subscribers: { close(): void }[] = [];
	try {
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		expect(encoder.out.active.peek()).toBe(false);

		const catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		subscribers.push(catalog);
		const first = (await catalog.latest())?.value;
		expect(first?.sync?.interval).toEqual(Catalog.u53(3000));
		expect(first?.video?.renditions.video).not.toHaveProperty("hls");

		subscribers.push(net.track("video").subscribe());
		await settle();
		expect(encoder.out.active.peek()).toBe(true);

		// A later join leaves the declared grid alone for this broadcast.
		config.set({ join: Duration.millis(5000) });
		await settle();
		expect((await readCatalog(broadcast))?.sync?.interval).toBe(Catalog.u53(3000));
	} finally {
		for (const subscriber of subscribers) subscriber.close();
		encoder.close();
		broadcast.close();
	}
});

test("the default join is the declared join interval", async () => {
	using recording = await installRecording();
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("default.hang") });
	const encoder = new Encoder("video", { enabled: true, broadcast, capture: recording.capture as never });
	try {
		await settle();
		expect((await readCatalog(broadcast))?.sync?.interval).toBe(Catalog.u53(2000));
	} finally {
		encoder.close();
		broadcast.close();
	}
});

// The declared join interval is the longest group when media is first listed: a 3000ms join
// declares 3000ms, and a live change at 2500ms, after a keyframe at 0, is held to it.
async function liveInterval(changed: Duration): Promise<{ keys: number[]; interval?: number }> {
	using recording = await installRecording();
	const broadcast = new Broadcast({
		enabled: true,
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("interval.hang"),
	});
	const config = new Signal<Config | undefined>({ join: Duration.millis(3000) });
	const encoder = new Encoder("video", { enabled: true, broadcast, capture: recording.capture as never, config });
	try {
		await settle();
		for (let ms = 0; ms < 16000; ms += 100) {
			if (ms === 2500) config.set({ join: changed });
			await recording.send(ms);
		}
		return { keys: [...recording.keys], interval: (await readCatalog(broadcast))?.sync?.interval };
	} finally {
		encoder.close();
		broadcast.close();
	}
}

test("a live join raise is capped at the declared join interval", async () => {
	const capped = { keys: [0, 3000, 6000, 9000, 12000, 15000], interval: 3000 };
	expect(await liveInterval(Duration.millis(6000))).toEqual(capped);
	// Any raise past the declaration stops there, however large.
	expect(await liveInterval(Duration.secs(3600))).toEqual(capped);
	// Within the declaration, a cut applies as asked.
	const cut = await liveInterval(Duration.millis(1000));
	expect(cut.interval).toBe(3000);
	expect(cut.keys.slice(0, 4)).toEqual([0, 2500, 3500, 4500]);
});

// A join of zero would keyframe every frame, so it refuses the rendition like any invalid knob.
test("a join that is not a positive duration refuses the rendition", async () => {
	const error = spyOn(console, "error").mockImplementation(() => {});
	try {
		// A live change at 2500ms stops the encoder already running there.
		expect((await liveInterval(Duration.ZERO)).keys).toEqual([0]);
	} finally {
		error.mockRestore();
	}
});

test("an unwatched rendition reserves nothing and encodes at its configured bitrate", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("unwatched.hang") });
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) } as never) },
		out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(undefined) },
	};
	const bandwidth = new Moq.Bandwidth.Allocator(new Signal<number | undefined>(200_000));
	const encoder = new Encoder("video", { enabled: true, broadcast, capture: capture as never, bandwidth });
	let subscriber: Moq.Track.Subscriber | undefined;
	try {
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		expect(encoder.out.active.peek()).toBe(true);
		const configured = encoder.out.resolved.peek()?.bitrate;
		if (configured === undefined) throw new Error("expected a resolved config");
		expect(configured).toBeGreaterThan(200_000);

		subscriber = net.track("video").subscribe();
		await settle();
		expect(encoder.out.resolved.peek()?.bitrate).toBe(200_000);

		subscriber.close();
		subscriber = undefined;
		await settle();
		expect(encoder.out.active.peek()).toBe(true);
		expect(encoder.out.resolved.peek()?.bitrate).toBe(configured);
	} finally {
		subscriber?.close();
		encoder.close();
		bandwidth.close();
		broadcast.close();
	}
});

test("a failed video encoder disables only its rendition and recovers on a fresh track", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	// Every codec, though not quantizer mode, as Chrome's software H.264.
	using _probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.bitrateMode !== "quantizer",
	}));
	const flush = async () => {
		// Enough for a probe: support for the mode, then for a per-frame quantizer, then a flush.
		for (let i = 0; i < 20; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
	};
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("failure.hang") });
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) } as never) },
		out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(undefined) },
	};
	const estimate = new Signal<number | undefined>(10_000_000);
	const bandwidth = new Moq.Bandwidth.Allocator(estimate);
	const enabled = new Signal(true);
	const encoder = new Encoder("video/hd", { broadcast, capture: capture as never, bandwidth, enabled, config: {} });
	let subscriber: Moq.Track.Subscriber | undefined;
	let siblingSubscriber: Moq.Track.Subscriber | undefined;
	let catalog: Json.Snapshot.Consumer<Catalog.Root> | undefined;
	let recovered: Moq.Track.Subscriber | undefined;
	let announced: Moq.Origin.Following | undefined;
	try {
		await encoder.out.catalog.changed();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		announced = broadcast.in.origin.peek()?.follow(broadcast.name.peek());
		const epoch = announced?.active.peek()?.identity;
		const sibling = broadcast.video("video/sd");
		sibling.config.set({ codec: "avc1.640028", container: { kind: "legacy" } });
		await flush();
		siblingSubscriber = net.track("video/sd").subscribe();
		subscriber = net.track("video/hd").subscribe();
		// It encodes while enabled, so it was already active before anyone subscribed.
		expect(encoder.out.active.peek()).toBe(true);
		await flush();
		const siblingTrack = sibling.track.peek();
		if (!siblingTrack) throw new Error("expected demanded sibling track");
		expect(
			siblingTrack.appendGroup({ payload: new Uint8Array(), timestamp: Moq.Time.Timestamp.fromMicros(0) }).start,
		).toBe(0n);
		catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		expect((await catalog.latest())?.value.video?.renditions["video/hd"]?.enabled).not.toBe(false);
		const live = FakeVideoEncoder.instances.find((instance) => instance.state === "configured");
		if (!live) throw new Error("expected live video encoder");
		const failure = new Error("GPU encoder failed");
		live.fail(failure);
		await flush();
		expect(subscriber.closed.peek()).toBeInstanceOf(Moq.Errors.Dropped);
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);
		expect((await catalog.latest())?.value.video?.renditions["video/hd"]?.enabled).toBe(false);
		expect(encoder.out.active.peek()).toBe(false);
		expect(broadcast.out.active.peek()).toBe(net);
		expect(announced?.active.peek()?.identity).toBe(epoch);
		expect(siblingTrack.closed.peek()).toBeUndefined();
		expect(
			siblingTrack.appendGroup({ payload: new Uint8Array(), timestamp: Moq.Time.Timestamp.fromMicros(1) }).start,
		).toBe(1n);
		const instances = FakeVideoEncoder.instances.length;
		broadcast.audio("audio/new");
		estimate.set(20_000_000);
		enabled.set(false);
		await flush();
		enabled.set(true);
		await flush();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);
		expect(FakeVideoEncoder.instances).toHaveLength(instances);
		expect(broadcast.out.active.peek()).toBe(net);

		// The same capture handed back, as Video.Capture does when its source is released and restored,
		// is a gap rather than a change.
		const source = capture.in.source.peek();
		capture.in.source.set(undefined as never);
		capture.out.display.set(undefined as never);
		await flush();
		expect(encoder.out.error.peek()).toBe(failure);
		capture.in.source.set(source);
		capture.out.display.set({ width: 640, height: 480 });
		await flush();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(FakeVideoEncoder.instances).toHaveLength(instances);

		// Only a changed caller input re-arms it, under a fresh track name.
		// Mutated in place, so the settings object keeps its identity.
		encoder.config.mutate((config) => {
			if (config) config.maxPixels = 320 * 240;
		});
		await flush();
		expect(encoder.out.error.peek()).toBeUndefined();
		const config = (await catalog.latest())?.value.video?.renditions["video/hd"];
		if (!config?.track) throw new Error("expected a recovered track name");
		expect(config.track).not.toBe("video/hd");
		expect(config.enabled).not.toBe(false);
		recovered = net.track(config.track).subscribe();
		await flush();
		expect(encoder.out.active.peek()).toBe(true);
		expect(recovered.closed.peek()).toBeUndefined();
		expect(broadcast.out.active.peek()).toBe(net);
		expect(announced?.active.peek()?.identity).toBe(epoch);
		expect(
			siblingTrack.appendGroup({ payload: new Uint8Array(), timestamp: Moq.Time.Timestamp.fromMicros(2) }).start,
		).toBe(2n);
	} finally {
		subscriber?.close();
		siblingSubscriber?.close();
		catalog?.close();
		recovered?.close();
		encoder.close();
		bandwidth.close();
		announced?.close();
		broadcast.close();
	}
});

test("retry restarts a failed video encoder on a fresh track with the same capture and settings", async () => {
	using recording = await installRecording();
	// Refuses to encode while set, as a GPU process that died does.
	let failure: Error | undefined;
	const encode = RecordingVideoEncoder.prototype.encode;
	using _encode = spyOn(RecordingVideoEncoder.prototype, "encode").mockImplementation(function (
		this: RecordingVideoEncoder,
		...args
	) {
		if (failure && args[0] instanceof Frame) throw failure;
		encode.apply(this, args);
	});
	using probe = spyOn(RecordingVideoEncoder, "isConfigSupported");
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("retry.hang") });
	const config: Config = { maxPixels: 640 * 480 };
	const encoder = new Encoder("video/hd", { broadcast, capture: recording.capture as never, config });
	let first: Moq.Track.Subscriber | undefined;
	let second: Moq.Track.Subscriber | undefined;
	let catalog: Json.Snapshot.Consumer<Catalog.Root> | undefined;
	try {
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		first = net.track("video/hd").subscribe();
		await recording.send(0);
		expect(encoder.out.stats.peek().frames).toBe(1);

		// Healthy, so there is nothing to retry: no probe, and the track carries on.
		const probes = probe.mock.calls.length;
		encoder.retry();
		await settle();
		expect(probe).toHaveBeenCalledTimes(probes);
		expect(first.closed.peek()).toBeUndefined();
		await recording.send(33);
		expect(encoder.out.stats.peek().frames).toBe(2);
		expect(recording.keys).toEqual([0]);

		failure = new Error("GPU encoder failed");
		await recording.send(66);
		await settle();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.out.active.peek()).toBe(false);
		expect(first.closed.peek()).toBeDefined();
		// It stays down until asked.
		failure = undefined;
		await recording.send(100);
		expect(encoder.out.stats.peek().frames).toBe(2);

		encoder.retry();
		await settle();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(encoder.out.active.peek()).toBe(true);
		expect(encoder.config.peek()).toBe(config);
		expect(broadcast.out.active.peek()).toBe(net);
		const rendition = (await catalog.latest())?.value.video?.renditions["video/hd"];
		expect(rendition?.enabled).not.toBe(false);
		if (!rendition?.track) throw new Error("expected a fresh track name");
		expect(rendition.track).not.toBe("video/hd");
		second = net.track(rendition.track).subscribe();
		await recording.send(133);
		expect(encoder.out.stats.peek().frames).toBe(3);
		expect(recording.keys).toEqual([0, 133]);
		expect(second.closed.peek()).toBeUndefined();
	} finally {
		first?.close();
		second?.close();
		catalog?.close();
		encoder.close();
		broadcast.close();
	}
});

test("a failed codec probe reports its error and runs again only on retry", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	using _error = spyOn(console, "error").mockImplementation(() => {});
	let supported = false;
	using probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: supported && config.bitrateMode !== "quantizer",
	}));
	const encoder = new Encoder("video", { capture: stillCapture() as never });
	try {
		await settle();
		const failure = encoder.out.error.peek();
		expect(failure?.message).toBe("no supported codec");
		expect(encoder.failed.peek()).toBe(true);
		const probes = probe.mock.calls.length;
		await settle();
		expect(probe).toHaveBeenCalledTimes(probes);

		// Still unsupported: one more pass over the codecs, then it reports the new failure.
		encoder.retry();
		await settle();
		expect(probe).toHaveBeenCalledTimes(probes * 2);
		expect(encoder.out.error.peek()?.message).toBe("no supported codec");
		expect(encoder.out.error.peek()).not.toBe(failure);

		supported = true;
		encoder.retry();
		await settle();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(encoder.failed.peek()).toBe(false);
		expect(encoder.out.catalog.peek()).toBeDefined();
	} finally {
		encoder.close();
	}
});

test("a closed video encoder ignores retry", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	using _error = spyOn(console, "error").mockImplementation(() => {});
	using probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async () => ({ supported: false }));
	const encoder = new Encoder("video", { capture: stillCapture() as never });
	await settle();
	expect(encoder.out.error.peek()).toBeDefined();
	encoder.close();
	const probes = probe.mock.calls.length;
	encoder.retry();
	await settle();
	expect(encoder.out.error.peek()).toBeUndefined();
	expect(probe).toHaveBeenCalledTimes(probes);
});

// A failure belongs to the network broadcast's track, so a new network broadcast starts without it,
// and with its own maxima.
test("a new network broadcast clears a video encoder failure and its maxima", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	// Every codec, though not quantizer mode, as Chrome's software H.264.
	using _probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.bitrateMode !== "quantizer",
	}));
	const flush = async () => {
		// Enough for a probe: support for the mode, then for a per-frame quantizer, then a flush.
		for (let i = 0; i < 20; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
	};
	const name = new Signal(Moq.Path.from("one.hang"));
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name });
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) } as never) },
		out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(undefined) },
	};
	const encoder = new Encoder("video", { broadcast, capture: capture as never, config: { frameRate: 60 } });
	try {
		await encoder.out.catalog.changed();
		await flush();
		encoder.config.set({ frameRate: 30 });
		await flush();
		expect(encoder.out.catalog.peek()?.framerate).toBe(60);

		const live = FakeVideoEncoder.instances.find((instance) => instance.state === "configured");
		if (!live) throw new Error("expected live video encoder");
		const failure = new Error("GPU encoder failed");
		live.fail(failure);
		await flush();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.out.active.peek()).toBe(false);

		name.set(Moq.Path.from("two.hang"));
		await flush();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(encoder.out.active.peek()).toBe(true);
		const catalog = encoder.out.catalog.peek();
		expect(catalog?.enabled).not.toBe(false);
		expect(catalog?.track).toBeUndefined();
		expect(catalog?.framerate).toBe(30);
	} finally {
		encoder.close();
		broadcast.close();
	}
});

// A track's coded size is a ceiling fixed for its name: a smaller capture resizes in band, opening a
// group whose keyframe carries the new size, and the catalog never hears about it.
test("a shrinking capture resizes in band below the advertised ceiling", async () => {
	const encoded: { width?: number; keyFrame: boolean }[] = [];
	class RecordingVideoEncoder {
		state: CodecState = "unconfigured";
		#output: VideoEncoderInit["output"];
		#config?: VideoEncoderConfig;

		constructor(init: VideoEncoderInit) {
			this.#output = init.output;
		}

		static async isConfigSupported(config: VideoEncoderConfig): Promise<{ supported: boolean }> {
			return { supported: config.codec.startsWith("avc1") };
		}

		configure(config: VideoEncoderConfig): void {
			this.state = "configured";
			this.#config = config;
		}

		// Records the test's frames only, not the probe's.
		encode(frame: VideoFrame, options?: VideoEncoderEncodeOptions): void {
			if (frame instanceof Frame) encoded.push({ width: this.#config?.width, keyFrame: !!options?.keyFrame });
		}

		// Only the probe flushes; report the configured codec, as Chrome does.
		async flush(): Promise<void> {
			const chunk = { type: "key", timestamp: 0, ...ANNEX_B };
			this.#output(chunk as never, { decoderConfig: { codec: this.#config?.codec } } as never);
		}

		close(): void {
			this.state = "closed";
		}
	}

	const original = Object.getOwnPropertyDescriptor(globalThis, "VideoEncoder");
	Object.defineProperty(globalThis, "VideoEncoder", {
		configurable: true,
		value: RecordingVideoEncoder,
		writable: true,
	});
	const videoFrame = Object.getOwnPropertyDescriptor(globalThis, "VideoFrame");
	Object.defineProperty(globalThis, "VideoFrame", { configurable: true, value: FakeVideoFrame, writable: true });

	class Frame {
		readonly timestamp: number;
		constructor(timestamp: number) {
			this.timestamp = timestamp;
		}
		clone(): Frame {
			return new Frame(this.timestamp);
		}
		close(): void {}
	}

	let controller!: ReadableStreamDefaultController<VideoFrame>;
	const fanout = new Distributor(
		new ReadableStream<VideoFrame>({
			start: (c) => {
				controller = c;
			},
		}),
		{ clone: (frame) => frame.clone(), release: (frame) => frame.close() },
	);

	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO });
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) } as never) },
		out: { display: new Signal({ width: 1280, height: 720 }), frames: new Signal(fanout) },
	};
	const encoder = new Encoder("video", {
		enabled: true,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: capture as never,
	});
	const send = async (millis: number) => {
		controller.enqueue(new Frame(millis * 1000) as unknown as VideoFrame);
		await clock.advance(PROBE);
	};

	try {
		await settle();
		const before = encoder.out.catalog.peek();
		expect(before).toMatchObject({ codedWidth: 1280, codedHeight: 720 });
		await send(0);
		await send(100);

		capture.out.display.set({ width: 640, height: 360 });
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 640, height: 360 });
		expect(encoder.out.catalog.peek()).toEqual(before);
		await send(200);
		await send(300);

		// Back up to the ceiling: still in band.
		capture.out.display.set({ width: 1280, height: 720 });
		await settle();
		await send(400);
		expect(encoder.out.catalog.peek()).toEqual(before);

		expect(encoded).toEqual([
			{ width: 1280, keyFrame: true },
			{ width: 1280, keyFrame: false },
			{ width: 640, keyFrame: true },
			{ width: 640, keyFrame: false },
			{ width: 1280, keyFrame: true },
		]);

		// Outgrowing the ceiling advertises a larger one.
		capture.out.display.set({ width: 1920, height: 1080 });
		await settle();
		expect(encoder.out.catalog.peek()).toMatchObject({ codedWidth: 1920, codedHeight: 1080 });
	} finally {
		encoder.close();
		fanout.close();
		track.finish();
		track.close();
		if (original) Object.defineProperty(globalThis, "VideoEncoder", original);
		else Reflect.deleteProperty(globalThis, "VideoEncoder");
		if (videoFrame) Object.defineProperty(globalThis, "VideoFrame", videoFrame);
		else Reflect.deleteProperty(globalThis, "VideoFrame");
	}
});

// `bitrate` and `framerate` are maxima, so neither a bandwidth grant nor a lowered knob reaches the
// catalog. Only a rise does.
test("the catalog bitrate and frame rate only rise", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO, priority: 60 });
	const sub = track.subscribe();
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {
			track.finish();
			track.close();
		},
	};
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }), frames: new Signal(undefined) },
	};
	const estimate = new Signal<number | undefined>(100_000_000);
	const bandwidth = new Moq.Bandwidth.Allocator(estimate);
	const encoder = new Encoder("video", {
		enabled: true,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture: capture as never,
		bandwidth,
	});

	try {
		await settle();
		const cap = encoder.out.catalog.peek()?.bitrate;
		expect(cap).toBeGreaterThan(500_000);
		expect(encoder.out.catalog.peek()?.framerate).toBe(30);

		// A grant caps the encoder, not the catalog.
		estimate.set(500_000);
		await settle();
		expect(encoder.out.resolved.peek()?.bitrate).toBe(500_000);
		expect(encoder.out.catalog.peek()?.bitrate).toBe(cap);

		// Lowering the knobs retunes the encoder, not the catalog.
		estimate.set(100_000_000);
		encoder.config.set({ maxBitrate: 400_000, frameRate: 15 });
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ bitrate: 400_000, framerate: 15 });
		expect(encoder.out.catalog.peek()).toMatchObject({ bitrate: cap, framerate: 30 });

		// Raising them past the maxima raises the catalog.
		encoder.config.set({ frameRate: 60 });
		await settle();
		expect(encoder.out.catalog.peek()?.framerate).toBe(60);
		expect(encoder.out.catalog.peek()?.bitrate).toBeGreaterThan(cap ?? 0);
	} finally {
		encoder.close();
		bandwidth.close();
		sub.close();
	}
});

// Another slot is another track, so the ceiling and maxima start over there, while returning to a
// slot continues the track it kept. A new network broadcast, or another broadcast, hands over a new slot.
test("each slot keeps its own ceiling and maxima", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	// A broadcast serving its one rendition from one slot, as a network broadcast does.
	const fake = () => {
		const slot = new Signal<Slot | undefined>(new Slot());
		const rendition = () => ({
			config: new Signal(undefined),
			stats: new Signal(undefined),
			failure: new Signal(undefined),
			track: new Signal<Moq.Track.Producer | undefined>(undefined),
			slot,
			join: new Signal(undefined),
			close: () => {},
		});
		return {
			video: rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		};
	};
	const first = fake();
	const broadcast = new Signal<unknown>(first);
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1920, height: 1080 }), frames: new Signal(undefined) },
	};
	const enabled = new Signal(true);
	const encoder = new Encoder("video", {
		enabled,
		broadcast: broadcast as never,
		capture: capture as never,
		config: { frameRate: 60 },
	});

	try {
		await settle();
		encoder.config.set({ frameRate: 30 });
		capture.out.display.set({ width: 1280, height: 720 });
		await settle();
		expect(encoder.out.catalog.peek()).toMatchObject({ codedWidth: 1920, codedHeight: 1080, framerate: 60 });
		const bitrate = encoder.out.catalog.peek()?.bitrate ?? 0;

		broadcast.set(fake());
		// The previous broadcast's probe never describes the new track, even while its own runs.
		for (let i = 0; i < 5; i++) await Promise.resolve();
		expect(encoder.out.catalog.peek()).toBeUndefined();
		await settle();
		expect(encoder.out.catalog.peek()).toMatchObject({ codedWidth: 1280, codedHeight: 720, framerate: 30 });
		expect(encoder.out.catalog.peek()?.bitrate).toBeLessThan(bitrate);

		// Returning to the first broadcast continues its track, so its ceiling and maxima return too.
		broadcast.set(first);
		await settle();
		expect(encoder.out.catalog.peek()).toMatchObject({
			codedWidth: 1920,
			codedHeight: 1080,
			framerate: 60,
			bitrate,
		});

		// A disabled rendition moved to another broadcast advertises nothing there, rather than the
		// last config of the track it left.
		enabled.set(false);
		await settle();
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);
		broadcast.set(fake());
		await settle();
		expect(encoder.out.catalog.peek()).toBeUndefined();
	} finally {
		encoder.close();
	}
});

// A raised knob outruns the probe that validated the live config, so until its re-probe lands the
// live bitrate stays within what the hardware accepted and the catalog advertises.
test("a pending re-probe never raises the live bitrate past the accepted probe", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });

	try {
		await settle();
		const accepted = encoder.out.resolved.peek()?.bitrate;
		expect(accepted).toBeGreaterThan(0);

		encoder.config.set({ frameRate: 60 });
		for (let i = 0; i < 5; i++) await Promise.resolve();
		expect(encoder.out.resolved.peek()?.bitrate).toBe(accepted);

		await settle();
		expect(encoder.out.resolved.peek()?.bitrate).toBeGreaterThan(accepted ?? 0);
	} finally {
		encoder.close();
	}
});

// Outgrowing the ceiling to a size the hardware refuses keeps the accepted ceiling rather than
// leaving a ceiling no probe can satisfy, so the rendition stays up and a shrink recovers in band.
test("an unsupported ceiling growth keeps the accepted ceiling", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("avc1") && config.width <= 1280,
	}));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });

	try {
		await settle();
		const before = encoder.out.catalog.peek();
		expect(before).toMatchObject({ codedWidth: 1280, codedHeight: 720 });

		capture.out.display.set({ width: 1920, height: 1080 });
		await settle();
		expect(warn).toHaveBeenCalled();
		expect(encoder.out.catalog.peek()).toEqual(before);
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 1280, height: 720 });

		capture.out.display.set({ width: 1280, height: 720 });
		await settle();
		expect(encoder.out.catalog.peek()).toEqual(before);
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 1280, height: 720 });
	} finally {
		encoder.close();
		probe.mockRestore();
		warn.mockRestore();
	}
});

// Outgrowing the ceiling while disabled behaves as it does while enabled: the unmute encodes scaled
// to the accepted ceiling instead of staying down.
test("an unsupported ceiling growth while disabled keeps the accepted ceiling", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("avc1") && config.width <= 1280,
	}));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const enabled = new Signal(true);
	const encoder = new Encoder("video", { enabled, capture: capture as never });

	try {
		await settle();
		const before = encoder.out.catalog.peek();
		expect(before).toMatchObject({ codedWidth: 1280, codedHeight: 720 });

		enabled.set(false);
		capture.out.display.set({ width: 1920, height: 1080 });
		await settle();
		enabled.set(true);
		await settle();
		expect(encoder.out.catalog.peek()).toEqual(before);
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 1280, height: 720 });
	} finally {
		encoder.close();
		probe.mockRestore();
		warn.mockRestore();
	}
});

// The scaled fallback only covers a refused size. A codec the hardware refuses still fails loud
// rather than leaving the old codec in place.
test("an unsupported codec fails even after a refused ceiling growth", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("avc1") && config.width <= 1280,
	}));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const error = spyOn(console, "error").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1280, height: 720 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });

	try {
		await settle();
		capture.out.display.set({ width: 1920, height: 1080 });
		await settle();
		expect(encoder.out.resolved.peek()).toMatchObject({ width: 1280, height: 720 });

		encoder.config.set({ codec: "av01" });
		await settle();
		expect(encoder.out.catalog.peek()).toBeUndefined();
		expect(encoder.out.resolved.peek()).toBeUndefined();
	} finally {
		encoder.close();
		probe.mockRestore();
		warn.mockRestore();
		error.mockRestore();
	}
});

// A refused first size commits no ceiling, so a smaller one recovers the rendition.
test("a refused first ceiling recovers at a smaller size", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	const probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.codec.startsWith("avc1") && config.width <= 1280,
	}));
	const error = spyOn(console, "error").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 1920, height: 1080 }) },
	};
	const encoder = new Encoder("video", { enabled: true, capture: capture as never });

	try {
		await settle();
		expect(encoder.out.catalog.peek()).toBeUndefined();
		expect(encoder.settled.peek()).toBe(true);

		encoder.config.set({ maxPixels: 1280 * 720 });
		await settle();
		expect(encoder.out.catalog.peek()).toMatchObject({ codedWidth: 1280, codedHeight: 720 });
	} finally {
		encoder.close();
		probe.mockRestore();
		error.mockRestore();
	}
});

// A decoder follows a resize in band, so outgrowing the advertised size re-probes for a codec that
// covers it and updates the served track in place while the codec string holds. A shrink stays in band.
test("ceiling growth updates the served track in place", async () => {
	using _videoEncoder = installFakeVideoEncoder();
	// Every codec, though not quantizer mode, as Chrome's software H.264.
	using _probe = spyOn(FakeVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
		supported: config.bitrateMode !== "quantizer",
	}));
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("ceiling.hang") });
	const capture = {
		in: { source: new Signal({ getSettings: () => ({ frameRate: 30 }), getConstraints: () => ({}) }) },
		out: { display: new Signal({ width: 640, height: 480 }), frames: new Signal(undefined) },
	};
	const encoder = new Encoder("video", { broadcast, capture: capture as never, config: { frameRate: 60 } });
	const net = broadcast.out.active.peek() ?? (await broadcast.out.active.changed());
	if (!net) throw new Error("expected a network broadcast");
	const catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
	const next = async (done: (config: Catalog.VideoConfig) => boolean) => {
		for (;;) {
			const config = (await catalog.latest())?.value.video?.renditions.video;
			if (config && done(config)) return config;
		}
	};
	try {
		const initial = await next(() => true);
		expect(initial).toMatchObject({ codedWidth: 640, codedHeight: 480, framerate: 60 });
		expect(initial.track).toBeUndefined();

		capture.out.display.set({ width: 320, height: 240 });
		encoder.config.set({ frameRate: 15 });
		let live = encoder.out.resolved.peek();
		while (live?.width !== 320 || live.framerate !== 15) live = await encoder.out.resolved.changed();
		expect(encoder.out.catalog.peek()).toMatchObject({ codedWidth: 640, codedHeight: 480, framerate: 60 });

		capture.out.display.set({ width: 1280, height: 720 });
		const grown = await next((config) => config.codedWidth === 1280);
		expect(grown).toMatchObject({ codec: initial.codec, codedHeight: 720, framerate: 60 });
		expect(grown.track).toBeUndefined();
		expect(broadcast.out.active.peek()).toBe(net);
	} finally {
		catalog.close();
		encoder.close();
		broadcast.close();
	}
});

// Changing a video rendition's codec identity (either an explicit codec change or a resize whose
// re-probe reports a different codec level string) drains the old encoder's open group whole onto
// the old track instead of reconfiguring in place, while the restarted encoder begins on the new
// track under the new identity.
for (const trigger of ["explicit codec change", "resize changing codec level"] as const) {
	for (const codec of ["holding a frame", "failing", "stuck"] as const) {
		test(`${trigger} ends the old track's open group with its codec ${codec}`, async () => {
			using recording = await installRecording();
			const originalEncode = RecordingVideoEncoder.prototype.encode;
			const originalConfigure = RecordingVideoEncoder.prototype.configure;
			const originalFlush = RecordingVideoEncoder.prototype.flush;
			const configs = new Map<RecordingVideoEncoder, VideoEncoderConfig[]>();
			let live: RecordingVideoEncoder | undefined;
			let held: (() => void) | undefined;

			const support = spyOn(RecordingVideoEncoder, "isConfigSupported").mockImplementation(async (config) => ({
				supported:
					config.bitrateMode !== "quantizer" &&
					(config.codec.startsWith("avc1") ||
						(trigger === "explicit codec change" && config.codec === "vp8")),
			}));
			const configure = spyOn(RecordingVideoEncoder.prototype, "configure").mockImplementation(function (
				this: RecordingVideoEncoder,
				config: VideoEncoderConfig,
			) {
				const seen = configs.get(this) ?? [];
				seen.push(config);
				configs.set(this, seen);
				originalConfigure.call(this, config);
			});
			const encode = spyOn(RecordingVideoEncoder.prototype, "encode").mockImplementation(function (
				this: RecordingVideoEncoder,
				frame: VideoFrame,
				options?: VideoEncoderEncodeOptions,
			) {
				if (frame instanceof Frame) {
					live ??= this;
					if (this === live && frame.timestamp === 200_000) {
						held = () => originalEncode.call(this, frame, options);
						return;
					}
				}
				originalEncode.call(this, frame, options);
			});
			const flush = spyOn(RecordingVideoEncoder.prototype, "flush").mockImplementation(async function (
				this: RecordingVideoEncoder,
			) {
				if (this === live) {
					if (codec === "failing") throw new Error("flush");
					if (codec === "stuck") await new Promise(() => {});
					held?.();
					return;
				}
				if (trigger === "resize changing codec level") {
					const config = configs.get(this)?.at(-1);
					if (config) {
						const reported = config.width > 640 ? "avc1.640028" : "avc1.64001f";
						originalConfigure.call(this, { ...config, codec: reported });
					}
				}
				await originalFlush.call(this);
			});

			const broadcast = new Broadcast({
				origin: new Moq.Origin.Producer(),
				name: Moq.Path.from("codec-change.hang"),
				thumbnail: false,
			});
			const encoder = new Encoder("video", {
				enabled: true,
				capture: recording.capture as never,
				broadcast,
				config: trigger === "explicit codec change" ? { codec: "avc1" } : undefined,
			});
			let firstViewer: Moq.Track.Subscriber | undefined;
			let secondViewer: Moq.Track.Subscriber | undefined;
			try {
				await settle();
				const net = broadcast.out.active.peek();
				if (!net) throw new Error("expected a network broadcast");
				firstViewer = net.track("video").subscribe({ ranges: [{}] });
				await settle();

				await recording.send(0);
				await recording.send(100);
				await recording.send(200);
				const group = await firstViewer.recvGroup();
				if (!group) throw new Error("expected the open group");
				if (!live) throw new Error("expected the live encoder");
				expect(group.closed.peek()).toBeUndefined();

				if (trigger === "explicit codec change") {
					encoder.config.set({ codec: "vp8" });
				} else {
					recording.capture.out.display.set({ width: 1920, height: 1080 });
				}
				await settle();

				const expectedCodec = trigger === "explicit codec change" ? "vp8" : "avc3.640028";
				expect(encoder.out.catalog.peek()?.codec).toBe(expectedCodec);
				const catalog = await readCatalog(broadcast);
				expect(catalog?.video?.renditions.video).toMatchObject({
					codec: expectedCodec,
					track: "video/1",
				});

				// The old VideoEncoder was never reconfigured for the new codec identity.
				const oldConfigs = configs.get(live) ?? [];
				expect(oldConfigs.every((c) => c.codec.startsWith("avc1") && c.width <= 640)).toBe(true);

				// The restarted encoder starts cleanly on the new track even if the old codec is stuck.
				secondViewer = net.track("video/1").subscribe({ ranges: [{}] });
				await settle();
				await recording.send(300);
				const nextGroup = await secondViewer.recvGroup();
				if (!nextGroup) throw new Error("expected the new track's first group");
				expect(nextGroup.start).toBe(300_000n);
				const nextFrame = await nextGroup.readFrame();
				expect(nextFrame && Moq.Varint.decode(nextFrame.payload)[0]).toBe(300_000);

				if (codec === "stuck") {
					expect(group.closed.peek()).toBeUndefined();
					await clock.advance(Container.DELAY_MAX);
					await settle();
				}

				if (codec === "holding a frame") {
					for (let i = 0; i < 3; i++) {
						const frame = await group.readFrame();
						expect(frame && Moq.Varint.decode(frame.payload)[0]).toBe(i * 100_000);
					}
					expect(await group.readFrame()).toBeUndefined();
					expect(group.end).toBe(300_000n);
					expect(await firstViewer.recvGroup()).toBeUndefined();
					expect(await firstViewer.finished()).toBeDefined();
				} else {
					expect(group.closed.peek()).toBeInstanceOf(Error);
					expect(group.end).toBeUndefined();
				}
			} finally {
				firstViewer?.close();
				secondViewer?.close();
				encoder.close();
				broadcast.close();
				support.mockRestore();
				configure.mockRestore();
				encode.mockRestore();
				flush.mockRestore();
				await settle();
			}
		});
	}
}

test("device thumbnails sample only on a join or a due refresh", async () => {
	using recording = await installRecording();
	const original = Object.getOwnPropertyDescriptor(globalThis, "OffscreenCanvas");
	const draws: number[] = [];
	let canvases = 0;
	class Canvas {
		constructor() {
			canvases++;
		}
		getContext() {
			return {
				drawImage(frame: VideoFrame) {
					draws.push(frame.timestamp);
				},
				translate() {},
				scale() {},
				rotate() {},
				setTransform() {},
			};
		}
		async convertToBlob({ type }: ImageEncodeOptions) {
			return new Blob(["image"], { type });
		}
	}
	Object.defineProperty(globalThis, "OffscreenCanvas", { configurable: true, value: Canvas });
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("device.hang"),
		onDemand: "all",
	});
	const enabled = new Signal(true);
	const encoder = new Encoder("video", { broadcast, enabled, capture: recording.capture as never });
	try {
		await settle();
		const entries = Object.entries((await readCatalog(broadcast))?.thumbnail?.renditions ?? {});
		expect(entries).toHaveLength(1);
		const [name, config] = entries[0];
		expect(config).toEqual({ mime: "image/jpeg", width: Catalog.u53(320), height: Catalog.u53(240) });
		expect(canvases).toBe(0);
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("no broadcast");
		const reader = net.track(name).subscribe();
		await settle();
		await recording.send(1);
		await settle();
		expect(draws).toEqual([1000]);
		// A fetch reads the newest still to its group's end, so that must not wait for the next one.
		const still = await reader.recvGroup();
		expect(await still?.readFrame()).toBeDefined();
		expect(still?.done).toBe(true);
		const refresh = reader.refresh();
		await recording.send(2);
		await clock.advance(Duration.secs(4));
		expect(draws).toEqual([1000]);
		await clock.advance(Duration.secs(1));
		await recording.send(5002);
		await refresh;
		expect(draws).toEqual([1000, 5002000]);
		reader.close();
		await settle();
		await recording.send(6000);
		expect(draws).toHaveLength(2);
		enabled.set(false);
		await settle();
		expect((await readCatalog(broadcast))?.thumbnail).toBeUndefined();
	} finally {
		encoder.close();
		broadcast.close();
		if (original) Object.defineProperty(globalThis, "OffscreenCanvas", original);
		else Reflect.deleteProperty(globalThis, "OffscreenCanvas");
	}
});

test("thumbnail false leaves device video alone", async () => {
	using recording = await installRecording();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("device.hang"),
		thumbnail: false,
	});
	const encoder = new Encoder("video", { broadcast, capture: recording.capture as never });
	try {
		await settle();
		const catalog = await readCatalog(broadcast);
		expect(catalog?.video).toBeDefined();
		expect(catalog?.thumbnail).toBeUndefined();
	} finally {
		encoder.close();
		broadcast.close();
	}
});

test("simulcast shares one upright thumbnail across encoder removal", async () => {
	using recording = await installRecording();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("portrait.hang"),
		rotation: 90,
	});
	const props = { broadcast, capture: recording.capture as never };
	const first = new Encoder("video/hd", props);
	const second = new Encoder("video/sd", props);
	try {
		await settle();
		const entries = Object.values((await readCatalog(broadcast))?.thumbnail?.renditions ?? {});
		expect(entries.map(({ width, height }) => [width, height])).toEqual([[Catalog.u53(240), Catalog.u53(320)]]);
		first.close();
		await settle();
		expect(Object.values((await readCatalog(broadcast))?.thumbnail?.renditions ?? {})).toEqual(entries);
	} finally {
		first.close();
		second.close();
		broadcast.close();
	}
});
