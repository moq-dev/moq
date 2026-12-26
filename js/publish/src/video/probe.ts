import type { Effect } from "@moq/signals";
import { codecKey, probeScale, type Scale } from "./quantizer.ts";

/** H.264 profiles in publisher preference order, from High through Main to Baseline. */
export const H264 = ["avc1.640028", "avc1.4D401F", "avc1.42E01E"] as const;

/** A configuration validated against actual encoder output. */
export type Probe = {
	// The config the browser accepted and encoded a probe frame with. Its bitrate is the ceiling,
	// before any bandwidth grant.
	config: VideoEncoderConfig & { framerate: number; bitrate: number };
	// The codec string the encoder reported for it, as the catalog advertises it: `avc3`/`hev1` for
	// Annex B.
	reported: string;
	// How the encoder reads a per-frame quantizer, when the config runs in quantizer mode.
	scale?: Scale;
	// Whether a new constant bitrate applies without costing a keyframe. Firefox emits one for each.
	retunes: boolean;
};

/** Request realtime output with parameter sets in band for AVC and HEVC. */
export function probeConfig(config: Probe["config"]): Probe["config"] {
	return {
		...config,
		bitrateMode: "constant",
		latencyMode: "realtime",
		avc: config.codec.startsWith("avc1") ? { format: "annexb" } : undefined,
		// @ts-expect-error TypeScript's DOM lib lacks the HEVC codec registration's `hevc` config.
		hevc: config.codec.startsWith("hev1") ? { format: "annexb" } : undefined,
	};
}

// How many frames the probe encodes. Three are enough for a B-frame to come out of order; one more
// is headroom.
const PROBE_FRAMES = 4;

// How many frames the probe feeds a lookahead suspect that has emitted nothing yet, half a second at
// 30 fps: the most delay a realtime encoder may add.
const LOOKAHEAD_FRAMES = 15;

// Encode a few frames with a throwaway encoder and return the codec string it reports, like
// moq-video's `Config::probe`. The encoder picks the profile and level it actually writes, so reading
// them back lets the rendition be advertised before a subscriber starts the real encoder, without a
// claim the first keyframe would contradict. It closes before the config resolves, so it never
// overlaps the first real encoder; only a re-probe while serving briefly holds two sessions.
//
// Refuses an encoder whose output the track can't carry, so the caller moves on to the next codec:
// - Output that reorders. The catalog declares none, but Firefox's software H.264 still emits
//   B-frames for High and Main under realtime latency.
// - Firefox's software H.264 when it holds every frame until `flush()` despite realtime latency.
//   Baseline holds 42, leaving audio seconds ahead of video. Only that encoder is fed until it
//   emits, each frame waiting for it to take the last (its `dequeue`): any other, hardware ones
//   included, may take a frame well before emitting it, so emitting nothing yet proves nothing.
// - H.264 or HEVC that isn't Annex B. Safari 26 accepts `hevc: { format: "annexb" }` but emits
//   length-prefixed NAL units with an hvcC description, which no subscriber can decode. A
//   description means length-prefixed output (per the AVC and HEVC WebCodecs registrations), which
//   also catches a four-byte length that happens to read as a start code, such as `00 00 01 2c`.
// - Output smaller than configured, from an encoder that crops to its own alignment.
export async function probeEncoder(
	config: Probe["config"],
	effect: Effect,
): Promise<Probe | { refused: string } | undefined> {
	// Constant quality under the cap where the encoder honors a per-frame quantizer.
	const quantizer = await probeQuantizer(config, effect);
	if (!quantizer || effect.abort.aborted) return;
	const { scale } = quantizer;
	if (scale) config = { ...config, bitrateMode: "quantizer" };

	let reported: string | undefined;
	let cropped: string | undefined;
	let reordered = false;
	let last: number | undefined;
	let first: Uint8Array | undefined;
	let described = false;
	let retunes = false;
	let retuned: number | undefined;
	// Wakes a probe waiting for the encoder to take a frame, emit, or fail.
	let wake: (() => void) | undefined;
	const encoder = new VideoEncoder({
		output: (chunk, metadata) => {
			wake?.();
			const decoder = metadata?.decoderConfig;
			reported ??= decoder?.codec;
			const { codedWidth = config.width, codedHeight = config.height } = decoder ?? {};
			if (codedWidth < config.width || codedHeight < config.height) cropped = `${codedWidth}x${codedHeight}`;
			if (last !== undefined && chunk.timestamp <= last) reordered = true;
			last = chunk.timestamp;
			if (decoder?.description) described = true;
			if (chunk.timestamp === retuned) retunes = chunk.type === "delta";
			if (!first) {
				first = new Uint8Array(chunk.byteLength);
				chunk.copyTo(first);
			}
		},
		// flush() rejects with the same error.
		error: () => wake?.(),
	});
	encoder.ondequeue = () => wake?.();

	// A superseded probe must release its codec even if the browser never settles flush().
	const close = () => {
		if (encoder.state !== "closed") encoder.close();
	};
	effect.cleanup(close);

	try {
		encoder.configure(config);

		// Mid-gray, since the pictures only have to make the encoder emit its config and pick an order.
		const { width, height } = config;
		const data = new Uint8Array((width * height * 3) / 2).fill(0x80);
		const suspect = looksAhead(config);
		const most = suspect ? LOOKAHEAD_FRAMES : PROBE_FRAMES;
		const encode = (index: number) => {
			const timestamp = Math.round((index * 1_000_000) / config.framerate);
			const frame = new VideoFrame(data, { format: "I420", codedWidth: width, codedHeight: height, timestamp });
			try {
				encoder.encode(frame, { keyFrame: index === 0 });
			} finally {
				frame.close();
			}
			return timestamp;
		};
		let count = 0;
		for (; count < most && (count < PROBE_FRAMES || !first); count++) {
			encode(count);

			while (suspect && encoder.state === "configured" && encoder.encodeQueueSize > 0) {
				await effect.race([new Promise<void>((resolve) => (wake = resolve))]);
				if (effect.abort.aborted) return;
			}
		}
		// A failed encoder falls through so flush() rejects with its error.
		if (suspect && !first && encoder.state === "configured") {
			return { refused: "its encoder buffers frames despite realtime latency" };
		}

		// Only once every other test has its frames, since a new bitrate may flush what an encoder held back.
		if (!scale && encoder.state === "configured") {
			encoder.configure({ ...config, bitrate: Math.ceil(config.bitrate / 2) });
			retuned = encode(count);
		}

		await effect.race([encoder.flush()]);
		if (effect.abort.aborted) return;
	} finally {
		close();
	}

	if (!reported) throw new Error(`${config.codec} encoder reported no codec string`);
	if (cropped) return { refused: `its encoder crops ${config.width}x${config.height} to ${cropped}` };
	if (reordered) return { refused: "its encoder reorders frames despite realtime latency" };
	if (requestsAnnexB(config.codec) && (described || !(first && startsWithStartCode(first)))) {
		return { refused: "its encoder ignored the requested Annex B format" };
	}
	return { config, scale, retunes, reported: requestsAnnexB(config.codec) ? inBand(reported) : reported };
}

// The codec string for Annex B output, which carries its parameter sets in band: `avc3`/`hev1`
// rather than the `avc1`/`hvc1` an encoder reports, which would say they live in a description the
// catalog doesn't carry. Only the catalog changes: Safari refuses `avc3` as an encoder string, and the
// watcher opens an `avc3` rendition as `avc1` where it must.
function inBand(codec: string): string {
	if (codec.startsWith("avc1.")) return `avc3.${codec.slice(5)}`;
	if (codec.startsWith("hvc1.")) return `hev1.${codec.slice(5)}`;
	return codec;
}

// How `config`'s encoder reads a per-frame quantizer, when its codec has one and the encoder both
// accepts quantizer mode and honors the value; a browser may accept the mode and ignore it.
// Undefined when superseded.
async function probeQuantizer(config: VideoEncoderConfig, effect: Effect): Promise<{ scale?: Scale } | undefined> {
	const codec = codecKey(config.codec);
	if (!codec) return {};
	// Safari 26 doesn't know the mode, and throws rather than reporting it unsupported.
	const supported = VideoEncoder.isConfigSupported({ ...config, bitrateMode: "quantizer" }).catch(() => ({
		supported: false,
	}));
	const support = await effect.race([supported]);
	if (!support || effect.abort.aborted) return;
	if (!support.supported) return {};
	return probeScale(config, codec, effect);
}

// Whether `config` runs Firefox's software H.264, which may hold dozens of frames before its first
// output. Read per call, like `hardwareReliable`. Without a `dequeue` event the probe can't wait for
// the encoder to take a frame, so it keeps the plain probe.
function looksAhead(config: VideoEncoderConfig): boolean {
	return (
		"ondequeue" in VideoEncoder.prototype &&
		config.codec.startsWith("avc1") &&
		config.hardwareAcceleration === "prefer-software" &&
		/firefox\//i.test(navigator.userAgent)
	);
}

// The codecs the probe configures for Annex B output.
function requestsAnnexB(codec: string): boolean {
	return codec.startsWith("avc1") || codec.startsWith("hev1");
}

// Whether `data` opens with an Annex B start code: 00 00 01, with an optional leading zero byte.
function startsWithStartCode(data: Uint8Array): boolean {
	if (data[0] !== 0 || data[1] !== 0) return false;
	return data[2] === 1 || (data[2] === 0 && data[3] === 1);
}
