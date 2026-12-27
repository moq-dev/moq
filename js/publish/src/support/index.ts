/**
 * Feature detection for publishing: which codecs encode, whether capture works, and
 * whether WebTransport works.
 *
 * @module
 */

import type { Level } from "@moq/browser/ui";
import { Connection } from "@moq/net";
import { H264 } from "../video/probe.ts";
import { workerSupported } from "../video/processor.ts";
import { probe } from "./video.ts";

/** How well a feature works: natively, through a fallback, or not at all. */
export type { Level };

/** Whether a codec encodes in hardware and in software. */
export type Codec = {
	/** Whether a hardware encoder exists, or undefined when acceleration can't be detected. */
	hardware?: boolean;
	/** Whether a software encoder exists. */
	software: boolean;
};

/** Which audio codecs encode. */
export type Audio = {
	/** AAC encoding. */
	aac: Level;
	/** Opus encoding. */
	opus: Level;
};

/** Which video codecs encode. */
export type Video = {
	/** H.264 encoding. */
	h264: Codec;
	/** H.265 encoding. */
	h265: Codec;
	/** VP8 encoding. */
	vp8: Codec;
	/** VP9 encoding. */
	vp9: Codec;
	/** AV1 encoding. */
	av1: Codec;
};

/** The full publishing support report. */
export type Full = {
	/** `full` with WebTransport, `partial` when the connection falls back to WebSocket. */
	webtransport: Level;
	/** Audio capture and encoding. */
	audio: {
		/** Whether the browser can capture audio, which needs an AudioWorklet. */
		capture: boolean;
		/** Which audio codecs encode. */
		encoding: Audio;
	};
	/** Video capture and encoding. */
	video: {
		/** How well the browser captures video. */
		capture: Level;
		/** Which video codecs encode, or undefined without WebCodecs. */
		encoding: Video | undefined;
	};
};

// Pick a codec string for each codec.
// This is not strictly correct, as browsers may not support every profile or level.
const CODECS = {
	aac: "mp4a.40.2",
	opus: "opus",
	av1: "av01.0.08M.08",
	h265: "hev1.1.6.L93.B0",
	vp9: "vp09.00.10.08",
	vp8: "vp8",
};

async function audioEncoderSupported(codec: keyof typeof CODECS): Promise<boolean> {
	if (!globalThis.AudioEncoder) return false;

	const res = await AudioEncoder.isConfigSupported({
		codec: CODECS[codec],
		numberOfChannels: 2,
		sampleRate: 48000,
	});

	return res.supported === true;
}

/** Detect what this browser supports for publishing. */
export async function isSupported(): Promise<Full> {
	return {
		// Report "partial" when @moq/net forces the WebSocket fallback.
		webtransport: Connection.isWebTransportSupported() ? "full" : "partial",
		audio: {
			capture: typeof AudioWorkletNode !== "undefined",
			encoding: {
				// No fallback encodes AAC, so it is native or nothing.
				aac: (await audioEncoderSupported("aac")) ? "full" : "none",
				// The libav fallback encodes only where it installs, which is wherever AudioEncoder is missing.
				opus: (await audioEncoderSupported("opus")) ? "full" : globalThis.AudioEncoder ? "none" : "partial",
			},
		},
		video: {
			capture:
				// Chrome has MediaStreamTrackProcessor on the window; Safari and Firefox only in a
				// worker, which we hop through. Either way it's the native pipeline, so full points.
				typeof MediaStreamTrackProcessor !== "undefined" || (await workerSupported())
					? "full"
					: // The fallback drives a <video> element via requestVideoFrameCallback, which is
						// gross and stops producing frames when the window isn't composited.
						"requestVideoFrameCallback" in HTMLVideoElement.prototype
						? "partial"
						: "none",
			encoding:
				typeof VideoEncoder !== "undefined"
					? {
							h264: await probe(...H264),
							h265: await probe(CODECS.h265),
							vp8: await probe(CODECS.vp8),
							vp9: await probe(CODECS.vp9),
							av1: await probe(CODECS.av1),
						}
					: undefined,
		},
	};
}
