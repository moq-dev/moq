/**
 * An impulse encoded by `@moq/publish`'s audio encoder and decoded the way `@moq/watch` does, with no
 * relay, reporting where the decoded peak lands against the impulse's capture timestamp.
 *
 * @module
 */
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Moq from "@moq/net";
import { Signal } from "@moq/signals";
import type { AudioFrame, Format } from "../../../../../js/publish/src/audio/capture.ts";
import { type Codec, Encoder } from "../../../../../js/publish/src/audio/encoder.ts";
import type { Broadcast } from "../../../../../js/publish/src/broadcast.ts";
import { decoderDescription } from "../../../../../js/watch/src/audio/config.ts";
import { Terminal } from "../../../../../js/watch/src/audio/terminal.ts";

/** What one run measured, or why it could not. */
export type Result =
	| { kind: "unsupported" }
	| {
			kind: "measured";
			/** The decoded peak's timestamp less the impulse's capture timestamp, in samples at the rate. */
			error: number;
			sampleRate: number;
			/** The catalog the encoder published. */
			catalog: Catalog.AudioConfig;
	  };

// Capture starts well clear of zero, so stamping a frame earlier never saturates.
const ORIGIN = Duration.secs(10);
// Where the impulse sits in the capture, in samples: mid-frame for both codecs.
const IMPULSE = 9_637;
// How much audio is captured, in samples: enough past the impulse to push it out of any codec.
const LENGTH = 48_000;
// The capture worklet's quantum, so frames reach the encoder's framer as they do live.
const QUANTUM = 128;
// With a gap, how much silence plays before the capture clock jumps, and how far, in samples.
const BEFORE_GAP = 12 * 1024;
const GAP = 48_000;

/**
 * Encode an impulse with `codec`, decode it as a viewer does, and report where its peak lands. With
 * `gap`, a fresh decoder starts at the discontinuity marker. AAC must leave the tone before it.
 * `bitrate` overrides the codec's default.
 */
export async function run(
	mime: "opus" | "aac",
	sampleRate: number,
	channelCount: number,
	gap: boolean | "mute" | "disable" = false,
	bitrate?: number,
): Promise<Result> {
	const codecString = mime === "opus" ? "opus" : "mp4a.40.2";
	const support = await AudioEncoder.isConfigSupported({
		codec: codecString,
		sampleRate,
		numberOfChannels: channelCount,
		...(mime === "aac" ? { aac: { format: "aac" } } : {}),
	}).catch(() => ({ supported: false }));
	if (!support.supported) return { kind: "unsupported" };

	const frames: { timestamp: number; payload: Uint8Array; group: bigint }[] = [];
	let marker: number | undefined;
	let wrote: (() => void) | undefined;
	const track = new Moq.Track.Producer("audio", { timescale: Moq.Time.Timescale.MICRO });
	const appendGroup = track.appendGroup.bind(track);
	let groups = 0n;
	track.appendGroup = (first) => {
		const group = appendGroup(first);
		const sequence = groups++;
		const record = (frame: Moq.Group.Frame) => {
			const [timestamp, payload] = Moq.Varint.decode(frame.payload);
			if (payload.byteLength > 0)
				frames.push({ timestamp: Number(timestamp), payload: payload.slice(), group: sequence });
			else marker = frames.length;
			wrote?.();
		};
		record(first);
		const writeFrame = group.writeFrame.bind(group);
		group.writeFrame = (frame) => {
			record(frame);
			writeFrame(frame);
		};
		return group;
	};
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => track.close(),
	};

	let enqueue!: (frame: AudioFrame) => void;
	// With no read-ahead, a pull on an empty stream means capture processed the last quantum.
	let drained: (() => void) | undefined;
	const stream = new ReadableStream<AudioFrame>(
		{
			start: (controller) => {
				enqueue = (frame) => controller.enqueue(frame);
			},
			pull: () => drained?.(),
		},
		{ highWaterMark: 0 },
	);
	const capture = {
		in: { source: new Signal(undefined) },
		out: {
			root: new Signal(undefined),
			format: new Signal<Format>({ sampleRate, channelCount }),
			frames: new Signal({ subscribe: () => stream }),
		},
		blocked: new Signal(false),
	};

	const enabled = new Signal(true);
	const encoder = new Encoder("audio", {
		broadcast: {
			audio: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			maxAge: new Signal(undefined),
			onDemand: new Signal("off"),
		} satisfies Partial<Record<keyof Broadcast, unknown>> as never,
		capture: capture as never,
		enabled,
		config: { codec: (bitrate === undefined ? mime : { mime, bitrate }) satisfies Codec },
	});
	let cleanup = () => {};
	try {
		const catalog = await new Promise<Catalog.AudioConfig>((resolve, reject) => {
			// A failed codec probe only logs and counts a failure, which settles the encoder without a
			// catalog. Keep what it logged so the case reports the codec's error, not a timeout.
			const logged: string[] = [];
			const consoleError = console.error;
			console.error = (...args: unknown[]) => {
				logged.push(args.map(String).join(" "));
				consoleError(...args);
			};
			const failed = (settled: boolean | undefined) => {
				if (settled && !encoder.out.catalog.peek())
					reject(new Error(`the encoder settled without a catalog: ${logged.join("; ") || "no error"}`));
			};
			const disposers = [
				encoder.out.catalog.subscribe((config) => {
					if (config) resolve(config);
				}),
				encoder.out.error.subscribe((error) => {
					if (error) reject(error);
				}),
				encoder.settled.subscribe(failed),
			];
			const initial = encoder.out.catalog.peek();
			if (initial) resolve(initial);
			failed(encoder.settled.peek());
			const timer = setTimeout(() => reject(new Error("no catalog: the codec probe never finished")), 10_000);
			cleanup = () => {
				clearTimeout(timer);
				console.error = consoleError;
				for (const dispose of disposers) dispose();
			};
		}).finally(() => cleanup());

		// Keep the resumed capture silent until the impulse. Any earlier tone came across the gap.
		const at = (sample: number) =>
			ORIGIN.asMicros() + ((sample + (gap && sample >= BEFORE_GAP ? GAP : 0)) * 1_000_000) / sampleRate;
		const impulse = gap ? BEFORE_GAP + IMPULSE : IMPULSE;
		const impulseAt = at(impulse);
		const waitForOutput = (ready: () => boolean) =>
			new Promise<void>((resolve, reject) => {
				const timer = setTimeout(() => reject(new Error(`stalled at ${frames.at(-1)?.timestamp}`)), 10_000);
				wrote = () => {
					if (!ready()) return;
					clearTimeout(timer);
					wrote = undefined;
					resolve();
				};
				wrote();
			});
		const packet = mime === "opus" ? sampleRate / 50 : 1024;
		for (let start = 0; start < impulse + LENGTH; start += QUANTUM) {
			// Install the drain listener before yielding to WebCodecs at the pause boundary.
			if (start === BEFORE_GAP && (gap === "mute" || gap === "disable")) {
				await new Promise<void>((resolve) => {
					drained = resolve;
				});
				drained = undefined;
				for (const pause of [true, false]) {
					const changed = encoder.out.active.changed();
					if (gap === "mute") encoder.muted.set(pause);
					else enabled.set(!pause);
					await changed;
				}
			}
			// Pace synthetic capture on actual output while leaving room for AAC priming.
			if (start >= (frames.length + 6) * packet) {
				await waitForOutput(() => start < (frames.length + 6) * packet);
			}
			const channels = Array.from({ length: channelCount }, () => new Float32Array(QUANTUM));
			if (mime === "aac" && gap && start < BEFORE_GAP) {
				for (const channel of channels)
					for (let i = 0; i < QUANTUM; i++) channel[i] = 0.5 * Math.sin((2 * Math.PI * (start + i)) / 48);
			}
			if (impulse >= start && impulse < start + QUANTUM) {
				// The low-bitrate publish check needs a wider pulse to survive Opus's low-pass
				// filter in Safari. Timing checks always use a single sample.
				const offset = impulse - start;
				for (const channel of channels) channel.fill(1, offset, offset + (bitrate === undefined ? 1 : 2));
			}
			enqueue({ timestamp: Duration.micros(at(start)), channels });
		}

		// Wait until the encoder has written well past the impulse.
		const until = impulseAt + 500_000;
		await waitForOutput(() => (frames.at(-1)?.timestamp ?? 0) >= until);

		if (gap && !marker) throw new Error("missing audio before the discontinuity marker");
		const resumed = frames.slice(marker ?? 0);
		const silentUntil = gap && mime === "aac" ? at(BEFORE_GAP + 4096) : undefined;
		return { kind: "measured", error: await decode(catalog, resumed, impulseAt, silentUntil), sampleRate, catalog };
	} finally {
		encoder.close();
	}
}

// Decode the frames as `@moq/watch` does, returning where the loudest sample lands relative to
// `impulseAt`, in samples.
async function decode(
	catalog: Catalog.AudioConfig,
	frames: { timestamp: number; payload: Uint8Array; group: bigint }[],
	impulseAt: number,
	silentUntil?: number,
): Promise<number> {
	const description = catalog.description ? Catalog.Hex.toBytes(catalog.description) : undefined;
	const terminal = new Terminal();
	terminal.clear(catalog.codec === "opus" && description ? Catalog.Opus.preSkip(description) : 0, 0);

	let leaked = 0;
	let peak = { value: 0, at: 0, rate: 0 };
	let failure: Error | undefined;
	const decoder = new AudioDecoder({
		output: (sample) => {
			const { timestamp, frameOffset, frames: count } = terminal.span(sample);
			const pcm = new Float32Array(sample.numberOfFrames);
			sample.copyTo(pcm, { planeIndex: 0, format: "f32-planar" });
			for (let i = 0; i < count; i++) {
				const value = Math.abs(pcm[frameOffset + i]);
				if (silentUntil !== undefined && timestamp + (i * 1_000_000) / sample.sampleRate < silentUntil)
					leaked = Math.max(leaked, value);
				if (value > peak.value) {
					peak = { value, at: timestamp + (i * 1_000_000) / sample.sampleRate, rate: sample.sampleRate };
				}
			}
			sample.close();
		},
		error: (error) => {
			failure = error;
		},
	});
	decoder.configure({
		codec: catalog.codec,
		sampleRate: catalog.sampleRate,
		numberOfChannels: catalog.numberOfChannels,
		description: decoderDescription(catalog.codec, description),
	});
	const skipped = { isSkipped: () => true };
	for (const frame of frames) {
		terminal.update(
			{ kind: "frame", group: frame.group, frame: { timestamp: Duration.micros(frame.timestamp) } },
			skipped,
		);
		decoder.decode(new EncodedAudioChunk({ type: "key", timestamp: frame.timestamp, data: frame.payload }));
	}
	await decoder.flush();
	decoder.close();
	if (failure) throw failure;
	if (leaked !== 0) throw new Error(`pre-gap AAC tone after the marker: peak ${leaked}`);
	if (peak.value < 0.1) throw new Error(`no impulse decoded: peak ${peak.value}`);
	return ((peak.at - impulseAt) * peak.rate) / 1_000_000;
}
