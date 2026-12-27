/**
 * Feature detection for playback: which codecs decode, and whether WebTransport works.
 *
 * @module
 */

import { Hacks } from "@moq/browser";
import type { Level } from "@moq/browser/ui";
import { Connection } from "@moq/net";

/** How well a feature works: natively, through a fallback, or not at all. */
export type { Level };

/** Whether a codec decodes in hardware and in software. */
export type Codec = {
	/** Whether a hardware decoder exists, or undefined when acceleration can't be detected. */
	hardware?: boolean;
	/** Whether a software decoder exists. */
	software: boolean;
};

/** Which audio codecs decode. */
export type Audio = {
	/** AAC decoding. */
	aac: Level;
	/** Opus decoding. */
	opus: Level;
};

/** Which video codecs decode. */
export type Video = {
	/** H.264 decoding. */
	h264: Codec;
	/** H.265 decoding. */
	h265: Codec;
	/** VP8 decoding. */
	vp8: Codec;
	/** VP9 decoding. */
	vp9: Codec;
	/** AV1 decoding. */
	av1: Codec;
};

/** The full playback support report. */
export type Full = {
	/** `full` with WebTransport, `partial` when the connection falls back to WebSocket. */
	webtransport: Level;
	/** Audio decoding and rendering. */
	audio: {
		/** Which audio codecs decode. */
		decoding: Audio;
		/** Whether the browser can play audio, which needs an AudioWorklet. */
		render: boolean;
	};
	/** Video decoding and rendering. */
	video: {
		/** Which video codecs decode, or undefined without WebCodecs. */
		decoding: Video | undefined;
		/** Whether the browser can draw video to a canvas. */
		render: boolean;
	};
};

// Pick a codec string for each codec.
// This is not strictly correct, as browsers may not support every profile or level.
const CODECS = {
	aac: "mp4a.40.2",
	opus: "opus",
	av1: "av01.0.08M.08",
	h264: "avc1.640028",
	h265: "hev1.1.6.L93.B0",
	vp9: "vp09.00.10.08",
	vp8: "vp8",
};

async function audioDecoderSupported(codec: keyof typeof CODECS): Promise<boolean> {
	if (!globalThis.AudioDecoder) return false;

	const res = await AudioDecoder.isConfigSupported({
		codec: CODECS[codec],
		numberOfChannels: 2,
		sampleRate: 48000,
	});

	return res.supported === true;
}

async function videoDecoderSupported(codec: keyof typeof CODECS): Promise<Codec> {
	const software = await VideoDecoder.isConfigSupported({
		codec: CODECS[codec],
		hardwareAcceleration: "prefer-software",
	});

	const hardware = await VideoDecoder.isConfigSupported({
		codec: CODECS[codec],
		hardwareAcceleration: "prefer-hardware",
	});

	// We can't reliably detect hardware encoding on Firefox: https://github.com/w3c/webcodecs/issues/896
	const firefox = navigator.userAgent.match(/Firefox\/(\d+)/i)?.[1];
	const unknown =
		Hacks.isSafari ||
		(firefox !== undefined && Number(firefox) < 143) ||
		hardware.config?.hardwareAcceleration !== "prefer-hardware";

	return {
		hardware: unknown ? undefined : hardware.supported === true,
		software: software.supported === true,
	};
}

/** Detect what this browser supports for playback. */
export async function isSupported(): Promise<Full> {
	return {
		// Report "partial" when @moq/net forces the WebSocket fallback.
		webtransport: Connection.isWebTransportSupported() ? "full" : "partial",
		audio: {
			decoding: {
				// The libav fallback decodes only where it installs, which is wherever AudioDecoder is missing.
				aac: (await audioDecoderSupported("aac")) ? "full" : globalThis.AudioDecoder ? "none" : "partial",
				opus: (await audioDecoderSupported("opus")) ? "full" : globalThis.AudioDecoder ? "none" : "partial",
			},
			render: typeof AudioContext !== "undefined" && typeof AudioWorkletNode !== "undefined",
		},
		video: {
			decoding:
				typeof VideoDecoder !== "undefined"
					? {
							h264: await videoDecoderSupported("h264"),
							h265: await videoDecoderSupported("h265"),
							vp8: await videoDecoderSupported("vp8"),
							vp9: await videoDecoderSupported("vp9"),
							av1: await videoDecoderSupported("av1"),
						}
					: undefined,
			render:
				typeof HTMLCanvasElement !== "undefined" && document.createElement("canvas").getContext("2d") !== null,
		},
	};
}
