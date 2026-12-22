/**
 * A player on the device's own audio output, fed by the browser's own encoders with no relay.
 *
 * One broadcast changes codec, sample rate and channel count while a single gesture unlocks it. Built
 * into one classic script, so WebDriver can put it into any secure page: a phone on USB cannot reach
 * this machine's localhost, and WebCodecs and AudioWorklet need a secure context.
 *
 * @module
 */
import * as Browser from "@moq/browser";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Legacy, MAX_AGE } from "@moq/hang/container";
import { Snapshot } from "@moq/json";
import { Origin, Path, Time } from "@moq/net";
import { Player } from "@moq/watch";
import { type Tap, tap } from "../../../../audio-quality/clients/js/src/tap.ts";
import { BALANCE, type Heard, hear, STAGES } from "../src/playout.ts";

type Stage = (typeof STAGES)[number];

/** How long a stage's encoder hears its tone before and after what is published, to settle the codec. */
const MARGIN = 300;
/** Fixed, so nothing the estimator does stretches the tones whose length is measured. */
const DELAY = 500;
/** One reading of the output's clock. Times in ms. */
export type Reading = {
	at: number;
	current: number;
	/** The context time sounding now: `getOutputTimestamp()` carried forward to this instant, as the player reads it. */
	sounding: number;
	output: number;
	base: number;
	/** The audio playhead less the clock video plays from. */
	lead?: number;
	/** The clock video plays from. */
	clock?: number;
};

/**
 * Make the output take `ms` longer to sound, as a Bluetooth headset does, in this engine's own terms:
 * `outputLatency` grows everywhere, and `getOutputTimestamp()` falls behind only where it already
 * counts that latency. Safari's names the sample its device callback is taking.
 */
function delayOutput(ms: number, stamped: boolean): void {
	const prototype = AudioContext.prototype;
	const latency = Object.getOwnPropertyDescriptor(prototype, "outputLatency")?.get;
	if (!latency) throw new Error("no outputLatency to delay");
	Object.defineProperty(prototype, "outputLatency", {
		configurable: true,
		get(this: AudioContext) {
			return latency.call(this) + ms / 1000;
		},
	});
	if (!stamped) return;
	const stamp = prototype.getOutputTimestamp;
	prototype.getOutputTimestamp = function (this: AudioContext) {
		const { contextTime = 0, performanceTime = 0 } = stamp.call(this);
		return { contextTime: Math.max(0, contextTime - ms / 1000), performanceTime };
	};
}

/** What a stage's audio went through between its packets and the output. */
export type Decoded = {
	/** Every rate the browser's decoder produced, in Hz. */
	rates: number[];
	/** Output samples each of the player's rate converters still held when the stage ended. */
	owed: number[];
};

/** Watch the decoders and rate converters the player builds from here on, for {@link Decoded}. */
function watchDecoding(starts: number[]): (rate: number) => Decoded[] {
	const rates = STAGES.map(() => new Set<number>());
	const Native = window.AudioDecoder;
	window.AudioDecoder = class extends Native {
		constructor(init: AudioDecoderInit) {
			const target: { rates?: Set<number> } = {};
			super({
				...init,
				output: (data) => {
					target.rates?.add(data.sampleRate);
					init.output(data);
				},
			});
			const configure = this.configure.bind(this);
			this.configure = (config) => {
				target.rates =
					rates[STAGES.findIndex((s) => s.codec === config.codec && s.channels === config.numberOfChannels)];
				configure(config);
			};
		}
	};

	// Counted from the arrays themselves, not the converter's own bookkeeping.
	const converters = new Map<Browser.Resampler, { at: number; taken: number; made: number }>();
	const { push } = Browser.Resampler.prototype;
	Browser.Resampler.prototype.push = function (input) {
		const output = push.call(this, input);
		const count = converters.get(this) ?? { at: 0, taken: 0, made: 0 };
		converters.set(this, {
			at: input.timestamp.asMillis(),
			taken: count.taken + input.channels[0].length,
			made: count.made + (output?.channels[0].length ?? 0),
		});
		return output;
	};
	return (rate) =>
		STAGES.map((stage, i) => ({
			rates: [...rates[i]],
			owed: [...converters.values()]
				.filter(({ at }) => starts.findLastIndex((start) => start <= at) === i)
				.map(({ taken, made }) => (taken * rate) / stage.rate - made),
		}));
}

/** What a run measured. */
export type Result = {
	rate: number;
	/** The context's state before the gesture, and how many contexts the player built in all. */
	before: AudioContextState;
	contexts: number;
	/** Every state those contexts were in, in order. */
	states: string[];
	/** What each of {@link STAGES} sounded like. */
	heard: (Heard | null)[];
	/** What each of {@link STAGES} went through on the way there. */
	decoded: Decoded[];
	/**
	 * How far the clock video plays from had passed the broadcast's last sample when that sample
	 * reached the listener, in ms: its render time plus the output latency. Positive is audio late.
	 */
	skew: number;
	clicks: number;
	skips: number;
	underruns: number;
	readings: Reading[];
	errors: string[];
};

type Packet = { timestamp: number; data: Uint8Array };

async function encode(stage: Stage, start: number): Promise<Packet[]> {
	const packets: Packet[] = [];
	let failure: DOMException | undefined;
	const encoder = new AudioEncoder({
		output(chunk) {
			if (chunk.timestamp < start * 1000 || chunk.timestamp >= (start + stage.ms) * 1000) return;
			const data = new Uint8Array(chunk.byteLength);
			chunk.copyTo(data);
			packets.push({ timestamp: chunk.timestamp, data });
		},
		error: (error) => {
			failure = error;
		},
	});
	encoder.configure({
		codec: stage.codec,
		sampleRate: stage.rate,
		numberOfChannels: stage.channels,
		bitrate: 128_000,
		...(stage.codec === "opus" ? {} : { aac: { format: "aac" } }),
	} as AudioEncoderConfig);
	const from = start - MARGIN;
	const total = Math.round((stage.rate * (stage.ms + 2 * MARGIN)) / 1000);
	// One packet per input, as @moq/publish frames them: Safari stamps each AAC packet with its input's
	// timestamp, whatever the packet holds.
	const size = stage.codec === "opus" ? stage.rate / 50 : 1024;
	for (let at = 0; at < total; at += size) {
		const data = new Float32Array(size * stage.channels);
		for (let channel = 0; channel < stage.channels; channel++) {
			const level = channel === 0 ? 0.5 : 0.5 * BALANCE;
			for (let i = 0; i < size; i++)
				data[channel * size + i] = level * Math.sin((2 * Math.PI * stage.hz * (at + i)) / stage.rate);
		}
		const input = new AudioData({
			format: "f32-planar",
			sampleRate: stage.rate,
			numberOfFrames: size,
			numberOfChannels: stage.channels,
			timestamp: Math.round(from * 1000 + (at * 1_000_000) / stage.rate),
			data,
		});
		encoder.encode(input);
		input.close();
	}
	await encoder.flush();
	encoder.close();
	if (failure) throw failure;
	return packets;
}

const pause = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/**
 * Start playing, resolving once the player waits for a gesture. {@link finish} resolves with the result.
 * `latency` simulates that many ms of Bluetooth, in Safari's terms unless `stamped`.
 */
export async function start(latency: number, stamped: boolean): Promise<AudioContextState> {
	if (latency > 0) delayOutput(latency, stamped);
	const errors: string[] = [];
	window.addEventListener("error", (event) => errors.push(event.message));
	window.addEventListener("unhandledrejection", (event) => errors.push(String(event.reason)));

	// The first stage starts one margin past zero, so the encoder's lead-in has a valid timestamp.
	let next = 1000;
	const stages: { stage: Stage; packets: Packet[] }[] = [];
	const starts: number[] = [];
	for (const stage of STAGES) {
		starts.push(next);
		stages.push({ stage, packets: await encode(stage, next) });
		next += stage.ms;
	}
	const end = next;
	const decoded = watchDecoding(starts);

	const origin = new Origin.Producer();
	const name = Path.from("playout.hang");
	const route = origin.route(name);
	const { broadcast } = route;
	let revision = 0n;
	const make = (track: string, kind: "catalog" | "audio") => {
		const created = broadcast.createTrack(
			track,
			kind === "audio" ? { timescale: Time.Timescale.MICRO, maxAge: MAX_AGE } : undefined,
		);
		if (!created) throw new Error(`${track} already exists`);
		return created;
	};
	const catalog = new Snapshot.Producer<Catalog.Root>({ track: make(Catalog.TRACK, "catalog"), deltas: false });
	const describe = (stage: Stage) =>
		catalog.update(
			{
				audio: {
					renditions: {
						[stage.name]: Catalog.AudioConfigSchema.parse({
							codec: stage.codec,
							container: { kind: "legacy" },
							sampleRate: stage.rate,
							numberOfChannels: stage.channels,
							// As @moq/publish does: Safari's own description is an ESDS its decoder refuses.
							description:
								stage.codec === "opus"
									? undefined
									: Catalog.Hex.fromBytes(
											Catalog.Aac.audioSpecificConfig(stage.rate, stage.channels),
										),
						}),
					},
				},
			},
			// The catalog track has no timescale, so each revision names its own group.
			Time.Timestamp.unscaled(revision++),
		);

	const player = new Player({ origin, name, catalogFormat: "hang", delay: Duration.millis(DELAY) });
	const contexts: AudioContext[] = [];
	const states: string[] = [];
	const taps: Promise<Tap>[] = [];
	const recordings: { left: Float32Array; right: Float32Array }[] = [];
	// The context time the last audible sample was rendered at, in ms.
	let last = 0;
	const collect = (tapped: Tap) => {
		for (const { frame, chunks } of tapped.recorded()) {
			let at = frame;
			for (const chunk of chunks) {
				const left = chunk.filter((_, i) => i % 2 === 0);
				recordings.push({ left, right: chunk.filter((_, i) => i % 2 === 1) });
				const audible = left.findLastIndex((x) => Math.abs(x) > 0.01);
				if (audible >= 0) last = ((at + audible) * 1000) / contexts[0].sampleRate;
				at += left.length;
			}
		}
	};
	const attach = (root: AudioNode | undefined) => {
		if (!root) return;
		const context = root.context as AudioContext;
		contexts.push(context);
		states.push(context.state);
		context.addEventListener("statechange", () => states.push(context.state));
		taps.push(tap(root, { floor: 0.01, record: true }));
	};
	attach(player.audio.out.root.peek());
	player.audio.out.root.subscribe(attach);

	const began = performance.now();
	const publish = async () => {
		for (const { stage, packets } of stages) {
			const track = new Legacy.Producer(make(stage.name, "audio"), new Legacy.Format("audio"));
			describe(stage);
			for (const { timestamp, data } of packets) {
				// Timers are coarse, so a late wake sends every packet that came due.
				const wait = timestamp / 1000 - 1000 - (performance.now() - began);
				if (wait > 0) await pause(wait);
				track.encode(data, Duration.micros(timestamp), true);
			}
			track.finish();
		}
		catalog.finish();
	};
	const publishing = publish();

	while (contexts.length === 0) await pause(20);
	// Long enough for a browser that allowed autoplay to have started.
	await pause(500);
	const before = contexts[0].state;

	const measure = async (): Promise<Result> => {
		const readings: Reading[] = [];
		// The playhead reaches the end one delay after it is published, plus the device's own latency.
		const until = began + (end - 1000) + DELAY + 1500;
		while (performance.now() < until) {
			await pause(100);
			for (const tapped of taps) collect(await tapped);
			const context = contexts.at(-1) as AudioContext;
			const stamp = context.getOutputTimestamp();
			const [at, current] = [performance.now(), context.currentTime * 1000];
			const [heard, clock] = [player.audio.out.timestamp.peek(), player.sync.now()];
			readings.push({
				at,
				current,
				// Zero until the output has a position.
				sounding: stamp.performanceTime ? (stamp.contextTime ?? 0) * 1000 + at - stamp.performanceTime : 0,
				output: (context.outputLatency ?? 0) * 1000,
				base: (context.baseLatency ?? 0) * 1000,
				clock: clock?.asMillis(),
				lead:
					heard && clock && !player.audio.out.ended.peek() ? heard.asMillis() - clock.asMillis() : undefined,
			});
		}
		await publishing;
		let clicks = 0;
		for (const tapped of taps) {
			const running = await tapped;
			await running.finish();
			collect(running);
			clicks += running.counts()?.clicks ?? 0;
		}
		const stats = player.audio.out.stats.peek();
		const error = player.audio.out.error.peek();
		if (error) errors.push(String(error));
		const rate = contexts[0].sampleRate;
		// Where the final track's media ends, against the clock's offset from the render time around then.
		const { stage, packets } = stages[stages.length - 1];
		const ends = packets[packets.length - 1].timestamp / 1000 + (1024 * 1000) / stage.rate;
		const near = readings
			.filter((r) => r.clock !== undefined && Math.abs(r.current - last) < 2000)
			.map((r) => ({ offset: (r.clock ?? 0) - r.current, output: r.output }))
			.sort((a, b) => a.offset - b.offset);
		const middle = near[Math.floor(near.length / 2)];
		// JSON would turn a NaN into a null that grades as perfect sync.
		if (!middle) throw new Error("no clock reading near the last audible sample");
		const result: Result = {
			rate,
			before,
			contexts: contexts.length,
			states,
			heard: hear(
				concat(recordings.map((r) => r.left)),
				concat(recordings.map((r) => r.right)),
				rate,
				STAGES.map(({ hz, ms }) => ({ hz, ms })),
				// JSON has no undefined.
			).map((heard) => heard ?? null),
			decoded: decoded(rate),
			skew: last + middle.output + middle.offset - ends,
			clicks,
			skips: stats?.skips ?? 0,
			underruns: stats?.underruns ?? 0,
			readings,
			errors,
		};
		player.close();
		route.close();
		origin.close();
		return result;
	};
	measuring = measure();
	return before;
}

let measuring: Promise<Result> | undefined;

/** The run {@link start} began, once the broadcast has played out. */
export function finish(): Promise<Result> {
	if (!measuring) throw new Error("not started");
	return measuring;
}

function concat(parts: Float32Array[]): Float32Array {
	const out = new Float32Array(parts.reduce((n, part) => n + part.length, 0));
	let offset = 0;
	for (const part of parts) {
		out.set(part, offset);
		offset += part.length;
	}
	return out;
}
