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
import { Order } from "../../../../../js/publish/src/order.ts";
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
const BEFORE_GAP = 12_000;
const GAP = 48_000;

/**
 * Encode an impulse with `codec`, decode it as a viewer does, and report where its peak lands. With
 * `gap`, the impulse follows a jump in the capture clock, which the encoder carries across without
 * restarting, and the viewer decodes from the jump with a fresh decoder, as it restarts on a gap.
 * `bitrate` overrides the codec's default.
 */
export async function run(
	mime: "opus" | "aac",
	sampleRate: number,
	channelCount: number,
	gap = false,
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
	const stream = new ReadableStream<AudioFrame>({
		start: (controller) => {
			enqueue = (frame) => controller.enqueue(frame);
		},
	});
	const capture = {
		in: { source: new Signal(undefined) },
		out: {
			root: new Signal(undefined),
			format: new Signal<Format>({ sampleRate, channelCount }),
			frames: new Signal({ subscribe: () => stream }),
		},
		blocked: new Signal(false),
	};

	const encoder = new Encoder("audio", {
		broadcast: {
			audio: () => rendition,
			order: new Order(),
			in: { maxAge: new Signal(undefined), onDemand: new Signal("off") },
		} as never,
		capture: capture as never,
		enabled: true,
		config: { codec: (bitrate === undefined ? mime : { mime, bitrate }) satisfies Codec },
	});
	try {
		const catalog = await new Promise<Catalog.AudioConfig>((resolve, reject) => {
			const dispose = encoder.out.catalog.subscribe((config) => {
				if (config) resolve(config);
			});
			const disposeError = encoder.out.error.subscribe((error) => {
				if (error) reject(error);
			});
			const initial = encoder.out.catalog.peek();
			if (initial) resolve(initial);
			setTimeout(() => {
				dispose();
				disposeError();
				reject(new Error("no catalog"));
			}, 10_000);
		});

		// The impulse lands at a known capture time; the rest is silence. A gap skips the capture
		// clock ahead once the first stretch of silence is in.
		const at = (sample: number) =>
			ORIGIN.asMicros() + ((sample + (gap && sample >= BEFORE_GAP ? GAP : 0)) * 1_000_000) / sampleRate;
		const impulse = gap ? BEFORE_GAP + IMPULSE : IMPULSE;
		const impulseAt = at(impulse);
		for (let start = 0; start < impulse + LENGTH; start += QUANTUM) {
			const channels = Array.from({ length: channelCount }, () => new Float32Array(QUANTUM));
			if (impulse >= start && impulse < start + QUANTUM)
				for (const channel of channels) channel[impulse - start] = 1;
			enqueue({ timestamp: Duration.micros(at(start)), channels });
		}

		// Wait until the encoder has written well past the impulse.
		const until = impulseAt + 500_000;
		await new Promise<void>((resolve, reject) => {
			const timer = setTimeout(() => reject(new Error(`stalled at ${frames.at(-1)?.timestamp}`)), 10_000);
			wrote = () => {
				const last = frames.at(-1);
				if (last && last.timestamp >= until) {
					clearTimeout(timer);
					resolve();
				}
			};
			wrote();
		});

		// Past the gap's midpoint, so after any frame the jump moved earlier.
		const resumed = gap
			? frames.filter((frame) => frame.timestamp >= at(BEFORE_GAP) - (GAP / 2 / sampleRate) * 1_000_000)
			: frames;
		return { kind: "measured", error: await decode(catalog, resumed, impulseAt), sampleRate, catalog };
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
): Promise<number> {
	const description = catalog.description ? Catalog.Hex.toBytes(catalog.description) : undefined;
	const terminal = new Terminal();
	terminal.clear(catalog.codec === "opus" && description ? Catalog.Opus.preSkip(description) : 0, 0);

	let peak = { value: 0, at: 0, rate: 0 };
	let failure: Error | undefined;
	const decoder = new AudioDecoder({
		output: (sample) => {
			const { timestamp, frameOffset, frames: count } = terminal.span(sample);
			const pcm = new Float32Array(sample.numberOfFrames);
			sample.copyTo(pcm, { planeIndex: 0, format: "f32-planar" });
			for (let i = 0; i < count; i++) {
				const value = Math.abs(pcm[frameOffset + i]);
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
	if (peak.value < 0.1) throw new Error(`no impulse decoded: peak ${peak.value}`);
	return ((peak.at - impulseAt) * peak.rate) / 1_000_000;
}
