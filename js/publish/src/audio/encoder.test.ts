import { afterEach, beforeEach, describe, expect, mock, spyOn, test } from "bun:test";
import * as Browser from "@moq/browser";
import { Duration, type Installed, Instant, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FakeAudioData, FakeAudioDecoder, FakeAudioEncoder, samplesOf, stubGlobals } from "@moq/common/media.test";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { Signal } from "@moq/signals";
import { Broadcast } from "../broadcast.ts";
import type { AudioFrame, Format } from "./capture.ts";
import { type Codec, Encoder, groupSpacing, resolve, toEncoderConfig } from "./encoder.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

/** Set the test's Manual clock to `ms`, moved forward the way a mocked `performance.now()` was. */
function manualAt(ms: number) {
	const set = (to: number) => clock.jump(Duration.millis(to).sub(clock.now().since(Instant.ZERO)));
	set(ms);
	return { set, close: () => {}, [Symbol.dispose]: () => {} };
}

// Bun does not load Vite's worklet URL imports from the public audio entrypoint.
mock.module("./capture-worklet.ts?worklet", () => ({ default: async () => "blob:fake-capture" }));

const Audio = await import("./index.ts");

// A live join reaching `ms` back, whose groups stay wanted that long.
const within = (ms: number): Moq.Track.Subscription => ({
	ranges: [{ start: { live: { min: null, max: Duration.millis(ms) } } }],
});

const captured: Format = { sampleRate: 48_000, channelCount: 2 };

describe("resolve", () => {
	test("keeps resolution out of the public audio namespace", () => {
		// @ts-expect-error Resolution is internal to the encoder.
		expect(Audio.resolve).toBeUndefined();
	});

	test("the default Opus catalog declares the RFC 7845 preroll", () => {
		// 80ms per RFC 7845 section 4.6, matching WARMUP in rs/moq-mux/src/codec/opus/mod.rs.
		expect(Number(resolve(captured, "opus").catalog.warmup)).toBe(80);
	});

	// The exact frame duration is not a jitter hint.
	test("keeps a 2.5ms Opus frame exact without a catalog hint", () => {
		const resolved = resolve(captured, { mime: "opus", frameDuration: Duration.millis(2.5) });
		expect(resolved.frameDuration).toEqual(Duration.micros(2_500));
		expect(resolved.catalog.jitter).toBeUndefined();
	});

	test("carries every Opus frame duration", () => {
		for (const millis of [2.5, 5, 10, 20, 40, 60]) {
			const resolved = resolve(captured, { mime: "opus", frameDuration: Duration.millis(millis) });
			expect(resolved.frameDuration).toEqual(Duration.micros(millis * 1000));
		}
	});

	// Otherwise AudioEncoder.configure throws instead, by which point the rendition has already
	// been advertised and the failure lands on a subscriber rather than the caller.
	test("rejects a duration Opus cannot encode", () => {
		for (const millis of [2.5005, 15, 0, -20]) {
			expect(() => resolve(captured, { mime: "opus", frameDuration: Duration.millis(millis) })).toThrow();
		}
	});

	// A frame opens a group once it is at least `join` past the open one's start, so groups start a
	// whole number of frames apart: that, not the requested join, is the effective one.
	test("groups start a whole number of frames apart", () => {
		const opus = (frame: number) => resolve(captured, { mime: "opus", frameDuration: Duration.millis(frame) });
		for (const [frame, duration, spacing] of [
			[20, 20, 20],
			[20, 30, 40],
			[60, 20, 60],
			[2.5, 20, 20],
			// A join shorter than a frame opens a group per frame.
			[20, 1, 20],
		] as const) {
			expect(groupSpacing(Duration.millis(duration), opus(frame))).toEqual(Duration.millis(spacing));
		}
		// AAC-LC's 1024 samples at the captured rate.
		const aac = resolve(captured, "aac");
		const frame = (1024 * 1000) / Number(aac.catalog.sampleRate);
		// Durations hold whole nanoseconds, so the spacing matches to the nanosecond.
		expect(groupSpacing(Duration.millis(20), aac).asMillis()).toBeCloseTo(frame, 6);
		expect(groupSpacing(Duration.millis(frame * 3), aac).asMillis()).toBeCloseTo(frame * 3, 6);
	});

	// AAC-LC has a fixed 1024-sample frame, so there is no duration to configure.
	test("leaves AAC without a frame duration", () => {
		const resolved = resolve(captured, "aac");
		expect(resolved.frameDuration).toBeUndefined();
		expect(resolved.catalog.warmup).toBeUndefined();
		expect(resolved.catalog.jitter).toBeUndefined();
	});

	// Chrome on Windows rejects AAC below 96 kbps at 44.1 and 48 kHz, while AAC-LC carries at most
	// 6 bits per sample per channel: 72 kbps for mono at 12 kHz.
	test.each([
		[48_000, 1, 96_000],
		[44_100, 1, 96_000],
		[12_000, 1, 64_000],
		[48_000, 2, 128_000],
	])("defaults AAC at %d Hz with %d channel(s) to %d bps", (sampleRate, channelCount, bitrate) => {
		expect(Number(resolve({ sampleRate, channelCount }, "aac").catalog.bitrate)).toBe(bitrate);
	});

	test("keeps an explicit AAC bitrate", () => {
		const mono: Format = { sampleRate: 48_000, channelCount: 1 };
		expect(Number(resolve(mono, { mime: "aac", bitrate: 64_000 }).catalog.bitrate)).toBe(64_000);
	});
});

describe("toEncoderConfig", () => {
	test("configures voice without DTX", () => {
		const config = toEncoderConfig(resolve(captured, "opus"), "voice", {});
		expect(config.opus).toEqual({ application: "voip", signal: "voice", frameDuration: 20_000 } as never);
	});

	test("tunes music, and leaves a kindless source to the browser", () => {
		const music = toEncoderConfig(resolve(captured, "opus"), "music", {});
		expect(music.opus).toEqual({ application: "audio", signal: "music", frameDuration: 20_000 } as never);
		const unknown = toEncoderConfig(resolve(captured, "opus"), undefined, {});
		expect(unknown.opus).toEqual({ frameDuration: 20_000 } as never);
	});
});

// Like Chrome's Opus encoder, it emits one chunk per input and stamps each from the first input's
// timestamp plus the audio encoded since, so a jump in input timestamps never reaches the output.
// `LAG` holds that many of the newest chunks until later input pushes them out, a slower codec than
// any browser measured, for the tests that need one. Each chunk carries its first channel's samples
// unencoded, behind `DELAY` samples of priming, which FakeAudioDecoder plays back.
function installFakeWebCodecs() {
	FakeAudioEncoder.instances = [];
	FakeAudioEncoder.probes = [];
	FakeAudioEncoder.probing = undefined;
	FakeAudioEncoder.LAG = 0;
	FakeAudioEncoder.DELAY = 0;
	FakeAudioEncoder.description = undefined;
	return stubGlobals({ AudioEncoder: FakeAudioEncoder, AudioDecoder: FakeAudioDecoder, AudioData: FakeAudioData });
}

// A capture stream that hands over one frame per read. The reader pushes each frame through the
// pipeline before reading again, so a pending read proves the previous frame was fully processed.
class Feed {
	readonly stream: ReadableStream<AudioFrame>;
	readonly #closed = Promise.withResolvers<void>();
	readonly closed = this.#closed.promise;
	#deliver: ((frame: AudioFrame) => void) | undefined;
	#requested!: () => void;
	#request = this.#next();

	constructor() {
		this.stream = new ReadableStream<AudioFrame>(
			{
				cancel: () => this.#closed.resolve(),
				pull: (controller) =>
					new Promise<void>((resolve) => {
						this.#deliver = (frame) => {
							controller.enqueue(frame);
							resolve();
						};
						this.#requested();
					}),
			},
			{ highWaterMark: 0 },
		);
	}

	#next(): Promise<void> {
		return new Promise((resolve) => {
			this.#requested = resolve;
		});
	}

	// Resolves once every frame pushed so far has been processed.
	async drain(): Promise<void> {
		await this.#request;
	}

	async push(frame: AudioFrame): Promise<void> {
		await this.drain();
		this.#request = this.#next();
		this.#deliver?.(frame);
	}
}

function fakeCapture(feed: Feed) {
	return {
		in: { source: new Signal(undefined) },
		out: {
			root: new Signal(undefined),
			format: new Signal<Format>({ sampleRate: 48_000, channelCount: 1 }),
			frames: new Signal({ subscribe: () => feed.stream }),
		},
		blocked: new Signal(undefined),
		failure: new Signal(undefined),
		idle: new Signal<Duration | undefined>(undefined),
		placed: () => yieldNow(),
	};
}

// Resolves on the next AudioEncoder configure; the encoder publishes its pipeline synchronously after.
function configured(): Promise<AudioEncoderConfig> {
	return new Promise((resolve) => {
		FakeAudioEncoder.onConfigure = (config) => {
			FakeAudioEncoder.onConfigure = undefined;
			resolve(config);
		};
	});
}

for (const codec of ["opus", "aac"] as const) {
	test.each(["off", "retain", "overflow", "close"] as const)(
		`${codec} capture during the config probe (%s)`,
		async (mode) => {
			using _webcodecs = installFakeWebCodecs();
			using _clock = manualAt(0);
			const probe = Promise.withResolvers<void>();
			FakeAudioEncoder.probing = probe;
			const feed = new Feed();
			const samples = codec === "opus" ? 960 : 1024;
			const broadcast = new Broadcast({
				origin: new Moq.Origin.Producer(),
				name: Moq.Path.from("startup.hang"),
				onDemand: mode === "retain" ? "retain" : "off",
				maxAge: Duration.millis(mode === "overflow" ? 45 : 1000),
			});
			const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never, config: { codec } });
			let late: Moq.Track.Subscriber | undefined;
			const encode = spyOn(Container.Legacy.Producer.prototype, "encode");
			try {
				for (let i = 0; i < 4; i++) {
					await feed.push({
						timestamp: Duration.secs((i * samples) / 48_000),
						channels: [new Float32Array(samples).fill(i + 1)],
					});
				}
				await feed.drain();
				expect(FakeAudioEncoder.probes).toHaveLength(1);
				expect(encoder.out.catalog.peek()).toBeUndefined();
				if (mode === "close") {
					encoder.close();
					probe.resolve();
					await settle();
					expect(FakeAudioEncoder.instances).toHaveLength(0);
					expect(await feed.closed).toBeUndefined();
					return;
				}
				const ready = configured();
				probe.resolve();
				await ready;
				if (mode === "retain") {
					expect(encode).not.toHaveBeenCalled();
					late = broadcast.out.active.peek()?.track("audio").subscribe(within(1000));
					await settle();
				}
				const emitted = encode.mock.calls.map(([chunk]) => samplesOf(chunk)[0]);
				// Audio kept from the start leaves no room before zero to publish AAC's primer.
				const overflowed = codec === "aac" ? [0, 3, 4] : [3, 4];
				expect(emitted).toEqual(mode === "overflow" ? overflowed : [1, 2, 3, 4]);
			} finally {
				probe.resolve();
				encode.mockRestore();
				late?.close();
				encoder.close();
				broadcast.close();
			}
		},
	);
}

for (const onDemand of ["off", "retain"] as const) {
	test(`switching rate retains every quantum and encodes the outgoing track until its subscriber leaves (${onDemand})`, async () => {
		using _webcodecs = installFakeWebCodecs();
		using _clock = manualAt(0);
		const feed = new Feed();
		const capture = fakeCapture(feed);
		const broadcast = new Broadcast({
			origin: new Moq.Origin.Producer(),
			name: Moq.Path.from("switch.hang"),
			onDemand,
		});
		const ready = configured();
		const encoder = new Encoder("audio", { broadcast, capture: capture as never });
		const encode = spyOn(Container.Legacy.Producer.prototype, "encode");
		const probe = Promise.withResolvers<void>();
		const subscriptions: Moq.Track.Subscriber[] = [];
		try {
			await ready;
			const net = broadcast.out.active.peek();
			if (!net) throw new Error("no publication");
			const first = net.track("audio").subscribe(within(1000));
			subscriptions.push(first);
			await settle();
			// Five complete packets prime the new decoder. A half packet still in
			// the framer has to meet the first new-rate quantum at exactly 110 ms.
			await feed.push({ timestamp: Duration.ZERO, channels: [new Float32Array(5280).fill(1)] });
			await feed.drain();
			const original = FakeAudioEncoder.instances[0];
			FakeAudioEncoder.probing = probe;
			FakeAudioEncoder.LAG = 2;
			capture.out.format.set({ sampleRate: 24_000, channelCount: 1 });
			for (let i = 0; i < 3; i++) {
				await feed.push({
					timestamp: Duration.millis(110 + 20 * i),
					channels: [new Float32Array(480).fill(i + 2)],
				});
			}
			await feed.drain();
			expect(encoder.out.catalog.peek()?.sampleRate).toBe(Catalog.u53(48_000));
			expect(original.state).toBe("configured");
			expect(encode).toHaveBeenCalledTimes(6);
			FakeAudioEncoder.LAG = 8;
			const replacement = configured();
			probe.resolve();
			await replacement;
			await settle();
			// The new codec has accepted its backlog but hasn't delivered a packet yet.
			expect(encode).toHaveBeenCalledTimes(6);
			expect(encoder.out.catalog.peek()?.sampleRate).toBe(Catalog.u53(48_000));
			FakeAudioEncoder.LAG = 0;
			await feed.push({ timestamp: Duration.millis(170), channels: [new Float32Array(240).fill(5)] });
			await feed.drain();
			await settle();
			expect(encoder.out.catalog.peek()?.sampleRate).toBe(Catalog.u53(24_000));
			// Existing demand primes the new name before anybody can subscribe to it, and nobody has yet,
			// so the outgoing track keeps going.
			const outgoing = encode.mock.contexts[0];
			const written = (old: boolean) =>
				encode.mock.calls
					.filter((_, i) => (encode.mock.contexts[i] === outgoing) === old)
					.map(([, timestamp]) => Math.round(timestamp.asMillis()));
			const timeline = [0, 20, 40, 60, 80, 100, 120, 140, 160];
			expect(written(false)).toEqual(timeline);
			expect(original.state).toBe("configured");
			const later = (index: number) =>
				feed.push({ timestamp: Duration.millis(180 + 20 * index), channels: [new Float32Array(480).fill(6)] });
			for (let i = 0; i < 3; i++) await later(i);
			await feed.drain();
			// The resampler's lookahead holds the newest frame back.
			expect(written(true)).toEqual([...timeline, 180, 200]);

			subscriptions.push(net.track("audio/1").subscribe(within(1000)));
			await settle();
			expect(written(false)).toEqual([...timeline, 180, 200, 220]);
			const renewed = encode.mock.calls.filter((_, i) => encode.mock.contexts[i] !== outgoing);
			const samples = (index: number) => samplesOf(renewed[index][0]);
			expect(samples(5)[120]).toBeCloseTo(1);
			expect(samples(5)[240]).toBe(2);
			expect(samples(6)[240]).toBe(3);
			expect(samples(7)[240]).toBe(4);

			// Its last subscriber moved on.
			expect(first.closed.peek()).toBeUndefined();
			first.close();
			await settle();
			expect(original.state).toBe("closed");
			await later(3);
			await feed.drain();
			expect(written(true)).toEqual([...timeline, 180, 200]);
			expect(written(false).at(-1)).toBe(240);
		} finally {
			probe.resolve();
			encode.mockRestore();
			for (const sub of subscriptions) sub.close();
			encoder.close();
			broadcast.close();
		}
	});
}

// Drives a channel-count switch, which keeps the outgoing codec running beside the replacement.
async function switching(codec: "opus" | "aac" = "opus") {
	const feed = new Feed();
	const capture = fakeCapture(feed);
	const name = new Signal(Moq.Path.from("switch.hang"));
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name,
		onDemand: "retain",
	});
	const ready = configured();
	const encoder = new Encoder("audio", { broadcast, config: { codec }, capture: capture as never });
	await ready;
	const net = broadcast.out.active.peek();
	if (!net) throw new Error("no publication");
	const listener = net.track("audio").subscribe(within(1000));
	await settle();
	// One codec frame per push.
	const samples = codec === "aac" ? 1024 : 960;
	let pushed = 0;
	const push = async (count: number) => {
		const channels = capture.out.format.peek().channelCount;
		for (let i = 0; i < count; i++, pushed++) {
			clock.jump(Duration.secs(samples / 48_000));
			await feed.push({
				timestamp: Duration.secs((pushed * samples) / 48_000),
				channels: Array.from({ length: channels }, () => new Float32Array(samples).fill(pushed)),
			});
		}
		await feed.drain();
		await settle();
	};
	return {
		broadcast,
		capture,
		encoder,
		listener,
		name,
		push,
		channels: (channelCount: number) => capture.out.format.set({ sampleRate: 48_000, channelCount }),
		[Symbol.dispose]() {
			listener.close();
			encoder.close();
			broadcast.close();
		},
	};
}

test("a subscriber that never follows a switch still reaches the outgoing track's end", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await switching();
	await env.push(5);
	const original = FakeAudioEncoder.instances[0];
	env.channels(2);
	await env.push(3);
	expect(env.encoder.out.catalog.peek()?.numberOfChannels).toBe(Catalog.u53(2));
	expect(original.state).toBe("configured");

	await clock.advance(Container.DELAY_MAX);
	await settle();
	expect(original.state).toBe("closed");
	expect(await env.listener.finished()).toBeDefined();
	expect(env.encoder.out.error.peek()).toBeUndefined();
});

// The media timestamp of every frame `group` still delivers, in microseconds.
async function timestamps(group: Moq.Group.Consumer): Promise<number[]> {
	const read: number[] = [];
	for (let frame = await group.readFrame(); frame; frame = await group.readFrame()) {
		read.push(Moq.Varint.decode(frame.payload)[0]);
	}
	return read;
}

// Closing the broadcast ends its tracks before the encoder hears of it, so whatever ends the open
// group has to come from the close itself.
for (const codec of ["opus", "aac"] as const) {
	test.each([0, 2])(`closing the broadcast ends the open group whole (${codec}, codec lag %p)`, async (lag) => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.LAG = lag;
		using env = await switching(codec);
		await env.push(3);
		const group = await env.listener.recvGroup();
		if (!group) throw new Error("expected the open group");
		expect(group.closed.peek()).toBeUndefined();

		env.broadcast.close();
		await settle();

		// What the codec held is written before the end, which is where the submitted audio stops.
		const frame = ((codec === "aac" ? 1024 : 960) * 1_000_000) / 48_000;
		expect(await timestamps(group)).toEqual([0, 1, 2].map((i) => Math.round(i * frame)));
		expect(group.closed.peek()).toBeNull();
		expect(group.end).toBe(BigInt(Math.round(3 * frame)));
		expect(await env.listener.recvGroup()).toBeUndefined();
		expect(await env.listener.finished()).toBeDefined();
	});
}

test.each([
	["broadcast", "encoder"],
	["encoder", "broadcast"],
] as const)("closing the %s and then the %s delivers what the codec holds", async (first, second) => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await switching();
	await env.push(3);
	const [codec] = FakeAudioEncoder.instances;
	const group = await env.listener.recvGroup();
	if (!group) throw new Error("expected the open group");

	env[first].close();
	env[second].close();
	await settle();

	expect(await timestamps(group)).toEqual([0, 20_000, 40_000]);
	expect(group.closed.peek()).toBeNull();
	// An encoder leaving first can't tell the track ends too, so it marks a break a tick before the end.
	expect(group.end).toBe(first === "encoder" ? 59_999n : 60_000n);
	expect(await env.listener.finished()).toBeDefined();
	expect(codec.state).toBe("closed");
	expect(env.encoder.out.error.peek()).toBeUndefined();
});

for (const codec of ["opus", "aac"] as const) {
	test.each([0, 2])(`closing the encoder alone ends the open group whole (${codec}, codec lag %p)`, async (lag) => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.LAG = lag;
		using env = await switching(codec);
		await env.push(3);
		const [running] = FakeAudioEncoder.instances;
		const group = await env.listener.recvGroup();
		if (!group) throw new Error("expected the open group");

		env.encoder.close();
		await settle();

		const frame = ((codec === "aac" ? 1024 : 960) * 1_000_000) / 48_000;
		expect(await timestamps(group)).toEqual([0, 1, 2].map((i) => Math.round(i * frame)));
		expect(group.closed.peek()).toBeNull();
		// The break is marked a tick before the audio ends, and the track stays for another encoder.
		const end = BigInt(Math.round(3 * frame)) - 1n;
		expect(group.end).toBe(end);
		expect((await env.listener.recvGroup())?.start).toBe(end);
		expect(env.listener.closed.peek()).toBeUndefined();
		expect(running.state).toBe("closed");
	});
}

test("closing an encoder draining an AAC break keeps the track open", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await switching("aac");
	await env.push(3);
	const group = await env.listener.recvGroup();
	if (!group) throw new Error("expected the open group");
	const [codec] = FakeAudioEncoder.instances;
	const flush = codec.flush.bind(codec);
	const gate = Promise.withResolvers<void>();
	codec.flush = async () => {
		await gate.promise;
		await flush();
	};

	env.encoder.muted.set(true);
	await settle();
	env.encoder.close();
	gate.resolve();
	await settle(10);
	expect(await timestamps(group)).toEqual([0, 21_333, 42_667]);
	expect(group.end).toBe(63_999n);
	expect(env.listener.closed.peek()).toBeUndefined();
});

test("an encoder replaced while its codec holds frames ends its group at the last one written", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await switching();
	await env.push(3);
	const [codec] = FakeAudioEncoder.instances;
	const group = await env.listener.recvGroup();
	if (!group) throw new Error("expected the open group");

	// A stuck codec is the reason to replace one, so the replacement never waits for it.
	codec.flush = () => new Promise<void>(() => {});
	env.encoder.close();
	await settle();
	expect(group.closed.peek()).toBeUndefined();

	FakeAudioEncoder.LAG = 0;
	const feed = new Feed();
	const replacement = new Encoder("audio", { broadcast: env.broadcast, capture: fakeCapture(feed) as never });
	try {
		await settle();
		expect(codec.state).toBe("closed");
		expect(await timestamps(group)).toEqual([0]);
		expect(group.end).toBe(19_999n);
		await feed.push({ timestamp: Duration.millis(100), channels: [new Float32Array(960)] });
		await feed.drain();
		await settle();
		// On the same track.
		expect((await env.listener.recvGroup())?.start).toBe(100_000n);

		await clock.advance(Container.DELAY_MAX);
		await settle();
		expect(env.listener.closed.peek()).toBeUndefined();
	} finally {
		replacement.close();
	}
});

test.each([
	["fails", ["encoder"]],
	["never answers", ["encoder"]],
	["fails", ["encoder", "broadcast"]],
	["never answers", ["encoder", "broadcast"]],
] as const)("a codec holding frames that %s when closing the %p resets the open group", async (outcome, order) => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await switching();
	await env.push(3);
	const [codec] = FakeAudioEncoder.instances;
	const group = await env.listener.recvGroup();
	if (!group) throw new Error("expected the open group");
	codec.flush = () => (outcome === "fails" ? Promise.reject(new Error("flush")) : new Promise<void>(() => {}));

	for (const target of order) env[target].close();
	await settle();
	if (outcome === "never answers") {
		expect(group.closed.peek()).toBeUndefined();
		await clock.advance(Container.DELAY_MAX);
		await settle();
	}
	expect(group.closed.peek()).toBeInstanceOf(Error);
	expect(group.end).toBeUndefined();
	expect(codec.state).toBe("closed");
	if (order.length > 1) return;

	// The track went with it, so another encoder starts a fresh one.
	const replacement = new Encoder("audio", { broadcast: env.broadcast, capture: fakeCapture(new Feed()) as never });
	try {
		await settle(20);
		expect(replacement.out.catalog.peek()).toBeDefined();
		expect(replacement.out.error.peek()).toBeUndefined();
		const demand = env.broadcast.out.active.peek()?.track("audio/1").subscribe(within(1000));
		await settle();
		expect(demand?.closed.peek()).toBeUndefined();
		expect(replacement.out.active.peek()).toBe(true);
		demand?.close();
	} finally {
		replacement.close();
	}
});

test.each([false, true])(
	"closing the encoder mid-switch ends the outgoing group whole (listed: %p)",
	async (listed) => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.LAG = 2;
		using env = await switching();
		await env.push(3);
		const group = await env.listener.recvGroup();
		if (!group) throw new Error("expected the open group");
		// Holding every packet keeps the replacement out of the catalog.
		FakeAudioEncoder.LAG = listed ? 0 : 100;
		env.channels(2);
		await env.push(1);
		expect(env.encoder.out.catalog.peek()?.numberOfChannels).toBe(Catalog.u53(listed ? 2 : 1));
		if (listed) {
			FakeAudioEncoder.LAG = 2;
			await env.push(1);
		}
		const [outgoing] = FakeAudioEncoder.instances;
		const flush = spyOn(outgoing, "flush");

		env.encoder.close();
		await settle();
		expect(flush).toHaveBeenCalled();
		expect(await timestamps(group)).toEqual([0, 20_000, 40_000, 60_000, ...(listed ? [80_000] : [])]);
		// Once the catalog lists the replacement, the outgoing track ends for good.
		expect(group.end).toBe(listed ? 100_000n : 79_999n);
		expect(env.listener.closed.peek() === undefined).toBe(!listed);
		expect(outgoing.state).toBe("closed");
	},
);

// A bitrate keeps the track, so nothing drains the codec it replaces.
test("a codec rebuilt while it holds frames ends the group at the last one written", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await switching();
	await env.push(4);
	const group = await env.listener.recvGroup();
	if (!group) throw new Error("expected the open group");

	env.encoder.config.set({ codec: { mime: "opus", bitrate: 24_000 } });
	await settle(20);
	expect(FakeAudioEncoder.instances).toHaveLength(2);
	expect(await timestamps(group)).toEqual([0, 20_000]);
	expect(group.end).toBe(39_999n);
});

test("a rename delivers what the codec holds to the old broadcast, and only the rest to the new one", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await switching();
	await env.push(3);
	const group = await env.listener.recvGroup();
	if (!group) throw new Error("expected the open group");

	env.name.set(Moq.Path.from("renamed.hang"));
	await settle();
	expect(await timestamps(group)).toEqual([0, 20_000, 40_000]);
	expect(group.end).toBe(60_000n);

	const renamed = env.broadcast.out.active.peek()?.track("audio").subscribe(within(1000));
	try {
		await settle();
		FakeAudioEncoder.LAG = 0;
		await env.push(2);
		expect((await renamed?.recvGroup())?.start).toBe(60_000n);
		expect(env.encoder.out.error.peek()).toBeUndefined();
	} finally {
		renamed?.close();
	}
});

test("closing the broadcast mid-switch ends the outgoing track's open group whole", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await switching();
	await env.push(3);
	const group = await env.listener.recvGroup();
	if (!group) throw new Error("expected the open group");
	// The replacement holds every packet, so the outgoing track is still the one listed.
	FakeAudioEncoder.LAG = 100;
	env.channels(2);
	await env.push(1);
	FakeAudioEncoder.LAG = 0;

	env.broadcast.close();
	await settle();
	expect(await timestamps(group)).toEqual([0, 20_000, 40_000, 60_000]);
	expect(group.end).toBe(80_000n);
	expect(await env.listener.finished()).toBeDefined();
});

test.each(["fails", "never answers"] as const)(
	"closing the broadcast resets the open group when a codec holding frames %s",
	async (outcome) => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.LAG = 2;
		using env = await switching();
		await env.push(3);
		const [codec] = FakeAudioEncoder.instances;
		const group = await env.listener.recvGroup();
		if (!group) throw new Error("expected the open group");
		codec.flush = () => (outcome === "fails" ? Promise.reject(new Error("flush")) : new Promise<void>(() => {}));

		env.broadcast.close();
		await settle();
		if (outcome === "never answers") {
			// Still owed, so neither whole nor given up.
			expect(group.closed.peek()).toBeUndefined();
			await clock.advance(Container.DELAY_MAX);
			await settle();
		}
		expect(group.closed.peek()).toBeInstanceOf(Error);
		expect(group.end).toBeUndefined();
	},
);

test("a codec error still resets the open group", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await switching();
	await env.push(3);
	const group = await env.listener.recvGroup();
	if (!group) throw new Error("expected the open group");
	FakeAudioEncoder.instances[0].fail(new Error("codec died"));
	env.broadcast.close();
	await settle();
	expect(group.closed.peek()).toBeInstanceOf(Error);
	expect(group.end).toBeUndefined();
});

test("replacing the broadcast mid-switch ends the outgoing track", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await switching();
	await env.push(5);
	const original = FakeAudioEncoder.instances[0];
	// The replacement holds every packet, so the catalog never lists it.
	FakeAudioEncoder.LAG = 100;
	env.channels(2);
	await env.push(2);
	expect(original.state).toBe("configured");

	env.name.set(Moq.Path.from("renamed.hang"));
	await settle();
	expect(original.state).toBe("closed");
	await env.push(2);
	expect(env.encoder.out.error.peek()).toBeUndefined();
});

test.each([
	["opus", 20_000],
	["aac", (1024 * 1_000_000) / 48_000],
] as const)(
	"switching back before the replacement is listed continues the outgoing track (%s)",
	async (codec, frame) => {
		using _webcodecs = installFakeWebCodecs();
		using env = await switching(codec);
		const encode = spyOn(Container.Legacy.Producer.prototype, "encode");
		const mark = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
		try {
			// The fifth AAC frame starts a fraction past its rounded timestamp.
			await env.push(4);
			// The replacement holds every packet, so the catalog never lists it.
			FakeAudioEncoder.LAG = 100;
			env.channels(2);
			await env.push(2);
			expect(FakeAudioEncoder.instances).toHaveLength(2);
			expect(env.encoder.out.catalog.peek()?.numberOfChannels).toBe(Catalog.u53(1));

			FakeAudioEncoder.onConfigure = () => {
				FakeAudioEncoder.onConfigure = undefined;
				FakeAudioEncoder.LAG = 0;
			};
			env.channels(1);
			await env.push(5);
			expect(env.encoder.out.catalog.peek()?.track).toBeUndefined();
			expect(env.encoder.out.catalog.peek()?.numberOfChannels).toBe(Catalog.u53(1));
			expect(env.listener.closed.peek()).toBeUndefined();
			expect(env.encoder.out.error.peek()).toBeUndefined();
			// Each frame once, in order, with no break.
			expect(encode.mock.calls.map(([, timestamp]) => timestamp.asMicros())).toEqual(
				Array.from({ length: 11 }, (_, i) => Math.round(i * frame)),
			);
			expect(mark).not.toHaveBeenCalled();
		} finally {
			encode.mockRestore();
			mark.mockRestore();
		}
	},
);

test("a voice switch advertises the replacement during gated silence before speech resumes", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _clock = manualAt(0);
	const feed = new Feed();
	const capture = fakeCapture(feed);
	capture.in.source.set({ track: {}, kind: "voice" } as never);
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("voice.hang"),
		onDemand: "retain",
	});
	const ready = configured();
	const encoder = new Encoder("audio", { broadcast, capture: capture as never });
	const subscriptions: Moq.Track.Subscriber[] = [];
	try {
		await ready;
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("no publication");
		subscriptions.push(net.track("audio").subscribe(within(1000)));
		await settle();
		let state = 1;
		const speech = () => {
			state = (Math.imul(state, 1103515245) + 12345) | 0;
			return (state >>> 8) / 0x1000000 - 0.5;
		};
		// The outgoing gate is still sending its hangover, but only silence crosses the cut.
		await feed.push({ timestamp: Duration.ZERO, channels: [Float32Array.from({ length: 960 }, speech)] });
		await feed.push({ timestamp: Duration.millis(20), channels: [new Float32Array(7680)] });
		await feed.drain();
		const sent = encoder.out.stats.peek().frames;
		expect(sent).toBeGreaterThan(0);

		const replacement = configured();
		capture.out.format.set({ sampleRate: 24_000, channelCount: 1 });
		await replacement;
		await feed.push({ timestamp: Duration.millis(180), channels: [new Float32Array(480)] });
		await feed.drain();
		await settle();
		expect(encoder.out.catalog.peek()?.sampleRate).toBe(Catalog.u53(24_000));
		expect(encoder.out.stats.peek().frames).toBe(sent);

		subscriptions.push(net.track("audio/1").subscribe(within(1000)));
		await settle();
		await feed.push({ timestamp: Duration.millis(200), channels: [Float32Array.from({ length: 480 }, speech)] });
		await feed.drain();
		expect(encoder.out.stats.peek().frames).toBeGreaterThan(sent);
	} finally {
		for (const sub of subscriptions) sub.close();
		encoder.close();
		broadcast.close();
	}
});

// An Encoder wired to a fake capture feed, recording each written frame as [timestamp, payload bytes]
// and how many frames each group carries.
async function setup(
	codec?: Codec,
	join?: Duration,
	source?: InstanceType<typeof Audio.Capture>,
	bandwidth?: Moq.Bandwidth.Handle,
	onDemand = "off",
) {
	const configuring = configured();

	const track = new Moq.Track.Producer("audio", { timescale: Moq.Time.Timescale.MICRO });
	const written: [number, number][] = [];
	const groups: number[] = [];
	const appended: ReturnType<typeof track.appendGroup>[] = [];
	const writes = { onWrite: undefined as (() => void) | undefined };
	const appendGroup = track.appendGroup.bind(track);
	track.appendGroup = (first) => {
		const group = appendGroup(first);
		appended.push(group);
		const index = groups.push(0) - 1;
		const record = (frame: Moq.Group.Frame) => {
			const [timestamp, payload] = Moq.Varint.decode(frame.payload);
			written.push([timestamp, payload.byteLength]);
			groups[index]++;
		};
		record(first);
		const writeFrame = group.writeFrame.bind(group);
		group.writeFrame = (frame) => {
			record(frame);
			writeFrame(frame);
			writes.onWrite?.();
		};
		writes.onWrite?.();
		return group;
	};

	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {},
	};

	const feed = new Feed();
	const capture = fakeCapture(feed);

	const enabled = new Signal(true);
	const encoder = new Encoder("audio", {
		broadcast: {
			audio: () => rendition,
			// The encoder draws from its broadcast's allocator unless given its own.
			in: { bandwidth: new Signal(bandwidth) },
			maxAge: new Signal(undefined),
			onDemand: new Signal(onDemand),
		} as never,
		capture: source ?? (capture as never),
		enabled,
		config: { codec, join },
	});

	const config = await configuring;

	return {
		config,
		encoder,
		enabled,
		capture,
		track,
		rendition,
		feed,
		written,
		groups,
		appended,
		writes,
		[Symbol.dispose]() {
			encoder.close();
		},
	};
}

for (const [codec, kind, channels, ceiling, floor] of [
	["opus", "voice", 1, 32_000, 16_000],
	["opus", undefined, 2, 64_000, 32_000],
	[{ mime: "opus", bitrate: 64_000 }, "music", 1, 64_000, 32_000],
	[{ mime: "opus", bitrate: 12_000 }, "voice", 1, 12_000, 12_000],
	["aac", undefined, 1, 96_000, 96_000],
] as const) {
	test(`bandwidth grants for ${kind ?? "unknown"} audio at ${ceiling} bps`, async () => {
		using _webcodecs = installFakeWebCodecs();
		const estimate = new Signal<number | undefined>(undefined);
		const bandwidth = new Moq.Bandwidth.Allocator(estimate);
		const capture = fakeCapture(new Feed());
		capture.in.source.set({ track: {}, kind } as never);
		capture.out.format.set({ sampleRate: 48_000, channelCount: channels });
		using env = await setup(codec, undefined, capture as never, bandwidth);
		const { encoder, track } = env;
		const subscriber = track.subscribe();
		try {
			await settle();
			const catalog = encoder.out.catalog.peek();
			expect(catalog?.bitrate).toBe(Catalog.u53(ceiling));
			const live = FakeAudioEncoder.instances[0];
			using configure = spyOn(live, "configure");
			const check = async (grant: number | undefined, expected: number) => {
				estimate.set(grant);
				await settle();
				expect(encoder.out.stats.peek().bitrate).toBe(expected);
				expect(encoder.out.catalog.peek()).toBe(catalog);
				expect(encoder.out.error.peek()).toBeUndefined();
			};
			const middle = (ceiling + floor) / 2;
			await check(middle, middle);
			await check(middle - 1, middle);
			await check(middle + 1, middle);
			await check(undefined, middle);
			await check(0, floor);
			await check(ceiling - 1, floor);
			await clock.advance(Duration.millis(200));
			await check(ceiling - 1, Math.min(ceiling, floor * 1.05));
			await clock.advance(Duration.secs(4));
			await check(ceiling * 2, ceiling);
			await check(ceiling - 1, ceiling);
			const applied = configure.mock.calls.map(([config]) => config.bitrate);
			if (floor === ceiling) expect(applied).toEqual([]);
			else {
				expect(applied[0]).toBe(middle);
				expect(applied[1]).toBe(floor);
				expect(applied.at(-1)).toBe(ceiling);
			}
			expect(FakeAudioEncoder.instances).toHaveLength(1);
		} finally {
			subscriber.close();
			bandwidth.close();
		}
	});
}

test("the first retained frame takes the grant and a fresh pipeline reports its opening rate", async () => {
	using _webcodecs = installFakeWebCodecs();
	const estimate = new Signal<number | undefined>(16_000);
	const bandwidth = new Moq.Bandwidth.Allocator(estimate);
	using env = await setup("opus", undefined, undefined, bandwidth, "retain");
	const rates: (number | undefined)[] = [];
	env.writes.onWrite = () => rates.push(env.encoder.out.stats.peek().bitrate);
	await env.feed.push({ timestamp: Duration.ZERO, channels: [new Float32Array(3 * 960)] });
	await env.feed.drain();
	expect(rates).toEqual([]);
	const subscriber = env.track.subscribe(within(1000));
	try {
		await settle();
		expect(rates).toEqual([16_000, 16_000, 16_000]);
		estimate.set(undefined);
		await settle();
		env.encoder.discard();
		await settle();
		expect(env.encoder.out.stats.peek().bitrate).toBe(32_000);
	} finally {
		subscriber.close();
		bandwidth.close();
	}
});

for (const [ms, lag] of [
	[20, 0],
	[20, 2],
	[2.5, 2],
]) {
	test(`Opus retunes preserve delayed samples (${ms} ms, codec lag ${lag})`, async () => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.DELAY = 312;
		FakeAudioEncoder.LAG = lag;
		const estimate = new Signal<number | undefined>(undefined);
		const bandwidth = new Moq.Bandwidth.Allocator(estimate);
		using env = await setup({ mime: "opus", frameDuration: Duration.millis(ms) }, undefined, undefined, bandwidth);
		const subscriber = env.track.subscribe();
		using encode = spyOn(Container.Legacy.Producer.prototype, "encode");
		try {
			await settle();
			const block = 48 * ms * 5;
			const pcm = Float32Array.from({ length: 3 * block }, (_, i) => (i + 1) / (3 * block));
			for (const [i, rate] of [32_000, 24_000, 16_000].entries()) {
				estimate.set(rate);
				await settle();
				expect(env.encoder.out.stats.peek().bitrate).toBe(rate);
				await env.feed.push({
					timestamp: Duration.millis(i * ms * 5),
					channels: [pcm.slice(i * block, (i + 1) * block)],
				});
				await env.feed.drain();
			}
			FakeAudioEncoder.instances[0].release(lag);
			const received = encode.mock.calls.flatMap(([chunk]) => [...samplesOf(chunk)]);
			expect(received).toHaveLength(pcm.length);
			expect(received.slice(312)).toEqual([...pcm.slice(0, -312)]);
			expect(env.encoder.out.error.peek()).toBeUndefined();
		} finally {
			subscriber.close();
			bandwidth.close();
		}
	});
}

// The encoder outlives a gap in its track, so chunks it held when the track went away surface after the
// resume. The marker can't wait for them, so it bounds what was written. Written after it, they would put pre-gap media on the live edge, and a rounding
// step below the marker aborts every subscriber. The resumed chunks have to carry the capture clock,
// not the encoder's gap-blind one, or they trail the next gap's marker and are dropped as pre-gap.
test("a lost track marks where its written audio ends and drops the chunks held across it", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await setup();
	const { track, rendition, feed, written, writes } = env;

	// One 20ms Opus frame per push, on a clock with a fractional microsecond origin.
	let index = 0;
	const push = async (count: number) => {
		for (let i = 0; i < count; i++, index++) {
			await feed.push({
				timestamp: Duration.micros(18_699.6 + index * 20_000),
				channels: [new Float32Array(960)],
			});
		}
		await feed.drain();
	};

	await push(4); // two written, two held

	const marked = new Promise<void>((resolve) => {
		writes.onWrite = resolve;
	});
	rendition.track.set(undefined);
	await marked;
	writes.onWrite = undefined;

	await push(2); // gated
	rendition.track.set(track);
	await push(4); // releases the two held pre-gap chunks, then two resumed ones

	expect(written).toEqual([
		[18_700, 1],
		[38_700, 1],
		[58_699, 0],
		[138_700, 1],
		[158_700, 1],
	]);
});

// A pause with a subscriber attached breaks the timeline just as losing demand does: a subscriber
// that stays across it, or joins during it, must not read the audio before it as live. The codec
// keeps its configuration and is not flushed.
test("disabling with a subscriber attached marks where the submitted audio ends", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { enabled, feed, written } = env;

	let index = 0;
	const push = async (count: number) => {
		for (let i = 0; i < count; i++, index++) {
			await feed.push({ timestamp: Duration.micros(20_000 + index * 20_000), channels: [new Float32Array(960)] });
		}
		await feed.drain();
	};

	await push(4);

	enabled.set(false);
	await settle();

	await push(2); // nothing publishing
	enabled.set(true);
	await push(3);

	expect(written).toEqual([
		[20_000, 1],
		[40_000, 1],
		[60_000, 1],
		[80_000, 1],
		[99_999, 0],
		[140_000, 1],
		[160_000, 1],
		[180_000, 1],
	]);
	expect(FakeAudioEncoder.instances).toHaveLength(1);
});

// A codec that still holds chunks at a capture gap stamps them, and the input after the gap, as one
// contiguous run. Stamping from what was submitted keeps each on its capture clock, and the marker
// waits behind the held chunks rather than dropping them as pre-gap.
test("a capture gap marks where the audio before it ends, after the chunks the codec holds", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using _now = manualAt(0);
	using env = await setup();
	const { feed, written } = env;

	const push = async (start: number, count: number) => {
		for (let i = 0; i < count; i++) {
			await feed.push({ timestamp: Duration.micros(start + i * 20_000), channels: [new Float32Array(960)] });
		}
		await feed.drain();
	};

	await push(20_000, 4); // two written, two held
	await push(200_000, 4); // the held two, the marker, then two more written and two held

	expect(written).toEqual([
		[20_000, 1],
		[40_000, 1],
		[60_000, 1],
		[80_000, 1],
		[99_999, 0],
		[200_000, 1],
		[220_000, 1],
	]);
	expect(FakeAudioEncoder.instances).toHaveLength(1);
});

// A lost track already marked where its audio ends, so what the codec held for it must not open the
// track that replaces it.
test("a closed track's held audio stays off its replacement", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using _now = manualAt(0);
	using env = await setup();
	const { track, rendition, feed } = env;
	const encode = spyOn(Container.Legacy.Producer.prototype, "encode");

	try {
		const push = async (start: number, count: number) => {
			for (let i = 0; i < count; i++) {
				await feed.push({ timestamp: Duration.micros(start + i * 20_000), channels: [new Float32Array(960)] });
			}
			await feed.drain();
		};

		await push(20_000, 4); // two written, two held
		track.close();
		rendition.track.set(undefined);
		await settle();

		const replacement = new Moq.Track.Producer("audio", { timescale: Moq.Time.Timescale.MICRO });
		encode.mockClear();
		rendition.track.set(replacement);
		await push(200_000, 4);
		await settle();

		expect(encode.mock.calls.map(([, timestamp]) => timestamp)).toEqual([
			Duration.micros(200_000),
			Duration.micros(220_000),
		]);
	} finally {
		encode.mockRestore();
	}
});

// A muted rendition stays in the catalog, so a viewer deselects it with a one-field delta instead of
// seeing it removed and re-added.
test("disabling keeps the rendition in the catalog with enabled: false", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { encoder, enabled, capture, rendition } = env;

	const before = encoder.out.catalog.peek();
	expect(before).toBeDefined();
	expect(before?.enabled).toBeUndefined();

	enabled.set(false);
	await settle();
	expect(encoder.out.catalog.peek()).toEqual({ ...before, enabled: false } as never);
	expect(rendition.config.peek()).toEqual({ ...before, enabled: false } as never);
	expect(encoder.out.active.peek()).toBe(false);

	// Muting released the microphone, so re-enabling waits on its format without dropping the rendition.
	const format = capture.out.format.peek();
	capture.out.format.set(undefined as never);
	enabled.set(true);
	await settle();
	expect(encoder.out.catalog.peek()).toEqual({ ...before, enabled: false } as never);

	capture.out.format.set(format);
	await settle();
	expect(encoder.out.catalog.peek()).toEqual(before);
});

// Push-to-talk: an unmute with the capture left open must not wait on a fresh Opus probe before the
// catalog advertises the rendition again.
test("re-enabling with an unchanged capture reuses the probe", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { encoder, enabled } = env;

	const before = encoder.out.catalog.peek();
	expect(FakeAudioEncoder.probes).toHaveLength(1);

	enabled.set(false);
	await settle();
	expect(encoder.out.catalog.peek()?.enabled).toBe(false);

	enabled.set(true);
	await settle(2);
	expect(encoder.out.catalog.peek()).toEqual(before);
	expect(FakeAudioEncoder.probes).toHaveLength(1);
});

test("re-enabling with a changed sample rate probes again", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { encoder, enabled, capture } = env;

	enabled.set(false);
	await settle();
	// A disabled rendition keeps its codec ready, so the new format probes at once.
	let configuring = configured();
	capture.out.format.set({ sampleRate: 24_000, channelCount: 1 });
	// The old config keeps the codec running, resampling, until the probe resolves the new one.
	for (let config = await configuring; config.sampleRate !== 24_000; config = await configuring) {
		configuring = configured();
	}
	expect(FakeAudioEncoder.probes.map((probe) => probe.sampleRate)).toEqual([48_000, 24_000]);
	expect(encoder.out.catalog.peek()?.enabled).toBe(false);

	enabled.set(true);
	await settle();
	expect(encoder.out.catalog.peek()).toMatchObject({ sampleRate: 24_000 });
	expect(encoder.out.catalog.peek()?.enabled).toBeUndefined();
});

// A track that starts silent has no audio for a break to follow, so its listeners would wait on the
// first frame as if it were late. Declare the silence instead, as a screen share that starts muted does.
describe("a track that starts silent declares it", () => {
	const tone = (timestamp: number) => ({
		timestamp: Duration.micros(timestamp),
		channels: [new Float32Array(960).fill(0.5)],
	});

	test("while muted", async () => {
		using _webcodecs = installFakeWebCodecs();
		using _clock = manualAt(1_000);
		using env = await setup();
		const { encoder, feed, written, rendition } = env;
		const listed = encoder.out.catalog.peek();

		// Muted before any audio went out.
		encoder.muted.set(true);
		await settle();
		expect(written).toEqual([[999_999, 0]]);
		expect(rendition.config.peek()).toEqual(listed as never);

		// Still sends nothing, and says so once.
		await feed.push(tone(1_020_000));
		await feed.drain();
		expect(written).toEqual([[999_999, 0]]);

		encoder.muted.set(false);
		await settle();
		await feed.push(tone(1_040_000));
		await feed.push(tone(1_060_000));
		await feed.drain();
		expect(written).toEqual([
			[999_999, 0],
			[1_040_000, 1],
			[1_060_000, 1],
		]);
	});

	test("on a track that arrives during the mute", async () => {
		using _webcodecs = installFakeWebCodecs();
		using _clock = manualAt(1_000);
		using env = await setup();
		const { encoder, feed, written, rendition, track } = env;
		rendition.track.set(undefined);
		encoder.muted.set(true);
		await settle();
		expect(written).toEqual([]);

		rendition.track.set(track);
		await settle();
		expect(written).toEqual([[999_999, 0]]);

		encoder.muted.set(false);
		await settle();
		await feed.push(tone(1_040_000));
		await feed.drain();
		expect(written).toEqual([
			[999_999, 0],
			[1_040_000, 1],
		]);
	});

	test("while its talker is silent", async () => {
		using _webcodecs = installFakeWebCodecs();
		using env = await setup();
		const { capture, feed, written } = env;
		const configuring = configured();
		capture.in.source.set({ track: {}, kind: "voice" } as never);
		await configuring;

		for (let i = 0; i < 5; i++) {
			await feed.push({ timestamp: Duration.micros(1_000_000 + i * 20_000), channels: [new Float32Array(960)] });
		}
		await feed.drain();
		await settle();
		expect(written).toEqual([[999_999, 0]]);
	});

	test("while its capture delivers nothing", async () => {
		using _webcodecs = installFakeWebCodecs();
		using env = await setup();
		const { capture, feed, written } = env;
		// Chrome delivers no samples for a shared tab that plays nothing.
		capture.idle.set(Duration.secs(1));
		await settle();
		expect(written).toEqual([[999_999, 0]]);

		capture.idle.set(undefined);
		await feed.push(tone(1_040_000));
		await feed.drain();
		expect(written).toEqual([
			[999_999, 0],
			[1_040_000, 1],
		]);
	});

	// Audio nobody was there to hear is retained, not sent, so a mute after it still has nothing to end.
	test("once the audio retained before a mute expires", async () => {
		using _webcodecs = installFakeWebCodecs();
		using clock = manualAt(1_000);
		using env = await setup(undefined, undefined, undefined, undefined, "retain");
		const { encoder, feed, written } = env;
		await feed.push(tone(1_000_000));
		await feed.drain();
		clock.set(1_100);
		encoder.muted.set(true);
		await settle();
		// A listener could still join in time to hear it.
		expect(written).toEqual([]);

		clock.set(60_000);
		await settle();
		expect(written).toEqual([[1_099_999, 0]]);
	});

	test("when a listener joins too late for the audio retained before a mute", async () => {
		using _webcodecs = installFakeWebCodecs();
		using clock = manualAt(1_000);
		using env = await setup(undefined, undefined, undefined, undefined, "retain");
		const { encoder, feed, track, written } = env;
		await feed.push(tone(1_000_000));
		await feed.drain();
		clock.set(1_100);
		encoder.muted.set(true);
		await settle();
		clock.set(5_000);
		await settle();
		expect(written).toEqual([]);

		const listener = track.subscribe(within(100));
		await settle();
		expect(written).toEqual([[1_099_999, 0]]);
		listener.close();
	});

	test("when the mute releases the capture", async () => {
		using _webcodecs = installFakeWebCodecs();
		using clock = manualAt(1_000);
		using env = await setup(undefined, undefined, undefined, undefined, "retain");
		const { capture, encoder, feed, rendition, written } = env;
		const listed = rendition.config.peek();
		await feed.push(tone(1_000_000));
		await feed.drain();
		clock.set(1_100);
		encoder.muted.set(true);
		capture.out.format.set(undefined as never);
		await settle();
		// Still listed as enabled, so a listener subscribes and needs to be told.
		expect(rendition.config.peek()).toEqual(listed as never);
		expect(written).toEqual([[1_099_999, 0]]);
	});

	test("but not while the audio before a mute is still in the codec", async () => {
		using _webcodecs = installFakeWebCodecs();
		using _clock = manualAt(5_000);
		FakeAudioEncoder.LAG = 2;
		using env = await setup();
		const { encoder, feed, written } = env;
		await feed.push(tone(1_000_000));
		await feed.drain();
		expect(written).toEqual([]);
		encoder.muted.set(true);
		await settle();
		expect(written).toEqual([]);
	});
});

// Push-to-talk: a mute sends nothing and ends the utterance with a marker, while the rendition stays
// enabled and its track stays the same, so a listener hears the next press with no catalog update.
test("muting sends nothing and marks where the audio ends, keeping the rendition enabled", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { encoder, feed, written, rendition } = env;

	const push = async (start: number, count: number) => {
		for (let i = 0; i < count; i++) {
			await feed.push({ timestamp: Duration.micros(start + i * 20_000), channels: [new Float32Array(960)] });
		}
		await feed.drain();
	};

	const before = encoder.out.catalog.peek();
	expect(before?.enabled).toBeUndefined();
	await push(20_000, 2);

	encoder.muted.set(true);
	await settle();
	expect(encoder.out.active.peek()).toBe(false);
	await push(60_000, 3); // sent nowhere
	expect(rendition.config.peek()).toEqual(before as never);

	encoder.muted.set(false);
	await settle();
	expect(encoder.out.active.peek()).toBe(true);
	await push(120_000, 2);

	expect(written).toEqual([
		[20_000, 1],
		[40_000, 1],
		[59_999, 0],
		[120_000, 1],
		[140_000, 1],
	]);
	expect(rendition.config.peek()).toEqual(before as never);
	expect(FakeAudioEncoder.instances).toHaveLength(1);
	expect(FakeAudioEncoder.probes).toHaveLength(1);
});

// A voice source drops its talker's silence before the encoder, as a mute does: each pause is a
// declared end placed once the hangover runs out, not when speech resumes, and the frame before
// the speech goes first.
test("a voice source sends nothing while its talker is silent", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { capture, encoder, feed, written } = env;

	const configuring = configured();
	capture.in.source.set({ track: {}, kind: "voice" } as never);
	expect((await configuring).opus).toMatchObject({ signal: "voice" });

	let state = 1;
	const speech = () => {
		state = (Math.imul(state, 1103515245) + 12345) | 0;
		return (state >>> 8) / 0x1000000 - 0.5;
	};
	const push = async (start: number, count: number, talking: boolean) => {
		for (let i = 0; i < count; i++) {
			const samples = talking ? Float32Array.from({ length: 960 }, speech) : new Float32Array(960);
			await feed.push({ timestamp: Duration.micros(start + i * 20_000), channels: [samples] });
		}
		await feed.drain();
	};
	const frames = (start: number, count: number) =>
		Array.from({ length: count }, (_, i): [number, number] => [start + i * 20_000, 1]);

	await push(0, 5, false);
	await push(100_000, 3, true);
	// The silence it starts in is declared, then after 200 ms of hangover the end is, where the sent
	// audio stops.
	await push(160_000, 15, false);
	await push(460_000, 2, true);
	expect(written).toEqual([[0, 0], ...frames(80_000, 14), [359_999, 0], ...frames(440_000, 3)]);
	expect(encoder.out.active.peek()).toBe(true);

	// A mute in the middle of a word ends it there, and unmuting into silence sends nothing.
	written.length = 0;
	encoder.muted.set(true);
	await settle();
	encoder.muted.set(false);
	await settle();
	await push(1_000_000, 5, false);
	await push(1_100_000, 1, true);
	expect(written).toEqual([[499_999, 0], ...frames(1_080_000, 2)]);

	// A mute between two captures that leaves no gap still starts the gate shut: the hangover from
	// before it sends nothing after the declared end.
	written.length = 0;
	encoder.muted.set(true);
	await settle();
	encoder.muted.set(false);
	await settle();
	await push(1_120_000, 5, false);
	await push(1_220_000, 1, true);
	expect(written).toEqual([[1_119_999, 0], ...frames(1_200_000, 2)]);
});

// A long frame whose first 20 ms is still inside the hangover is sent, and the gate shuts behind
// it: the end is declared after that frame, not before it.
test("a voice source declares its end after the last frame the hangover sends", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup({ mime: "opus", frameDuration: Duration.millis(60) } as Codec);
	const { capture, feed, written } = env;

	const configuring = configured();
	capture.in.source.set({ track: {}, kind: "voice" } as never);
	await configuring;

	let state = 1;
	const speech = () => {
		state = (Math.imul(state, 1103515245) + 12345) | 0;
		return (state >>> 8) / 0x1000000 - 0.5;
	};
	for (let i = 0; i < 6; i++) {
		const samples = i === 0 ? Float32Array.from({ length: 2880 }, speech) : new Float32Array(2880);
		await feed.push({ timestamp: Duration.micros(i * 60_000), channels: [samples] });
	}
	await feed.drain();
	const frames = Array.from({ length: 5 }, (_, i): [number, number] => [i * 60_000, 1]);
	expect(written).toEqual([...frames, [299_999, 0]]);
});

// With `idle="release"` a mute closes the microphone, taking its format away. The rendition stays
// advertised, still enabled, through the mute. Once unmuted it is disabled until the microphone
// reopens, so one that never does isn't advertised as sending.
test("a muted rendition keeps its config enabled while its capture is released", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { encoder, capture } = env;

	const before = encoder.out.catalog.peek();
	encoder.muted.set(true);
	const format = capture.out.format.peek();
	capture.out.format.set(undefined as never);
	await settle();
	expect(encoder.out.catalog.peek()).toEqual(before);

	encoder.muted.set(false);
	await settle();
	expect(encoder.out.catalog.peek()).toEqual({ ...before, enabled: false } as never);

	// Muting again while the reopen is pending is muted, not disabled.
	encoder.muted.set(true);
	await settle();
	expect(encoder.out.catalog.peek()).toEqual(before);
	encoder.muted.set(false);
	await settle();
	expect(encoder.out.catalog.peek()).toEqual({ ...before, enabled: false } as never);

	capture.out.format.set(format);
	await settle(10);
	expect(encoder.out.catalog.peek()).toEqual(before);
	expect(FakeAudioEncoder.probes).toHaveLength(1);
});

// Chrome stamps encoder output from its first input, ignoring later jumps, so audio resumed after a
// long mute must still carry its capture timestamps rather than trail them by the mute.
test("audio resumed after a multi-second mute carries its capture timestamps", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { enabled, feed, written } = env;

	const push = async (start: number, count: number) => {
		for (let i = 0; i < count; i++) {
			await feed.push({ timestamp: Duration.micros(start + i * 20_000), channels: [new Float32Array(960)] });
		}
		await feed.drain();
	};

	await push(20_000, 4);

	enabled.set(false);
	await settle();

	// Capture keeps running through a five-second mute.
	await push(100_000, 250);
	enabled.set(true);
	await push(5_100_000, 4);

	expect(written).toEqual([
		[20_000, 1],
		[40_000, 1],
		[60_000, 1],
		[80_000, 1],
		[99_999, 0],
		[5_100_000, 1],
		[5_120_000, 1],
		[5_140_000, 1],
		[5_160_000, 1],
	]);
	expect(FakeAudioEncoder.probes).toHaveLength(1);
});

// Closing tears down the subscription and the pipeline, which both end the epoch.
test("closing with a subscriber attached marks the end once", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { encoder, feed, written } = env;

	for (let i = 0; i < 4; i++) {
		await feed.push({ timestamp: Duration.micros(20_000 + i * 20_000), channels: [new Float32Array(960)] });
	}
	await feed.drain();

	encoder.close();

	expect(written).toEqual([
		[20_000, 1],
		[40_000, 1],
		[60_000, 1],
		[80_000, 1],
		[99_999, 0],
	]);
});

// A push that completes several frames is still one continuous stream, so it must not break the
// timeline between them.
test("a push completing several frames stays one stream", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup();
	const { feed, written } = env;

	// Two 20ms Opus frames per push.
	for (let index = 0; index < 3; index++) {
		await feed.push({ timestamp: Duration.micros(18_699.6 + index * 40_000), channels: [new Float32Array(1920)] });
	}
	await feed.drain();

	expect(written).toEqual([
		[18_700, 1],
		[38_700, 1],
		[58_700, 1],
		[78_700, 1],
		[98_700, 1],
		[118_700, 1],
	]);
});

// An AAC frame lasts a fractional number of microseconds, so each frame's rounded start must come
// from the framer's own cumulative timeline: adding an unrounded duration to an already rounded
// start lands a microsecond off at the third frame and breaks continuous audio.
test("AAC frames with fractional durations stay one stream", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup("aac");
	const { feed, written } = env;
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	try {
		await feed.push({ timestamp: Duration.micros(1000.833), channels: [new Float32Array(1024 * 4)] });
		await feed.drain();

		expect(discontinuity).not.toHaveBeenCalled();
		expect(written.map(([timestamp]) => timestamp)).toEqual([1_001, 22_334, 43_668, 65_001]);
	} finally {
		discontinuity.mockRestore();
	}
});

// The frame that reaches the minimum closes its group at once, so the relay sees it finish without
// waiting for the next frame. A timeline break closes the group early, so the first frame after it
// opens a fresh one.
test("a join packs frames until the minimum and restarts after a break", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup(undefined, Duration.millis(100));
	const { enabled, feed, written, groups, appended } = env;

	let index = 0;
	const push = async (count: number) => {
		for (let i = 0; i < count; i++, index++) {
			await feed.push({ timestamp: Duration.micros(20_000 + index * 20_000), channels: [new Float32Array(960)] });
		}
		await feed.drain();
	};

	await push(4);
	expect(groups).toEqual([4]);
	expect(appended[0].closed.peek()).toBeUndefined();
	await push(1); // the fifth frame brings the group to 100ms
	expect(appended[0].closed.peek()).toBeNull();
	await push(2);
	expect(groups).toEqual([5, 2]);
	expect(appended[1].closed.peek()).toBeUndefined();

	enabled.set(false);
	await settle();

	await push(2); // nothing publishing
	enabled.set(true);
	await push(2);

	expect(written.map(([timestamp]) => timestamp)).toEqual([
		20_000, 40_000, 60_000, 80_000, 100_000, 120_000, 140_000, 159_999, 200_000, 220_000,
	]);
	// The frame at 100ms closes the five frames at 20-100ms. The break ends the next group early,
	// so resumed frames start a fresh group after the marker.
	expect(groups).toEqual([5, 2, 1, 2]);
});

test("default audio groups carry one hundred milliseconds", async () => {
	using _webcodecs = installFakeWebCodecs();
	for (const [frameMs, packets, groupMs] of [
		[2.5, 40, undefined],
		[10, 10, undefined],
		[20, 5, undefined],
		[2.5, 1, 1],
	] as const) {
		using env = await setup(
			{ mime: "opus", frameDuration: Duration.millis(frameMs) },
			groupMs === undefined ? undefined : Duration.millis(groupMs),
		);
		for (let index = 0; index < packets * 2 + FakeAudioEncoder.LAG; index++) {
			await env.feed.push({
				timestamp: Duration.micros(20_000 + index * frameMs * 1000),
				channels: [new Float32Array(frameMs * 48)],
			});
		}
		await env.feed.drain();
		expect(env.groups).toEqual([packets, packets]);
		expect(env.written).toHaveLength(packets * 2);
	}
});

// Chromium stamps Opus output by counting the samples emitted, so every frame DTX suppresses pulls
// later audio earlier. A plain-JS caller passing the old knob must not reach the encoder.
test("never enables Opus DTX", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup({ mime: "opus", usedtx: true } as Codec);
	expect(env.config.opus?.usedtx).toBeUndefined();
});

test("publishes live language metadata without reconfiguring the encoder", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup("opus");
	const { encoder } = env;
	const instances = FakeAudioEncoder.instances.length;
	encoder.config.update((config) => ({ ...config, lang: "es-419" }));
	await settle();
	expect(env.rendition.config.peek()).toMatchObject({ lang: "es-419" });

	env.enabled.set(false);
	encoder.config.update((config) => ({ ...config, lang: undefined }));
	await settle();
	expect(env.rendition.config.peek()).toMatchObject({ lang: undefined, enabled: false });
	expect(FakeAudioEncoder.instances).toHaveLength(instances);
});

test("live audio selection settings do not restart the encoder and clear while disabled", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup("opus");
	const { encoder } = env;
	const instances = FakeAudioEncoder.instances.length;
	encoder.config.update((config) => ({ ...config, autoselect: false }));
	await settle();
	expect(env.rendition.config.peek()).toMatchObject({ autoselect: false });
	encoder.config.update((config) => ({ ...config, preference: -2 }));
	await settle();
	expect(env.rendition.config.peek()).toMatchObject({ autoselect: false, preference: -2 });
	env.enabled.set(false);
	encoder.config.update((config) => ({ ...config, autoselect: true, preference: 0 }));
	await settle();
	const disabled = JSON.parse(JSON.stringify(env.rendition.config.peek()));
	expect(disabled.enabled).toBe(false);
	expect(disabled).not.toHaveProperty("autoselect");
	expect(disabled).not.toHaveProperty("preference");
	expect(FakeAudioEncoder.instances).toHaveLength(instances);
});

// The catalog bitrate is a maximum: lowering the knob retunes the encoder, raising it raises both.
test("the catalog bitrate only rises", async () => {
	using _webcodecs = installFakeWebCodecs();
	using env = await setup({ mime: "opus", bitrate: 64_000 });
	const { encoder } = env;
	expect(env.config.bitrate).toBe(64_000);
	expect(encoder.out.catalog.peek()?.bitrate as number | undefined).toBe(64_000);

	let reconfigured = configured();
	encoder.config.update((config) => ({ ...config, codec: { mime: "opus", bitrate: 32_000 } }));
	expect((await reconfigured).bitrate).toBe(32_000);
	await settle();
	expect(encoder.out.catalog.peek()?.bitrate as number | undefined).toBe(64_000);

	reconfigured = configured();
	encoder.config.update((config) => ({ ...config, codec: { mime: "opus", bitrate: 96_000 } }));
	expect((await reconfigured).bitrate).toBe(96_000);
	await settle();
	expect(encoder.out.catalog.peek()?.bitrate as number | undefined).toBe(96_000);
});

test("a short encoder stall keeps every admitted Opus frame contiguous", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _clock = manualAt(0);
	using env = await setup();
	const codec = FakeAudioEncoder.instances[0];
	FakeAudioEncoder.LAG = Infinity;
	for (let i = 0; i < 12; i++) {
		await env.feed.push({ timestamp: Duration.millis(i * 20), channels: [new Float32Array(960)] });
	}
	await env.feed.drain();

	expect(codec.outstanding).toBe(12);
	expect(env.written).toEqual([]);

	codec.release(codec.outstanding);
	expect(env.written.map(([timestamp]) => timestamp)).toEqual(Array.from({ length: 12 }, (_, i) => i * 20_000));
});

test("a stalled live encoder bounds outstanding work and resumes after one precise break", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _clock = manualAt(0);
	using env = await setup();
	using warn = spyOn(console, "warn").mockImplementation(() => {});
	const codec = FakeAudioEncoder.instances[0];
	FakeAudioEncoder.LAG = Infinity;
	for (let i = 0; i < 200; i++) {
		await env.feed.push({ timestamp: Duration.millis(i * 20), channels: [new Float32Array(960)] });
	}
	await env.feed.drain();
	const held = codec.outstanding;
	expect(held).toBeLessThanOrEqual(32);
	expect(warn).toHaveBeenCalledWith("moq-publish: audio encoder overloaded, dropping captured frames", { limit: 32 });
	expect(env.written).toEqual([]);

	codec.release(codec.outstanding);
	FakeAudioEncoder.LAG = 2;
	await env.feed.push({ timestamp: Duration.secs(4), channels: [new Float32Array(960 * 4)] });
	await env.feed.drain();
	expect(env.written).toEqual([
		...Array.from({ length: held }, (_, i): [number, number] => [i * 20_000, 1]),
		[held * 20_000 - 1, 0],
		[4_000_000, 1],
		[4_020_000, 1],
	]);
});

test("live audio waiting for an AAC drain shares the outstanding input limit", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _clock = manualAt(0);
	using env = await setup("aac");
	const codec = FakeAudioEncoder.instances[0];
	FakeAudioEncoder.LAG = 5;
	const flush = codec.flush.bind(codec);
	const resume = Promise.withResolvers<void>();
	spyOn(codec, "flush").mockImplementationOnce(() => resume.promise.then(flush));
	await env.feed.push({ timestamp: Duration.secs(1), channels: [new Float32Array(1024 * 4)] });
	// The gap starts a flush. All the later frames arrive while the primer and those four are still owed.
	await env.feed.push({ timestamp: Duration.secs(2), channels: [new Float32Array(1024 * 100)] });
	await env.feed.drain();
	expect(env.written).toEqual([]);
	resume.resolve();
	await settle();
	// Each side of the gap adds its primer to the four frames, which fills a group.
	expect(env.written.filter(([, bytes]) => bytes)).toHaveLength(10);
	expect(env.written.filter(([, bytes]) => !bytes)).toEqual([
		[1_085_333, 0],
		[2_085_333, 0],
	]);
	expect(env.encoder.out.error.peek()).toBeUndefined();
});

// The catalog is static: a rendition whose frames trail the clock, or arrive in late batches,
// never republishes it with a measured `delay`.
test("late batches leave the catalog as declared", async () => {
	using _webcodecs = installFakeWebCodecs();
	using clock = manualAt(0);
	using env = await setup();
	const codec = FakeAudioEncoder.instances[0];
	FakeAudioEncoder.LAG = Infinity;
	let declared: Catalog.AudioConfig | undefined;
	for (let i = 0; i < 470; i++) {
		if (i === 400) {
			codec.release(codec.outstanding);
			FakeAudioEncoder.LAG = 0;
		}
		clock.set(i * 20);
		await env.feed.push({ timestamp: Duration.millis(i * 20), channels: [new Float32Array(960)] });
		await env.feed.drain();
		if (i >= 200 && i < 400 && i % 25 === 24) codec.release(codec.outstanding);
		declared ??= env.encoder.out.catalog.peek();
	}
	expect(env.written.at(-1)).toEqual([9_380_000, 1]);
	expect(declared).toBeDefined();
	expect(env.encoder.out.catalog.peek()).toEqual(declared);
	expect(env.encoder.out.catalog.peek()?.delay).toBeUndefined();
});

// Regression: codec settings that can't resolve left the encoder unsettled, so `<moq-publish>` never
// announced and withheld every other rendition with it.
test("settles when the codec settings can't resolve", async () => {
	using _webcodecs = installFakeWebCodecs();
	const error = spyOn(console, "error").mockImplementation(() => {});
	const capture = {
		in: { source: new Signal(undefined) },
		out: {
			root: new Signal(undefined),
			format: new Signal<Format>({ sampleRate: 48_000, channelCount: 1 }),
			frames: new Signal(undefined),
		},
		blocked: new Signal(undefined),
	};
	const encoder = new Encoder("audio", {
		capture: capture as never,
		config: { codec: { mime: "opus", frameDuration: Duration.millis(15) } },
	});

	try {
		await settle();
		expect(encoder.out.catalog.peek()).toBeUndefined();
		expect(encoder.settled.peek()).toBe(true);
		expect(encoder.out.error.peek()?.message).toContain("15");
		expect(error).toHaveBeenCalled();

		// A valid duration resolves, and the config keeps it settled.
		const ready = encoder.out.catalog.changed();
		encoder.config.update((config) => ({ ...config, codec: { mime: "opus", frameDuration: Duration.millis(20) } }));
		await ready;
		await settle();
		expect(encoder.out.catalog.peek()).toBeDefined();
		expect(encoder.settled.peek()).toBe(true);
		expect(encoder.out.error.peek()).toBeUndefined();
	} finally {
		encoder.close();
		error.mockRestore();
	}
});

// A polyfill whose files 404 left the encoder failed without saying why.
test("reports a codec fallback that failed to load, until new settings load it", async () => {
	using _webcodecs = installFakeWebCodecs();
	const error = spyOn(console, "error").mockImplementation(() => {});
	const failure = new Error("failed to load the libav audio fallback");
	const polyfill = spyOn(Browser.Libav, "polyfill").mockRejectedValueOnce(failure);
	const encoder = new Encoder("audio", { capture: fakeCapture(new Feed()) as never });
	try {
		await settle();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.failed.peek()).toBe(true);
		expect(encoder.out.catalog.peek()).toBeUndefined();

		const ready = encoder.out.catalog.changed();
		encoder.config.set({ codec: { mime: "opus", bitrate: 64_000 } });
		await ready;
		await settle();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(encoder.failed.peek()).toBe(false);
	} finally {
		encoder.close();
		polyfill.mockRestore();
		error.mockRestore();
	}
});

test("retry reloads a codec fallback that failed, with the same settings", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _error = spyOn(console, "error").mockImplementation(() => {});
	const [first, second] = [new Error("offline"), new Error("still offline")];
	using polyfill = spyOn(Browser.Libav, "polyfill").mockRejectedValueOnce(first).mockRejectedValueOnce(second);
	const encoder = new Encoder("audio", { capture: fakeCapture(new Feed()) as never });
	try {
		await settle();
		expect(encoder.out.error.peek()).toBe(first);
		expect(polyfill).toHaveBeenCalledTimes(1);

		encoder.retry();
		await settle();
		expect(encoder.out.error.peek()).toBe(second);

		const ready = encoder.out.catalog.changed();
		encoder.retry();
		await ready;
		await settle();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(encoder.failed.peek()).toBe(false);
		expect(polyfill).toHaveBeenCalledTimes(3);

		// Healthy, so there is nothing to retry.
		encoder.retry();
		await settle();
		expect(polyfill).toHaveBeenCalledTimes(3);
	} finally {
		encoder.close();
	}
});

test("a closed audio encoder ignores retry", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _error = spyOn(console, "error").mockImplementation(() => {});
	using polyfill = spyOn(Browser.Libav, "polyfill").mockRejectedValueOnce(new Error("offline"));
	const encoder = new Encoder("audio", { capture: fakeCapture(new Feed()) as never });
	await settle();
	expect(encoder.out.error.peek()).toBeDefined();
	encoder.close();
	encoder.retry();
	await settle();
	expect(encoder.out.error.peek()).toBeUndefined();
	expect(polyfill).toHaveBeenCalledTimes(1);
});

// A join of zero would open a group per frame, so it refuses the rendition like any invalid knob,
// settling the gate without a config until a valid join arrives.
test("refuses a join that is not a positive duration", async () => {
	using _webcodecs = installFakeWebCodecs();
	const error = spyOn(console, "error").mockImplementation(() => {});
	for (const join of [Duration.ZERO]) {
		const capture = {
			in: { source: new Signal(undefined) },
			out: {
				root: new Signal(undefined),
				format: new Signal<Format>({ sampleRate: 48_000, channelCount: 1 }),
				frames: new Signal(undefined),
			},
			blocked: new Signal(undefined),
		};
		const encoder = new Encoder("audio", { capture: capture as never, config: { join } });
		try {
			await settle();
			expect(encoder.out.catalog.peek()).toBeUndefined();
			expect(encoder.settled.peek()).toBe(true);

			const ready = encoder.out.catalog.changed();
			encoder.config.update((config) => ({ ...config, join: Duration.millis(20) }));
			await ready;
			expect(encoder.out.catalog.peek()).toBeDefined();
		} finally {
			encoder.close();
		}
	}
	expect(error).toHaveBeenCalled();
	error.mockRestore();
});

// The broadcast reads every registered rendition's spacing, listed or not, so a refused join must not
// leave the old one for a new network broadcast to declare.
test("a refused join withdraws its group spacing", async () => {
	using _webcodecs = installFakeWebCodecs();
	const error = spyOn(console, "error").mockImplementation(() => {});
	const name = new Signal(Moq.Path.from("refused.hang"));
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name });
	const video = broadcast.video("video");
	video.join.set(Duration.millis(20));
	video.config.set({ codec: "avc1.640028", container: { kind: "legacy" } });
	// 20 ms Opus frames start a group every two frames for a 30 ms join.
	const encoder = new Encoder("audio", {
		broadcast,
		capture: fakeCapture(new Feed()) as never,
		config: { join: Duration.millis(30) },
	});
	try {
		await settle();
		expect(broadcast.out.join.peek()).toEqual(Duration.millis(40));

		encoder.config.update((config) => ({ ...config, join: Duration.millis(0) }));
		name.set(Moq.Path.from("renamed.hang"));
		await settle();
		expect(broadcast.out.join.peek()).toEqual(Duration.millis(20));
	} finally {
		encoder.close();
		broadcast.close();
		error.mockRestore();
	}
});

test("settles while the capture waits on a gesture", async () => {
	const capture = {
		in: { source: new Signal(undefined) },
		out: { root: new Signal(undefined), format: new Signal(undefined), frames: new Signal(undefined) },
		blocked: new Signal<"gesture" | undefined>("gesture"),
		failure: new Signal(undefined),
	};
	const encoder = new Encoder("audio", { capture: capture as never });

	try {
		await settle();
		expect(encoder.settled.peek()).toBe(true);

		// The gesture arrives, so a format is on its way: unsettled until it resolves.
		capture.blocked.set(undefined);
		await settle();
		expect(encoder.settled.peek()).toBe(false);
	} finally {
		encoder.close();
	}
});

async function settle(times = 5): Promise<void> {
	for (let i = 0; i < times; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
}

test("a failed audio encoder keeps its last catalog config disabled", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _now = manualAt(0);
	using _error = spyOn(console, "error").mockImplementation(() => {});
	using env = await setup();
	const live = FakeAudioEncoder.instances.at(-1);
	if (!live) throw new Error("expected live audio encoder");
	const failure = new Error("audio encoder failed");
	live.fail(failure);
	for (let i = 0; i < 10; i++) await Promise.resolve();
	expect(env.track.closed.peek()).toBeInstanceOf(Moq.Errors.Dropped);
	expect(env.encoder.out.error.peek()).toBe(failure);
	expect(env.encoder.out.catalog.peek()).toMatchObject({ codec: "opus", enabled: false });
	expect(env.encoder.out.active.peek()).toBe(false);
	expect(FakeAudioEncoder.instances).toHaveLength(1);
});

test("retry restarts a failed audio encoder under a fresh track name", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _now = manualAt(0);
	using _error = spyOn(console, "error").mockImplementation(() => {});
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("retry.hang") });
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(new Feed()) as never });
	let catalog: Json.Snapshot.Consumer<Catalog.Root> | undefined;
	try {
		await configuring;
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		const built = FakeAudioEncoder.instances.length;

		// Healthy, so there is nothing to retry.
		encoder.retry();
		await settle();
		expect(FakeAudioEncoder.instances).toHaveLength(built);

		const failure = new Error("audio encoder failed");
		FakeAudioEncoder.instances.at(-1)?.fail(failure);
		await settle();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);

		const reconfiguring = configured();
		encoder.retry();
		await reconfiguring;
		await settle();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(broadcast.out.active.peek()).toBe(net);
		catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		const config = (await catalog.latest())?.value.audio?.renditions.audio;
		expect(config?.enabled).not.toBe(false);
		expect(config?.track).toBeDefined();
		expect(config?.track).not.toBe("audio");
	} finally {
		catalog?.close();
		encoder.close();
		broadcast.close();
	}
});

test("audio failure stays local through demand changes and capture format re-arms a fresh track", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _now = manualAt(0);
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("failure.hang"),
		onDemand: "off",
	});
	const feed = new Feed();
	const capture = fakeCapture(feed);
	const estimate = new Signal<number | undefined>(10_000_000);
	const bandwidth = new Moq.Bandwidth.Allocator(estimate);
	const enabled = new Signal(true);
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: capture as never, bandwidth, enabled });
	let subscriber: Moq.Track.Subscriber | undefined;
	let siblingSubscriber: Moq.Track.Subscriber | undefined;
	let catalog: Json.Snapshot.Consumer<Catalog.Root> | undefined;
	let recovered: Moq.Track.Subscriber | undefined;
	const push = async (first: number, channels: number) => {
		for (let i = 0; i < 3; i++) {
			await feed.push({
				timestamp: Duration.micros((first + i) * 20_000),
				channels: Array.from({ length: channels }, () => new Float32Array(960)),
			});
		}
		await feed.drain();
	};
	let announced: Moq.Origin.Following | undefined;
	try {
		await configuring;
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		announced = broadcast.in.origin.peek()?.follow(broadcast.name.peek());
		const epoch = announced?.active.peek()?.identity;
		const sibling = broadcast.video("video");
		sibling.config.set({ codec: "avc1.640028", container: { kind: "legacy" } });
		await settle();
		siblingSubscriber = net.track("video").subscribe();
		subscriber = net.track("audio").subscribe();
		await settle();
		const siblingTrack = sibling.track.peek();
		if (!siblingTrack) throw new Error("expected demanded sibling track");
		expect(
			siblingTrack.appendGroup({ payload: new Uint8Array(), timestamp: Moq.Time.Timestamp.fromMicros(0) }).start,
		).toBe(0n);
		await push(0, 1); // 60 ms, so one open group
		expect((await subscriber.largest())?.group).toBe(0n);
		catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		expect((await catalog.latest())?.value.audio?.renditions.audio?.enabled).not.toBe(false);
		const live = FakeAudioEncoder.instances.at(-1);
		if (!live) throw new Error("expected live audio encoder");
		const failure = new Error("audio codec failed");
		live.fail(failure);
		await settle();
		expect(subscriber.closed.peek()).toBeInstanceOf(Moq.Errors.Dropped);
		expect(encoder.out.error.peek()).toBe(failure);
		expect((await catalog.latest())?.value.audio?.renditions.audio?.enabled).toBe(false);
		expect(encoder.out.active.peek()).toBe(false);
		const instances = FakeAudioEncoder.instances.length;
		subscriber.close();
		subscriber = net.track("audio").subscribe();
		broadcast.audio("audio/new");
		estimate.set(20_000_000);
		enabled.set(false);
		await settle();
		enabled.set(true);
		await settle();
		expect(subscriber.closed.peek()).toBeDefined();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);
		expect(FakeAudioEncoder.instances).toHaveLength(instances);
		expect(broadcast.out.active.peek()).toBe(net);
		expect(announced?.active.peek()?.identity).toBe(epoch);
		expect(
			siblingTrack.appendGroup({ payload: new Uint8Array(), timestamp: Moq.Time.Timestamp.fromMicros(1) }).start,
		).toBe(1n);

		const reconfiguring = configured();
		capture.out.format.set({ sampleRate: 48_000, channelCount: 2 });
		await reconfiguring;
		await settle();
		expect(encoder.out.error.peek()).toBeUndefined();
		const config = (await catalog.latest())?.value.audio?.renditions.audio;
		if (!config?.track) throw new Error("expected recovered track name");
		expect(config.track).not.toBe("audio");
		expect(config.numberOfChannels).toBe(Catalog.u53(2));
		expect(config.enabled).not.toBe(false);
		recovered = net.track(config.track).subscribe();
		await settle();
		await push(3, 2);
		expect((await recovered.largest())?.group).toBe(60_000n);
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

test("an audio failure without demand still recovers under a fresh track name", async () => {
	using _webcodecs = installFakeWebCodecs();
	using _now = manualAt(0);
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("idle.hang") });
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(new Feed()) as never });
	let catalog: Json.Snapshot.Consumer<Catalog.Root> | undefined;
	try {
		await configuring;
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		const live = FakeAudioEncoder.instances.at(-1);
		if (!live) throw new Error("expected audio encoder without demand");
		const failure = new Error("idle audio encoder failed");
		live.fail(failure);
		await settle();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);
		const failed = net.track("audio").subscribe();
		expect(failed.closed.peek()).toBeDefined();
		failed.close();
		encoder.config.update((config) => ({ ...config, lang: "es-419" }));
		await settle();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(encoder.out.catalog.peek()).toMatchObject({ lang: "es-419", enabled: false });

		const reconfiguring = configured();
		encoder.config.update((config) => ({ ...config, codec: { mime: "opus", bitrate: 64_000 } }));
		await reconfiguring;
		await settle();
		catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		const config = (await catalog.latest())?.value.audio?.renditions.audio;
		expect(config?.track).toBeDefined();
		expect(config?.track).not.toBe("audio");
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(broadcast.out.active.peek()).toBe(net);
	} finally {
		catalog?.close();
		encoder.close();
		broadcast.close();
	}
});

test.each(["failure first", "config first"])(
	"same-turn audio failure and config recovery keep a fresh track: %s",
	async (order) => {
		using _webcodecs = installFakeWebCodecs();
		using _now = manualAt(0);
		const broadcast = new Broadcast({
			origin: new Moq.Origin.Producer(),
			onDemand: "off",
			name: Moq.Path.from("coalesced.hang"),
		});
		const configuring = configured();
		const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(new Feed()) as never });
		let catalog: Json.Snapshot.Consumer<Catalog.Root> | undefined;
		try {
			await configuring;
			await settle();
			const net = broadcast.out.active.peek();
			if (!net) throw new Error("expected network broadcast");
			const live = FakeAudioEncoder.instances.at(-1);
			if (!live) throw new Error("expected idle audio encoder");
			const reconfiguring = configured();
			if (order === "config first")
				encoder.config.update((config) => ({ ...config, codec: { mime: "opus", bitrate: 64_000 } }));
			live.fail(new Error("idle encoder failed"));
			if (order === "failure first")
				encoder.config.update((config) => ({ ...config, codec: { mime: "opus", bitrate: 64_000 } }));
			await reconfiguring;
			await settle();
			catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
			const config = (await catalog.latest())?.value.audio?.renditions.audio;
			expect(config?.track).toBeDefined();
			expect(config?.track).not.toBe("audio");
			expect(encoder.out.error.peek()).toBeUndefined();
			// Encoding resumes on the fresh track without waiting for a subscriber.
			expect(encoder.out.active.peek()).toBe(true);
			expect(broadcast.out.active.peek()).toBe(net);
		} finally {
			catalog?.close();
			encoder.close();
			broadcast.close();
		}
	},
);

// Both policies preserve the past; only always-on spends encode work while idle.
test.each([undefined, "off", "all"] as const)(
	"a late subscriber reaches captured audio with either encoding policy (%p)",
	async (onDemand) => {
		using _webcodecs = installFakeWebCodecs();
		// The feed stamps capture from zero, so the media clock must too: at a real clock past the
		// subscription's 10s budget, the retained audio would already be stale.
		using _now = manualAt(0);
		const broadcast = new Broadcast({
			origin: new Moq.Origin.Producer(),
			name: Moq.Path.from("eager.hang"),
			onDemand,
		});
		const feed = new Feed();
		const configuring = configured();
		const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
		const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
		let late: Moq.Track.Subscriber | undefined;
		try {
			await configuring;
			await settle();
			const net = broadcast.out.active.peek();
			if (!net) throw new Error("expected network broadcast");
			expect(encoder.out.active.peek()).toBe(onDemand === "off");

			// One 20ms Opus frame per push, each its own group.
			let index = 0;
			const push = async (count: number) => {
				for (let i = 0; i < count; i++, index++) {
					await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
				}
				await feed.drain();
			};

			await push(4);
			expect(encoder.out.stats.peek().frames).toBe(onDemand === "off" ? 4 : 0);
			late = net.track("audio").subscribe(within(10_000));
			await settle();
			expect(encoder.out.active.peek()).toBe(true);
			await push(3);

			const group = await late.ordered().nextGroup();
			if (!group) throw new Error("expected a group");
			const frame = await group.readFrame();
			if (!frame) throw new Error("expected a frame");
			const [timestamp] = Moq.Varint.decode(frame.payload);
			// Buffered audio is encoded ahead of the live input on the capture clock.
			expect(group.start).toBe(0n);
			expect(timestamp).toBe(0);

			// Losing demand preserves the epoch and resumes raw retention.
			late.close();
			late = undefined;
			await settle();
			expect(discontinuity).not.toHaveBeenCalled();
			expect(encoder.out.active.peek()).toBe(onDemand === "off");
		} finally {
			discontinuity.mockRestore();
			late?.close();
			encoder.close();
			broadcast.close();
		}
	},
);

// An HLS export of an audio-only broadcast cuts segments on the audio group spacing and reads the
// media directly, so the catalog declares it before anything is encoded and advertises no records.
test("an audio-only broadcast declares its group spacing as the join interval", async () => {
	using _webcodecs = installFakeWebCodecs();
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("join.hang") });
	const feed = new Feed();
	const configuring = configured();
	// 20 ms Opus frames start a group every two frames for a 30 ms join.
	const encoder = new Encoder("audio", {
		broadcast,
		capture: fakeCapture(feed) as never,
		config: { join: Duration.millis(30) },
	});
	let catalog: Json.Snapshot.Consumer<Catalog.Root> | undefined;
	try {
		await configuring;
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		expect(encoder.out.active.peek()).toBe(false);

		catalog = new Json.Snapshot.Consumer<Catalog.Root>({ track: net.track(Broadcast.CATALOG_TRACK) });
		const root = (await catalog.latest())?.value;
		expect(root?.sync?.interval).toEqual(Catalog.u53(40));
		expect(root?.audio?.renditions.audio).toBeDefined();
		expect(root?.audio?.renditions.audio).not.toHaveProperty("hls");
	} finally {
		catalog?.close();
		encoder.close();
		broadcast.close();
	}
});

test("a backlog encode refusal aborts its rendition when demand arrives", async () => {
	using _webcodecs = installFakeWebCodecs();
	// The backlog expires against the media clock, which a loaded host would run past the frame's retention.
	using _now = manualAt(0);
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("refused.hang") });
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
	let subscriber: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		await feed.push({ timestamp: Duration.micros(0), channels: [new Float32Array(960)] });
		await feed.drain();
		const live = FakeAudioEncoder.instances.at(-1);
		if (!live) throw new Error("expected configured encoder");
		const failure = new Error("codec refused buffered input");
		using _encode = spyOn(live, "encode").mockImplementation(() => {
			throw failure;
		});
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		// A live-edge budget would leave the retained frame unencoded.
		subscriber = net.track("audio").subscribe({ ranges: [{}] });
		await settle();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(subscriber.closed.peek()).toBeInstanceOf(Moq.Errors.Dropped);
	} finally {
		subscriber?.close();
		encoder.close();
		broadcast.close();
	}
});

// Advancing capture and time independently catches a buffer bounded only by incoming timestamps,
// and forces the on-demand transition to replay history even before another live quantum arrives.
test("default audio replays the last second after three seconds without a subscriber", async () => {
	using _webcodecs = installFakeWebCodecs();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("raw.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		for (let index = 0; index < 150; index++) {
			await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
			await feed.drain();
			await clock.advance(Duration.millis(20));
		}
		expect(encoder.out.stats.peek().frames).toBe(0);
		expect(encoder.out.active.peek()).toBe(false);
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle();
		expect(encoder.out.stats.peek().frames).toBe(50);
		for (let index = 150; index < 153; index++) {
			await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
		}
		await feed.drain();
		// The subscription's one second reaches back from the newest frame, 152, to 102, which the
		// 100 ms group starting at frame 100 holds.
		const reader = late.ordered();
		const frames: number[] = [];
		while (frames.length < 53) {
			const group = await reader.nextGroup();
			if (!group) throw new Error("expected buffered group");
			for (;;) {
				const frame = await Promise.race([group.readFrame(), settle().then(() => undefined)]);
				if (!frame) break;
				frames.push(Moq.Varint.decode(frame.payload)[0] / 20_000);
			}
			group.close();
		}
		expect(frames).toEqual(Array.from({ length: 53 }, (_, index) => 100 + index));
	} finally {
		late?.close();
		encoder.close();
		broadcast.close();
	}
});

// Replayed groups reach the track as fresh arrivals, so only the encoder can tell they are old: a
// live viewer rejoining after seconds idle would otherwise wade through all of them first. A live
// join's max age bounds the replay, whatever its deprecated `min` states.
for (const min of [null, Duration.ZERO, Duration.secs(10)]) {
	const subscription = { ranges: [{ start: { live: { min, max: Duration.millis(130) } } }] };
	test(`demand replays only the retained audio a live join of min ${min?.asMillis()} still wants`, async () => {
		using _webcodecs = installFakeWebCodecs();
		const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("rejoin.hang") });
		const feed = new Feed();
		const configuring = configured();
		const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
		let late: Moq.Track.Subscriber | undefined;
		try {
			await configuring;
			await settle();
			for (let index = 0; index < 150; index++) {
				await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
			const net = broadcast.out.active.peek();
			if (!net) throw new Error("expected network broadcast");
			// At 3000 ms, a 130 ms budget still wants the frames ending after 2870 ms: 143 onward.
			late = net.track("audio").subscribe(subscription);
			await settle();
			expect(encoder.out.stats.peek().frames).toBe(7 - FakeAudioEncoder.LAG);
			await feed.push({ timestamp: Duration.micros(150 * 20_000), channels: [new Float32Array(960)] });
			await feed.drain();
			const group = await late.ordered().nextGroup();
			const frame = await group?.readFrame();
			if (!frame) throw new Error("expected a replayed frame");
			expect(Moq.Varint.decode(frame.payload)[0]).toBe(143 * 20_000);
		} finally {
			late?.close();
			encoder.close();
			broadcast.close();
		}
	});
}

// A range with an end asks for history up to it, so it gets the whole retention whatever its max, as
// Rust's twin does, and a join with no max drops nothing.
for (const [name, subscription] of [
	[
		"a join with an end",
		{ ranges: [{ start: { live: { min: null, max: Duration.millis(2_000) } }, end: 150n * 20_000n }] },
	],
	["a join with no max", { ranges: [{ start: { live: { min: null, max: null } } }] }],
] as [string, Moq.Track.Subscription][]) {
	test(`${name} replays the whole retention`, async () => {
		using _webcodecs = installFakeWebCodecs();
		const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("history.hang") });
		const feed = new Feed();
		const configuring = configured();
		const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
		let late: Moq.Track.Subscriber | undefined;
		try {
			await configuring;
			await settle();
			for (let index = 0; index < 150; index++) {
				await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
			const net = broadcast.out.active.peek();
			if (!net) throw new Error("expected network broadcast");
			late = net.track("audio").subscribe(subscription);
			await settle();
			expect(encoder.out.stats.peek().frames).toBe(150);
		} finally {
			late?.close();
			encoder.close();
			broadcast.close();
		}
	});
}

// A player switching renditions subscribes to both until the new one catches up. Whether the rendition
// it joins is new or resumed, the whole backlog it reaches back for is encoded before the next capture,
// and both renditions then encode every frame.
test("switching renditions replays each backlog before the next capture, then encodes both", async () => {
	using _webcodecs = installFakeWebCodecs();
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("switch.hang") });
	const enabled = new Signal(true);
	const encode = spyOn(Container.Legacy.Producer.prototype, "encode");
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	const feeds = [new Feed(), new Feed()];
	const encoders: Encoder[] = [];
	const viewers: Moq.Track.Subscriber[] = [];
	// Each frame carries its index, the alternate's offset by this.
	const ALT = 1000;
	const frames = (from: number, to: number) => Array.from({ length: to - from }, (_, i) => from + i);
	const emitted = () => encode.mock.calls.splice(0).map(([chunk]) => samplesOf(chunk)[0]);
	const split = (all: number[]) => [all.filter((id) => id < ALT), all.filter((id) => id >= ALT)];
	let next = 0;
	const push = async (count: number) => {
		for (const end = next + count; next < end; next++) {
			for (const [i, feed] of feeds.entries()) {
				await feed.push({
					timestamp: Duration.micros(next * 20_000),
					channels: [new Float32Array(960).fill(next + i * ALT)],
				});
				await feed.drain();
			}
			await clock.advance(Duration.millis(20));
		}
	};
	try {
		for (const [i, name] of ["audio", "audio-alt"].entries()) {
			const configuring = configured();
			const capture = fakeCapture(feeds[i]) as never;
			encoders.push(new Encoder(name, { broadcast, capture, enabled: i === 0 ? enabled : true }));
			await configuring;
			await settle();
		}
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		// A 120 ms delay and the 500 ms headroom to fetch it.
		const join = async (name: string) => {
			const viewer = net.track(name).subscribe(within(120 + Container.HEADROOM.asMillis()));
			viewers.push(viewer);
			await settle();
			return viewer;
		};

		const main = await join("audio");
		await push(10);
		expect(emitted()).toEqual(frames(0, 10));

		// A cold start: the alternate has never been wanted.
		await join("audio-alt");
		expect(emitted()).toEqual(frames(ALT, ALT + 10));
		await push(2);
		expect(split(emitted())).toEqual([frames(10, 12), frames(ALT + 10, ALT + 12)]);
		main.close();
		await settle();

		// The first rendition retains its audio, except while disabled for frames 50 to 52.
		await push(38);
		enabled.set(false);
		await settle();
		await push(3);
		enabled.set(true);
		await settle();
		await push(9);
		expect(emitted()).toEqual(frames(ALT + 12, ALT + 62));
		expect(discontinuity).not.toHaveBeenCalled();

		// The switch back. At 1240 ms, the join reaches the frames ending after 620 ms: 31 onward.
		await join("audio");
		expect(emitted()).toEqual([...frames(31, 50), ...frames(53, 62)]);
		// One break where the encoded audio ended before the expired frames, one at the disable.
		expect(discontinuity.mock.calls.map(([end]) => end)).toEqual([Duration.millis(240), Duration.millis(1000)]);
		await push(3);
		expect(split(emitted())).toEqual([frames(62, 65), frames(ALT + 62, ALT + 65)]);
		expect(discontinuity).toHaveBeenCalledTimes(2);
	} finally {
		encode.mockRestore();
		discontinuity.mockRestore();
		for (const viewer of viewers) viewer.close();
		for (const encoder of encoders) encoder.close();
		broadcast.close();
	}
});

// Demand without a live subscription, such as a fetch or a relay's TRACK sent ahead of its
// SUBSCRIBE, states no reach, so it replays nothing: the subscription that follows replays only what
// it reaches, instead of the whole retention arriving as fresh groups ahead of the live edge.
test("demand without a subscription keeps the retention for the subscription that follows", async () => {
	using _webcodecs = installFakeWebCodecs();
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("fetch.hang") });
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
	let fetched: Moq.Group.Consumer | undefined;
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		// A first viewer leaves group 0 in the cache for the fetch to find.
		const first = net.track("audio").subscribe({ ranges: [{}] });
		await settle();
		await feed.push({ timestamp: Duration.micros(0), channels: [new Float32Array(960)] });
		await feed.drain();
		first.close();
		await settle();
		const encoded = encoder.out.stats.peek().frames;
		for (let index = 1; index <= 150; index++) {
			await clock.advance(Duration.millis(20));
			await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
			await feed.drain();
		}
		// Held open, the fetched group keeps the track wanted with no subscription.
		fetched = await net.track("audio").fetchGroup(0n);
		await settle();
		expect(encoder.out.active.peek()).toBe(false);
		expect(encoder.out.stats.peek().frames).toBe(encoded);

		// At 3000 ms, a 130 ms budget still wants the frames ending after 2870 ms: 143 to 150.
		late = net.track("audio").subscribe(within(130));
		await settle();
		expect(encoder.out.stats.peek().frames).toBe(encoded + 8 - FakeAudioEncoder.LAG);
	} finally {
		late?.close();
		fetched?.close();
		encoder.close();
		broadcast.close();
	}
});

// A fetch no longer resumes encoding, so a group open when the last subscriber leaves has to end
// then, where the submitted audio does, or a fetch of it waits for a subscriber to return. It ends
// only after the codec emits what it owes for that group, which a lagging codec holds until the
// resume, and with no marker: the audio that follows continues it.
test.each([0, 1])("the group open when the subscriber leaves ends for a fetch (codec lag %p)", async (lag) => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = lag;
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("stop.hang") });
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", {
		broadcast,
		capture: fakeCapture(feed) as never,
		config: { join: Duration.millis(100) },
	});
	let viewer: Moq.Track.Subscriber | undefined;
	let fetched: Moq.Group.Consumer | undefined;
	const push = async (index: number) => {
		await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
		await feed.drain();
	};
	try {
		await configuring;
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		viewer = net.track("audio").subscribe({ ranges: [{}] });
		await settle();
		await push(0);
		await push(1);
		viewer.close();
		await settle();
		fetched = await net.track("audio").fetchGroup(0n);
		await settle();
		expect(fetched.end).toBe(lag ? undefined : 40_000n);

		// The codec owes the group's last frame until input resumes.
		viewer = net.track("audio").subscribe({ ranges: [{}] });
		await settle();
		await push(2);
		await settle();
		expect(fetched.end).toBe(40_000n);
		expect([fetched.tryReadFrame(), fetched.tryReadFrame(), fetched.tryReadFrame()].map((f) => !!f)).toEqual([
			true,
			true,
			false,
		]);
		// The resumed audio opens the next group with no marker before it.
		await push(3);
		await settle();
		const next = await net.track("audio").fetchGroup(40_000n);
		const first = next.tryReadFrame();
		if (!first) throw new Error("expected the resumed frame");
		expect(Moq.Varint.decode(first.payload)).toEqual([40_000, expect.any(Uint8Array)]);
		next.close();
	} finally {
		viewer?.close();
		fetched?.close();
		encoder.close();
		broadcast.close();
	}
});

// A codec holding the group's last frame keeps every group end owed behind it, so a peer churning
// its subscription with no audio in between must not grow that queue.
test("subscription churn with no new audio owes one group end", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 1;
	const broadcast = new Broadcast({ origin: new Moq.Origin.Producer(), name: Moq.Path.from("churn.hang") });
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", {
		broadcast,
		capture: fakeCapture(feed) as never,
		config: { join: Duration.millis(100) },
	});
	using cut = spyOn(Container.Legacy.Producer.prototype, "cut");
	let viewer: Moq.Track.Subscriber | undefined;
	const push = async (index: number) => {
		await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
		await feed.drain();
	};
	try {
		await configuring;
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		viewer = net.track("audio").subscribe({ ranges: [{}] });
		await settle();
		await push(0);
		for (let i = 0; i < 3; i++) {
			viewer.close();
			await settle();
			viewer = net.track("audio").subscribe({ ranges: [{}] });
			await settle();
			// Each resume drains an empty backlog, which releases nothing the codec still holds.
			await feed.drain();
		}
		// The held frame comes out with the next input, releasing what was owed behind it.
		await push(1);
		await settle();
		expect(cut).toHaveBeenCalledTimes(1);

		// Audio submitted since the last stop owes a new end.
		viewer.close();
		await settle();
		viewer = net.track("audio").subscribe({ ranges: [{}] });
		await settle();
		await push(2);
		await settle();
		expect(cut).toHaveBeenCalledTimes(2);
	} finally {
		viewer?.close();
		encoder.close();
		broadcast.close();
	}
});

// Replay catches up behind the live edge another rendition already reached; advertising that as
// `delay` would buffer playback by the retention for the rest of the broadcast.
test("replayed raw audio raises no catalog delay", async () => {
	using _webcodecs = installFakeWebCodecs();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("history.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		for (let index = 0; index < 150; index++) {
			await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
			await feed.drain();
			await clock.advance(Duration.millis(20));
		}
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle();
		for (let index = 150; index < 153; index++) {
			await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
		}
		await feed.drain();
		await settle();
		expect(encoder.out.stats.peek().frames).toBeGreaterThan(50);
		expect(encoder.out.catalog.peek()?.delay).toBeUndefined();
	} finally {
		late?.close();
		encoder.close();
		broadcast.close();
	}
});

// Losing demand keeps the epoch, but history that expires unencoded is a real gap: the frame
// before it must not read as lasting until the replay resumes.
test("expired raw audio ends the epoch before the replay resumes", async () => {
	using _webcodecs = installFakeWebCodecs();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("evicted.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	let subscriber: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		let index = 0;
		const push = async (count: number) => {
			for (const end = index + count; index < end; index++) {
				await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
		};

		subscriber = net.track("audio").subscribe();
		await settle();
		await push(4);
		subscriber.close();
		subscriber = undefined;
		await settle();
		expect(discontinuity).not.toHaveBeenCalled();

		// Twice the retention unwatched: the first half expires before anyone returns.
		await push(100);
		subscriber = net.track("audio").subscribe();
		await settle();
		expect(discontinuity).toHaveBeenCalledTimes(1);
		expect(discontinuity.mock.calls[0][0]).toEqual(Duration.micros(4 * 20_000));
	} finally {
		discontinuity.mockRestore();
		subscriber?.close();
		encoder.close();
		broadcast.close();
	}
});

// An OpusHead declaring `preSkip`, followed by `tail` so a test can tell which config produced it.
function opusHead(preSkip: number, tail = new Uint8Array()): Uint8Array {
	const head = new Uint8Array(19 + tail.length);
	head.set(new TextEncoder().encode("OpusHead"));
	const view = new DataView(head.buffer);
	view.setUint8(8, 1);
	view.setUint8(9, 1);
	view.setUint16(10, preSkip, true);
	view.setUint32(12, 48_000, true);
	head.set(tail, 19);
	return head;
}

const headOf = (config: AudioEncoderConfig) =>
	Buffer.from(opusHead(0, new TextEncoder().encode(JSON.stringify(config)))).toString("hex");

test("Opus description is probed with the exact live config before advertising", async () => {
	using _codecs = installFakeWebCodecs();
	FakeAudioEncoder.description = (config) => opusHead(0, new TextEncoder().encode(JSON.stringify(config)));
	using env = await setup({
		mime: "opus",
		frameDuration: Duration.millis(2.5),
		complexity: 3,
		packetlossperc: 7,
		useinbandfec: true,
		bitrate: 64000,
	});
	expect(env.encoder.out.catalog.peek()?.description).toBe(headOf(env.config));
	expect(FakeAudioEncoder.probes).toEqual([env.config]);
	expect(FakeAudioEncoder.instances).toHaveLength(1);
	expect(env.written).toHaveLength(0);
	const configuring = configured();
	env.capture.in.source.set({ track: {}, kind: "voice" } as never);
	const voice = await configuring;
	expect(voice.opus).toMatchObject({ application: "voip", signal: "voice" });
	expect(FakeAudioEncoder.probes.at(-1)).toEqual(voice);
	expect(env.encoder.out.catalog.peek()?.description).toBe(headOf(voice));
});

for (const boundary of ["mute", "disable", "capture gap"] as const) {
	test(`AAC lookahead stays before a ${boundary} marker`, async () => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.DELAY = 2112;
		FakeAudioEncoder.LAG = 2;
		using env = await setup("aac");
		const { encoder, enabled, feed, written } = env;
		const encode = spyOn(Container.Legacy.Producer.prototype, "encode");
		try {
			await feed.push({ timestamp: Duration.secs(1), channels: [new Float32Array(1024 * 6).fill(1)] });
			await feed.drain();
			if (boundary !== "capture gap") {
				if (boundary === "mute") encoder.muted.set(true);
				else enabled.set(false);
				await settle();
				await feed.push({ timestamp: Duration.millis(1500), channels: [new Float32Array(1024).fill(1)] });
				await feed.drain();
				encoder.muted.set(false);
				enabled.set(true);
				await settle();
			}
			const resumed = new Float32Array(1024 * 6);
			resumed[0] = 0.5;
			await feed.push({ timestamp: Duration.secs(2), channels: [resumed] });
			await feed.drain();
			await settle();

			// The primer and six chunks (including the two held), the marker, then the resumed primer and
			// four chunks.
			expect(written.slice(7, 10)).toEqual([
				[1_083_999, 0],
				[1_934_667, 1],
				[1_956_000, 1],
			]);
			const pcm = encode.mock.calls.slice(7).flatMap(([frame]) => [...samplesOf(frame)]);
			expect(pcm).toHaveLength(5120);
			expect(pcm.findIndex((sample) => sample !== 0)).toBe(1024 + 2112);
			expect(pcm[1024 + 2112]).toBe(0.5);
			expect(pcm).not.toContain(1);
			expect(encoder.out.error.peek()).toBeUndefined();
		} finally {
			encode.mockRestore();
		}
	});
}

// An AudioSpecificConfig cannot declare the encoder's priming, so each chunk is stamped that much
// earlier and the priming lands before the first input sample instead of delaying every one.
test("AAC chunks are stamped earlier by the measured priming", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.DELAY = 2112;
	using env = await setup("aac");
	const { feed, written, encoder } = env;
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	try {
		await feed.push({ timestamp: Duration.secs(1), channels: [new Float32Array(1024 * 4)] });
		await feed.drain();

		// 2112 samples at 48 kHz is 44 ms. The primer goes a frame before that.
		expect(written.map(([timestamp]) => timestamp)).toEqual([934_667, 956_000, 977_333, 998_667, 1_020_000]);
		expect(discontinuity).not.toHaveBeenCalled();
		// The catalog still carries the plain AudioSpecificConfig.
		expect(encoder.out.catalog.peek()?.description).toBe("1188");

		// A capture gap marks where the emitted audio ends, on the same earlier timeline.
		await feed.push({ timestamp: Duration.secs(2), channels: [new Float32Array(1024)] });
		await feed.drain();
		expect(discontinuity).toHaveBeenCalledTimes(1);
		expect(discontinuity.mock.calls[0][0]).toEqual(Duration.micros(1_041_333));
		expect(written.slice(-2).map(([timestamp]) => timestamp)).toEqual([1_934_667, 1_956_000]);
	} finally {
		discontinuity.mockRestore();
	}
});

// An encoder that emits no OpusHead leaves its lookahead undeclared, so the viewer would play every
// frame that late; the measured delay becomes the pre-skip of one synthesized in its place.
test("an Opus encoder without a description gets an OpusHead carrying the measured pre-skip", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.DELAY = 312;
	using env = await setup();
	const description = env.encoder.out.catalog.peek()?.description;
	expect(description).toBe(Buffer.from(opusHead(312)).toString("hex"));
	// Opus declares its delay, so the chunks keep their capture timestamps.
	await env.feed.push({ timestamp: Duration.secs(1), channels: [new Float32Array(960)] });
	await env.feed.drain();
	expect(env.written.map(([timestamp]) => timestamp)).toEqual([1_000_000]);
});

// A wrong pre-skip plays every frame early or late, and nothing downstream can repair it.
test.each([
	[0, false],
	[1, false],
	[2, true],
	[312, true],
])("an emitted OpusHead off the measured delay by %p samples fails the rendition: %p", async (off, fails) => {
	using _webcodecs = installFakeWebCodecs();
	const error = spyOn(console, "error").mockImplementation(() => {});
	FakeAudioEncoder.DELAY = 312;
	FakeAudioEncoder.description = () => opusHead(312 + off);
	const capture = fakeCapture(new Feed());
	const encoder = new Encoder("audio", { capture: capture as never });
	try {
		await settle(20);
		expect(encoder.settled.peek()).toBe(true);
		expect(encoder.out.catalog.peek() === undefined).toBe(fails);
		expect(error.mock.calls.length > 0).toBe(fails);
	} finally {
		encoder.close();
		error.mockRestore();
	}
});

// Chromium writes its lookahead into OpusHead at the input rate rather than RFC 7845's 48 kHz, so at
// 24 kHz it declares 156 where the impulse probe measures 312. The probe proves which units the
// encoder used and the catalog carries the 48 kHz value; a pre-skip matching neither still fails.
test.each(
	Catalog.Opus.SAMPLE_RATES.flatMap((rate) => {
		// 6.5 ms of lookahead, a whole number of samples at every Opus rate.
		const delay = (rate * 13) / 2000;
		const scaled = (delay * Catalog.Opus.DEFAULT_SAMPLE_RATE) / rate;
		return [
			[rate, delay, scaled],
			[rate, scaled, scaled],
			[rate, delay + 2, undefined],
			// Off by more than the one input sample a 48 kHz pre-skip can round to.
			[rate, scaled + Catalog.Opus.DEFAULT_SAMPLE_RATE / rate + 1, undefined],
		];
	}),
)("at %p Hz an emitted OpusHead declaring %p is advertised as %p", async (rate, declared, expected) => {
	using _webcodecs = installFakeWebCodecs();
	const error = spyOn(console, "error").mockImplementation(() => {});
	FakeAudioEncoder.DELAY = (rate * 13) / 2000;
	FakeAudioEncoder.description = () => opusHead(declared);
	const capture = fakeCapture(new Feed());
	capture.out.format.set({ sampleRate: rate, channelCount: 1 });
	const encoder = new Encoder("audio", { capture: capture as never });
	try {
		await settle(20);
		expect(encoder.settled.peek()).toBe(true);
		const description = encoder.out.catalog.peek()?.description;
		expect(description).toBe(expected === undefined ? undefined : Buffer.from(opusHead(expected)).toString("hex"));
		expect(error.mock.calls.length > 0).toBe(expected === undefined);
	} finally {
		encoder.close();
		error.mockRestore();
	}
});

// A disable stops taking capture, but the audio retained before it stays reachable: a subscriber
// arriving while disabled still gets it encoded, and otherwise it expires on its own.
test.each([false, true])("audio retained before a disable is encoded on demand (expired: %p)", async (expire) => {
	using _webcodecs = installFakeWebCodecs();
	const enabled = new Signal(true);
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("disabled.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, enabled, capture: fakeCapture(feed) as never });
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		for (let index = 0; index < 4; index++) {
			await feed.push({ timestamp: Duration.micros(index * 20_000), channels: [new Float32Array(960)] });
			await feed.drain();
			await clock.advance(Duration.millis(20));
		}
		enabled.set(false);
		await settle();
		// Disabling encodes nothing eagerly.
		expect(encoder.out.stats.peek().frames).toBe(0);
		if (expire) await clock.advance(Duration.millis(1100));

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle();
		expect(encoder.out.catalog.peek()?.enabled).toBe(false);
		expect(encoder.out.active.peek()).toBe(false);
		if (expire) {
			expect(encoder.out.stats.peek().frames).toBe(0);
			return;
		}
		// The history is encoded and its marker follows at once, since nothing else is owed while disabled.
		expect(encoder.out.stats.peek().frames).toBe(4);
		// The 80 ms retained share one group, which the marker closes.
		const group = await late.ordered().nextGroup();
		for (let index = 0; index < 4; index++) {
			const frame = await group?.readFrame();
			if (!frame) throw new Error("expected retained frame");
			expect(Moq.Varint.decode(frame.payload)[0]).toBe(index * 20_000);
		}
		expect(await group?.readFrame()).toBeUndefined();
		group?.close();
	} finally {
		late?.close();
		encoder.close();
		broadcast.close();
	}
});

// Audio captured for one audience must never reach another, such as after a page swaps the
// connection an element borrows, which discards it. A new origin alone keeps it: a pooled connection
// re-enabled after its linger hands out a fresh origin for the same audience.
test.each([false, true])("audio retained across an origin switch (discard: %p)", async (discard) => {
	using _webcodecs = installFakeWebCodecs();
	const first = new Moq.Origin.Producer();
	const second = new Moq.Origin.Producer();
	const origin = new Signal<Moq.Origin.Producer | undefined>(first);
	const broadcast = new Broadcast({
		origin,
		name: Moq.Path.from("swapped.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, enabled: true, capture: fakeCapture(feed) as never });
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const push = async (start: number, count: number) => {
			for (let index = 0; index < count; index++) {
				await feed.push({
					timestamp: Duration.micros(start + index * 20_000),
					channels: [new Float32Array(960)],
				});
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
		};
		await push(0, 4);
		origin.set(undefined);
		await settle();
		origin.set(second);
		if (discard) encoder.discard();
		await settle();
		await push(200_000, 3);
		expect(encoder.out.stats.peek().frames).toBe(0);

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle(20);
		const reader = late.ordered();
		const group = await reader.nextGroup();
		if (!group) throw new Error("expected a group");
		const timestamps: number[] = [];
		for (;;) {
			const frame = await Promise.race([group.readFrame(), settle().then(() => undefined)]);
			if (!frame) break;
			timestamps.push(Moq.Varint.decode(frame.payload)[0]);
		}
		group.close();
		expect(timestamps).toEqual(discard ? [200_000, 220_000, 240_000] : [0, 20_000, 40_000, 60_000]);
	} finally {
		late?.close();
		encoder.close();
		broadcast.close();
		first.close();
		second.close();
	}
});

// Re-enabled before anyone wanted it, the retained audio stays ahead of the break: all of it is
// encoded before the marker, then the resumed audio starts a fresh epoch.
test("audio retained across a disable and re-enable is served before the break", async () => {
	using _webcodecs = installFakeWebCodecs();
	const enabled = new Signal(true);
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("resumed.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, enabled, capture: fakeCapture(feed) as never });
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const push = async (start: number, count: number) => {
			for (let index = 0; index < count; index++) {
				await feed.push({
					timestamp: Duration.micros(start + index * 20_000),
					channels: [new Float32Array(960)],
				});
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
		};
		await push(0, 4);
		enabled.set(false);
		await settle();
		await push(80_000, 2); // dropped while disabled
		enabled.set(true);
		await settle();
		await push(200_000, 3);
		expect(encoder.out.stats.peek().frames).toBe(0);

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle(20);
		// The four retained frames, then the marker, then the three resumed.
		expect(encoder.out.stats.peek().frames).toBe(7);
		expect(discontinuity.mock.calls.map(([end]) => end)).toEqual([Duration.micros(80_000)]);
		// Each group's frames as [timestamp, payload bytes]; the resumed group is still open.
		const reader = late.ordered();
		const read: [number, number][][] = [];
		while (read.length < 3) {
			const group = await reader.nextGroup();
			if (!group) throw new Error("expected a group");
			const frames: [number, number][] = [];
			for (;;) {
				const frame = await Promise.race([group.readFrame(), settle().then(() => undefined)]);
				if (!frame) break;
				const [timestamp, payload] = Moq.Varint.decode(frame.payload);
				frames.push([timestamp, payload.byteLength]);
			}
			read.push(frames);
			group.close();
		}
		expect(read).toEqual([
			[
				[0, 1],
				[20_000, 1],
				[40_000, 1],
				[60_000, 1],
			],
			[[79_999, 0]],
			[
				[200_000, 1],
				[220_000, 1],
				[240_000, 1],
			],
		]);
	} finally {
		discontinuity.mockRestore();
		late?.close();
		encoder.close();
		broadcast.close();
	}
});

// A replay submits the whole backlog at once, so a gap inside it must break the timeline without
// dropping any frame of that drain still owed by the codec.
test("a capture gap inside replayed audio keeps every frame on both sides of it", async () => {
	using _webcodecs = installFakeWebCodecs();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("gap.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const push = async (start: number, count: number) => {
			for (let index = 0; index < count; index++) {
				await feed.push({
					timestamp: Duration.micros(start + index * 20_000),
					channels: [new Float32Array(960)],
				});
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
		};
		await push(0, 4);
		await push(200_000, 4);
		expect(encoder.out.stats.peek().frames).toBe(0);

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle(20);
		// Every frame on both sides of the gap.
		expect(encoder.out.stats.peek().frames).toBe(8);
		expect(discontinuity.mock.calls.map(([end]) => end)).toEqual([Duration.micros(80_000)]);
		// Each group's frames as [timestamp, payload bytes]; the resumed group is still open.
		const reader = late.ordered();
		const read: [number, number][][] = [];
		while (read.length < 3) {
			const group = await reader.nextGroup();
			if (!group) throw new Error("expected a group");
			const frames: [number, number][] = [];
			for (;;) {
				const frame = await Promise.race([group.readFrame(), settle().then(() => undefined)]);
				if (!frame) break;
				const [timestamp, payload] = Moq.Varint.decode(frame.payload);
				frames.push([timestamp, payload.byteLength]);
			}
			read.push(frames);
			group.close();
		}
		expect(read).toEqual([
			[
				[0, 1],
				[20_000, 1],
				[40_000, 1],
				[60_000, 1],
			],
			[[79_999, 0]],
			[
				[200_000, 1],
				[220_000, 1],
				[240_000, 1],
				[260_000, 1],
			],
		]);
	} finally {
		discontinuity.mockRestore();
		late?.close();
		encoder.close();
		broadcast.close();
	}
});

// A zero max age retains nothing, so a gap must not depend on the backlog to be noticed, or every
// frame after it would wait forever.
test("a capture gap without retention resumes the audio after it", async () => {
	using _webcodecs = installFakeWebCodecs();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("unretained.hang"),
		maxAge: Duration.millis(0),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
	const encode = spyOn(Container.Legacy.Producer.prototype, "encode");
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	let subscriber: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const push = async (start: number, count: number) => {
			for (let index = 0; index < count; index++) {
				await feed.push({
					timestamp: Duration.micros(start + index * 20_000),
					channels: [new Float32Array(960)],
				});
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
		};
		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		subscriber = net.track("audio").subscribe();
		await settle();

		await push(0, 4);
		await push(200_000, 4);

		expect(encode.mock.calls.map(([, timestamp]) => timestamp)).toEqual(
			[0, 20_000, 40_000, 60_000, 200_000, 220_000, 240_000, 260_000].map((t) => Duration.micros(t)),
		);
		expect(discontinuity.mock.calls.map(([end]) => end)).toEqual([Duration.micros(80_000)]);
	} finally {
		encode.mockRestore();
		discontinuity.mockRestore();
		subscriber?.close();
		encoder.close();
		broadcast.close();
	}
});

// Two disables before anyone listens leave two breaks in the backlog: each follows the audio before it.
test("every disable retained before demand gets its own break", async () => {
	using _webcodecs = installFakeWebCodecs();
	const enabled = new Signal(true);
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("twice.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, enabled, capture: fakeCapture(feed) as never });
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const push = async (start: number, count: number) => {
			for (let index = 0; index < count; index++) {
				await feed.push({
					timestamp: Duration.micros(start + index * 20_000),
					channels: [new Float32Array(960)],
				});
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
		};
		await push(0, 4);
		enabled.set(false);
		await settle();
		enabled.set(true);
		await settle();
		await push(200_000, 3);
		enabled.set(false);
		await settle();

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle(20);
		expect(encoder.out.stats.peek().frames).toBe(7);
		expect(discontinuity.mock.calls.map(([end]) => end)).toEqual([
			Duration.micros(80_000),
			Duration.micros(260_000),
		]);
	} finally {
		discontinuity.mockRestore();
		late?.close();
		encoder.close();
		broadcast.close();
	}
});

// History that expired while disabled leaves a break with nothing in flight, which must not stall
// the audio resumed after it.
test("a break after expired history keeps the resumed audio flowing", async () => {
	using _webcodecs = installFakeWebCodecs();
	const enabled = new Signal(true);
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("expired.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, enabled, capture: fakeCapture(feed) as never });
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const push = async (start: number, count: number) => {
			for (let index = 0; index < count; index++) {
				await feed.push({
					timestamp: Duration.micros(start + index * 20_000),
					channels: [new Float32Array(960)],
				});
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
		};
		await push(0, 4);
		enabled.set(false);
		await settle();
		await clock.advance(Duration.millis(1100));
		enabled.set(true);
		await settle();
		await push(2_000_000, 3);

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle(20);
		expect(encoder.out.stats.peek().frames).toBe(3);
		await push(2_060_000, 2);
		expect(encoder.out.stats.peek().frames).toBe(5);
	} finally {
		late?.close();
		encoder.close();
		broadcast.close();
	}
});

// Demand that arrives after a re-enable but before any resumed frame drains the retained audio first,
// so the break follows it rather than cutting it off with the codec mid-flight.
test("demand between a re-enable and the resumed audio still breaks after the retained audio", async () => {
	using _webcodecs = installFakeWebCodecs();
	const enabled = new Signal(true);
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("between.hang"),
		maxAge: Duration.millis(1000),
	});
	const feed = new Feed();
	const configuring = configured();
	const encoder = new Encoder("audio", { broadcast, enabled, capture: fakeCapture(feed) as never });
	const discontinuity = spyOn(Container.Legacy.Producer.prototype, "discontinuity");
	let late: Moq.Track.Subscriber | undefined;
	try {
		await configuring;
		await settle();
		const push = async (start: number, count: number) => {
			for (let index = 0; index < count; index++) {
				await feed.push({
					timestamp: Duration.micros(start + index * 20_000),
					channels: [new Float32Array(960)],
				});
				await feed.drain();
				await clock.advance(Duration.millis(20));
			}
		};
		await push(0, 4);
		enabled.set(false);
		await settle();
		enabled.set(true);
		await settle();

		const net = broadcast.out.active.peek();
		if (!net) throw new Error("expected network broadcast");
		late = net.track("audio").subscribe(within(1000));
		await settle(20);
		expect(encoder.out.stats.peek().frames).toBe(4);
		expect(discontinuity.mock.calls.map(([end]) => end)).toEqual([Duration.micros(80_000)]);

		await push(200_000, 3);
		expect(encoder.out.stats.peek().frames).toBe(7);
		expect(discontinuity).toHaveBeenCalledTimes(1);
	} finally {
		discontinuity.mockRestore();
		late?.close();
		encoder.close();
		broadcast.close();
	}
});

// What each epoch written to a track carries: its chunks' samples back to back, and their timestamps in
// microseconds. A player restarts its decoder at every marker, so each epoch decodes on its own.
function recordEpochs() {
	const epochs: { pcm: number[]; timestamps: number[]; ended: boolean }[] = [];
	const { encode, discontinuity } = Container.Legacy.Producer.prototype;
	const encoding = spyOn(Container.Legacy.Producer.prototype, "encode").mockImplementation(function (
		this: Container.Legacy.Producer,
		chunk,
		timestamp,
		keyframe,
	) {
		encode.call(this, chunk, timestamp, keyframe);
		if (epochs.at(-1)?.ended !== false) epochs.push({ pcm: [], timestamps: [], ended: false });
		const epoch = epochs[epochs.length - 1];
		epoch.pcm.push(...samplesOf(chunk));
		epoch.timestamps.push(timestamp.asMicros());
	});
	const marking = spyOn(Container.Legacy.Producer.prototype, "discontinuity").mockImplementation(function (
		this: Container.Legacy.Producer,
		end,
	) {
		discontinuity.call(this, end);
		const epoch = epochs.at(-1);
		if (epoch) epoch.ended = true;
	});
	return {
		epochs,
		[Symbol.dispose]() {
			encoding.mockRestore();
			marking.mockRestore();
		},
	};
}

// `count` distinct nonzero samples, so a lost, repeated, or reordered one shows.
const ramp = (from: number, count: number) => Float32Array.from({ length: count }, (_, i) => from + i);

// Each fake codec's priming, as its real one declares it: Opus in the OpusHead, AAC in its timestamps.
const PRIMING = { opus: 312, aac: 2112 };
// How much silence the encoder publishes ahead of each start: a frame for AAC, since a
// decoder can play its first chunk as silence.
const PRIMER = { opus: 0, aac: 1024 };

for (const codec of ["opus", "aac"] as const) {
	const priming = PRIMING[codec];
	const primer = PRIMER[codec];
	const frame = codec === "opus" ? 960 : 1024;
	// Ends mid-frame, just short of a frame, and exactly on one, whose lookahead still owes samples.
	test.each([
		[frame + 300, 0],
		[frame * 2 - 10, 2],
		[frame * 2, 0],
		[frame * 5, 2],
	])(`${codec} flush writes a turn of %p samples whole, and the next continues it (codec lag %p)`, async (n, lag) => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.DELAY = priming;
		FakeAudioEncoder.LAG = lag;
		using env = await setup(codec);
		using recorded = recordEpochs();
		const { feed, encoder, written, appended } = env;

		// Capture never pauses: each turn starts on the sample after the last one's end.
		for (let turn = 0; turn < 3; turn++) {
			const start = turn * n;
			await feed.push({
				timestamp: Duration.secs(1 + start / 48_000),
				channels: [ramp(1 + start, n)],
			});
			await encoder.flush();

			expect(recorded.epochs).toHaveLength(turn + 1);
			const { timestamps, ended, ...epoch } = recorded.epochs[turn];
			expect(epoch.pcm.slice(0, primer).every((sample) => sample === 0)).toBe(true);
			const pcm = epoch.pcm.slice(primer);
			expect(ended).toBe(true);
			expect(pcm.slice(0, priming).every((sample) => sample === 0)).toBe(true);
			expect(pcm.slice(priming, priming + n)).toEqual([...ramp(1 + start, n)]);
			expect(pcm.slice(priming + n).every((sample) => sample === 0)).toBe(true);
			expect(pcm.length - priming - n).toBeLessThan(frame);
			// The marker is the newest group, after the turn's own, both whole.
			expect(written.at(-1)?.[1]).toBe(0);
			for (const group of appended) expect(group.closed.peek()).toBeNull();
			// Each turn is stamped where it was captured, moved only past the last one's padding
			// and its own primer.
			const shift = codec === "aac" ? priming / 48_000 : 0;
			const late = timestamps[0] - Math.round((1 + (start - primer) / 48_000 - shift) * 1_000_000);
			expect(late).toBeGreaterThanOrEqual(0);
			expect(late).toBeLessThanOrEqual(turn * Math.ceil(((priming + primer) * 1_000_000) / 48_000 + 2));
		}
		const times = written.map(([timestamp]) => timestamp);
		expect(times).toEqual([...times].sort((a, b) => a - b));
		expect(encoder.out.error.peek()).toBeUndefined();

		// A real pause puts the next turn back on the capture clock.
		await feed.push({ timestamp: Duration.secs(3), channels: [ramp(1, frame)] });
		await encoder.flush();
		expect(recorded.epochs[3].timestamps[0]).toBe(
			Math.round((3 - (codec === "aac" ? (priming + primer) / 48_000 : 0)) * 1_000_000),
		);
	});

	// The codec takes no input until its flush settles, so audio captured meanwhile queues behind it.
	test(`${codec} audio captured while a flush drains the codec starts the next turn`, async () => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.DELAY = priming;
		FakeAudioEncoder.LAG = 2;
		using env = await setup(codec);
		using recorded = recordEpochs();
		const { feed, encoder } = env;
		const [encoding] = FakeAudioEncoder.instances;
		const draining = Promise.withResolvers<void>();
		const release = Promise.withResolvers<void>();
		const flush = encoding.flush.bind(encoding);
		encoding.flush = async () => {
			draining.resolve();
			await release.promise;
			await flush();
		};

		const push = (from: number, count: number) =>
			feed.push({ timestamp: Duration.secs(1 + from / 48_000), channels: [ramp(1 + from, count)] });
		await push(0, 1500);
		let settled = false;
		const first = encoder.flush().then(() => {
			settled = true;
		});
		await draining.promise;
		await push(1500, 700);
		await push(2200, 800);
		// A second flush ends the turn those started, behind the first.
		const second = encoder.flush();
		await feed.drain();
		await settle();
		expect(settled).toBe(false);
		release.resolve();
		await first;
		await second;

		expect(recorded.epochs).toHaveLength(2);
		expect(recorded.epochs[0].pcm.slice(primer + priming, primer + priming + 1500)).toEqual([...ramp(1, 1500)]);
		expect(recorded.epochs[1].pcm.slice(primer + priming, primer + priming + 1500)).toEqual([...ramp(1501, 1500)]);
		expect(encoder.out.error.peek()).toBeUndefined();
	});
}

// Chrome's AAC on Windows adds no priming, and its decoder plays the first chunk after a start as silence.
for (const [codec, priming] of [
	["opus", PRIMING.opus],
	["aac", PRIMING.aac],
	["aac", 0],
] as const) {
	const frame = codec === "opus" ? 960 : 1024;
	const primer = PRIMER[codec];
	test(`${codec} with ${priming} samples of priming keeps an impulse just after every start`, async () => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.DELAY = priming;
		using env = await setup(codec);
		using recorded = recordEpochs();
		const { encoder, enabled, feed } = env;
		const turn = async (at: number) => {
			const pcm = new Float32Array(frame * 4);
			pcm[40] = 1;
			await feed.push({ timestamp: Duration.secs(at), channels: [pcm] });
			await feed.drain();
		};
		const gapless = (frame * 4) / 48_000;
		await turn(1);
		await encoder.flush();
		// Capture never paused, so this one starts on the last one's end.
		await turn(1 + gapless);
		await encoder.flush();
		await turn(2);
		// A capture gap.
		await turn(3);
		encoder.muted.set(true);
		await settle();
		encoder.muted.set(false);
		await settle();
		await turn(4);
		enabled.set(false);
		await settle();
		enabled.set(true);
		await settle();
		await turn(5);
		await encoder.flush();

		const starts = [1, 1 + gapless, 2, 3, 4, 5];
		expect(recorded.epochs).toHaveLength(starts.length);
		for (const [i, { pcm, timestamps }] of recorded.epochs.entries()) {
			const heard = codec === "aac" ? pcm.fill(0, 0, frame) : pcm;
			const at = heard.indexOf(1);
			expect(at).toBe(primer + priming + 40);
			// Opus declares its priming in the catalog instead of its timestamps.
			const played = timestamps[0] / 1_000_000 + (at - (codec === "opus" ? priming : 0)) / 48_000;
			const late = played - starts[i] - 40 / 48_000;
			// Only the gapless turn moves, past the last one's padding and by its own primer.
			expect(late).toBeGreaterThan(-0.000_002);
			expect(late).toBeLessThan(i === 1 ? (primer + priming) / 48_000 + 0.000_01 : 0.000_002);
		}
		expect(encoder.out.error.peek()).toBeUndefined();
	});
}

// Restarting the codec to finish a closing track doesn't break the timeline: the next track continues it,
// and a primer published there would play over the end of the old one.
test("an AAC track continuing a closed one starts at its own audio", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await switching("aac");
	await env.push(3);
	const encode = spyOn(Container.Legacy.Producer.prototype, "encode");
	let listener: Moq.Track.Subscriber | undefined;
	try {
		env.name.set(Moq.Path.from("renamed.hang"));
		await settle();
		const renamed = env.broadcast.out.active.peek();
		if (!renamed) throw new Error("no publication");
		listener = renamed.track("audio").subscribe(within(1000));
		await settle();
		const before = encode.mock.calls.length;
		await env.push(4);
		const first = encode.mock.calls[before];
		expect(first[1]).toEqual(Duration.micros(64_000));
		expect(samplesOf(first[0])[0]).toBe(3);
		expect(env.encoder.out.error.peek()).toBeUndefined();
	} finally {
		listener?.close();
		encode.mockRestore();
	}
});

// Every turn ends just far enough into a frame for its padding to need another, so each moves the next.
test("no gapless turn loses its onset however many came before", async () => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.DELAY = PRIMING.opus;
	using env = await setup();
	using recorded = recordEpochs();
	const n = 960 + 650;
	for (let turn = 0; turn < 40; turn++) {
		await env.feed.push({ timestamp: Duration.secs(1 + (turn * n) / 48_000), channels: [ramp(1, n)] });
		await env.encoder.flush();
		expect(recorded.epochs[turn].pcm.slice(PRIMING.opus, PRIMING.opus + n)).toEqual([...ramp(1, n)]);
	}
});

// Decoded samples cross two streams on their way to the encoder, and a 44.1 kHz file a resampler too.
// `flush` follows the last block with no turn of the event loop between them.
test.each([48_000, 44_100])("flush reaches decoded %p Hz samples enqueued just before it", async (rate) => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.DELAY = PRIMING.opus;
	FakeAudioEncoder.LAG = 2;
	let source!: ReadableStreamDefaultController<AudioData>;
	const samples = new ReadableStream<AudioData>({
		start(controller) {
			source = controller;
		},
	});
	const capture = new Audio.Capture({ source: { samples, sampleRate: rate, channelCount: 1 } });
	try {
		using env = await setup("opus", undefined, capture);
		using recorded = recordEpochs();
		const block = 441;
		const blocks = 12;
		for (let i = 0; i < blocks; i++) {
			source.enqueue(
				new FakeAudioData({
					format: "f32-planar",
					sampleRate: rate,
					numberOfChannels: 1,
					numberOfFrames: block,
					timestamp: Math.round((i * block * 1_000_000) / rate),
					data: new Float32Array(block).fill(1),
				}),
			);
		}
		await env.encoder.flush();

		expect(recorded.epochs).toHaveLength(1);
		const { pcm, ended } = recorded.epochs[0];
		expect(ended).toBe(true);
		const total = Math.round((blocks * block * 48_000) / rate);
		// The resampler rounds the clip's edges off, so half the level marks where it ends.
		const last = pcm.findLastIndex((sample) => sample > 0.5);
		expect(Math.abs(last + 1 - PRIMING.opus - total)).toBeLessThanOrEqual(1);
	} finally {
		capture.close();
	}
});

// The probe holds capture back, so a turn over before it finishes ends once the pipeline replays it.
test("a turn flushed during the config probe waits for the encoder", async () => {
	using _webcodecs = installFakeWebCodecs();
	const probe = Promise.withResolvers<void>();
	FakeAudioEncoder.probing = probe;
	const feed = new Feed();
	const broadcast = new Broadcast({
		origin: new Moq.Origin.Producer(),
		name: Moq.Path.from("probe.hang"),
		onDemand: "off",
	});
	const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
	using recorded = recordEpochs();
	try {
		await feed.push({ timestamp: Duration.ZERO, channels: [ramp(1, 1500)] });
		let settled = false;
		const turn = encoder.flush().then(() => {
			settled = true;
		});
		// Anything captured before the turn is cut would join it.
		await yieldNow();
		await feed.push({ timestamp: Duration.secs(1500 / 48_000), channels: [ramp(1501, 960)] });
		await feed.drain();
		await settle();
		expect(settled).toBe(false);
		probe.resolve();
		await turn;
		await settle();
		expect(recorded.epochs[0].pcm.slice(0, 1500)).toEqual([...ramp(1, 1500)]);
		expect(recorded.epochs[0].ended).toBe(true);
		expect(recorded.epochs[1].pcm).toEqual([...ramp(1501, 960)]);
	} finally {
		probe.resolve();
		encoder.close();
		broadcast.close();
	}
});

// Without a subscriber the turn, its padded tail included, is retained like any other audio.
for (const [name, maxAge, wait, reach, epochs] of [
	["replays to history before it expires", 1000, 0, undefined, 2],
	["is gone once expired", 1000, 1100, undefined, 1],
	["is skipped by a live join short of it", 1000, 500, 100, 1],
	["is dropped by a zero max age", 0, 0, undefined, 1],
] as const) {
	test(`a turn flushed with no subscriber ${name}`, async () => {
		using _webcodecs = installFakeWebCodecs();
		FakeAudioEncoder.DELAY = PRIMING.opus;
		const broadcast = new Broadcast({
			origin: new Moq.Origin.Producer(),
			name: Moq.Path.from("turn.hang"),
			maxAge: Duration.millis(maxAge),
		});
		const feed = new Feed();
		const configuring = configured();
		const encoder = new Encoder("audio", { broadcast, capture: fakeCapture(feed) as never });
		using recorded = recordEpochs();
		let late: Moq.Track.Subscriber | undefined;
		try {
			await configuring;
			await settle();
			clock.jump(Duration.secs(1500 / 48_000));
			await feed.push({ timestamp: Duration.ZERO, channels: [ramp(1, 1500)] });
			await encoder.flush();
			expect(recorded.epochs).toHaveLength(0);
			await clock.advance(Duration.millis(wait));

			const net = broadcast.out.active.peek();
			if (!net) throw new Error("expected network broadcast");
			late = net.track("audio").subscribe(reach === undefined ? { ranges: [{ end: 1n << 40n }] } : within(reach));
			await settle();
			if (epochs === 2) {
				expect(recorded.epochs[0].pcm.slice(PRIMING.opus, PRIMING.opus + 1500)).toEqual([...ramp(1, 1500)]);
				expect(recorded.epochs[0].ended).toBe(true);
			}
			// The next turn starts its own epoch, whatever became of the last.
			await feed.push({ timestamp: Duration.secs(2), channels: [ramp(5000, 960)] });
			await encoder.flush();
			expect(recorded.epochs).toHaveLength(epochs);
			expect(recorded.epochs.at(-1)?.timestamps[0]).toBe(2_000_000);
			expect(recorded.epochs.at(-1)?.ended).toBe(true);
			expect(encoder.out.error.peek()).toBeUndefined();
		} finally {
			late?.close();
			encoder.close();
			broadcast.close();
		}
	});
}

test("flush resolves with nothing to send", async () => {
	using _webcodecs = installFakeWebCodecs();
	const unattached = new Encoder("audio");
	await unattached.flush();
	unattached.close();
	await unattached.flush();

	using env = await setup();
	const { encoder, enabled, feed, written } = env;
	await encoder.flush();
	const off = [
		[() => encoder.muted.set(true), () => encoder.muted.set(false)],
		[() => enabled.set(false), () => enabled.set(true)],
	];
	for (const [stop, start] of off) {
		stop();
		await settle();
		await feed.push({ timestamp: Duration.secs(1), channels: [ramp(1, 1500)] });
		await encoder.flush();
		start();
		await settle();
	}
	await encoder.flush();
	// Only the declared silence, which carries no audio.
	expect(written.filter(([, bytes]) => bytes > 0)).toEqual([]);
	expect(FakeAudioEncoder.instances).toHaveLength(1);
});

// Whatever takes the codec away mid-flush, the turn has nothing left to wait for.
test.each(["close", "error", "rebuild"] as const)("a flush in flight settles on %s", async (race) => {
	using _webcodecs = installFakeWebCodecs();
	FakeAudioEncoder.LAG = 2;
	using env = await setup();
	const { encoder, feed } = env;
	const [codec] = FakeAudioEncoder.instances;
	const draining = Promise.withResolvers<void>();
	codec.flush = () => {
		draining.resolve();
		return new Promise(() => {});
	};
	await feed.push({ timestamp: Duration.secs(1), channels: [ramp(1, 1500)] });
	const turns = [encoder.flush(), encoder.flush()];
	await draining.promise;
	if (race === "close") encoder.close();
	else if (race === "error") codec.fail(new Error("codec died"));
	else encoder.config.set({ codec: { mime: "opus", frameDuration: Duration.millis(10) } });
	await Promise.all(turns);
	await encoder.flush();
	expect(encoder.out.error.peek() !== undefined).toBe(race === "error");
});
