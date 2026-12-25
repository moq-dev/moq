import * as Browser from "@moq/browser";
import { Effect } from "@moq/signals";
import { probeConfig, probeEncoder } from "../video/probe.ts";
import type { Codec } from "./index.ts";

/** Whether the browser reliably distinguishes hardware from software encoding. */
export function hardwareReliable(): boolean {
	// Firefox before 143 reports software codecs as hardware-capable (Mozilla bug 1967793).
	const firefoxVersion = navigator.userAgent.match(/Firefox\/(\d+)/i)?.[1];
	return !Browser.Hacks.isSafari && (firefoxVersion === undefined || Number(firefoxVersion) >= 143);
}

/**
 * The multiple each encoded side is rounded down to: even for 4:2:0 chroma, or 16 on Android Chromium.
 * Its hardware encoders may crop any other size to a multiple of 16 while still reporting it supported.
 */
export function pixelAlignment(): number {
	const { userAgent, maxTouchPoints } = navigator;
	// Android's desktop site mode, the default on large tablets, claims desktop Linux but keeps its touchscreen.
	const android = /android/i.test(userAgent) || (/x11; linux/i.test(userAgent) && maxTouchPoints > 0);
	return android && /chrome\//i.test(userAgent) ? 16 : 2;
}

// Only the panel's fixed 720p30 samples are reusable. Publishing probes the actual rendition.
const cache = new Map<string, Promise<boolean | undefined>>();

function sample(codec: string, preference: HardwareAcceleration): Promise<boolean | undefined> {
	const key = JSON.stringify([codec, preference]);
	let result = cache.get(key);
	if (!result) {
		result = detect(codec, preference).catch(() => {
			// A busy encoder can fail to open. Let a later report try again.
			cache.delete(key);
			return undefined;
		});
		cache.set(key, result);
	}
	return result;
}

async function detect(codec: string, hardwareAcceleration: HardwareAcceleration): Promise<boolean | undefined> {
	const config = probeConfig({
		codec,
		width: 1280,
		height: 720,
		framerate: 30,
		bitrate: 4_000_000,
		hardwareAcceleration,
	});
	const support = await VideoEncoder.isConfigSupported(config);
	// Some browsers accept software codecs under "prefer-hardware".
	if (hardwareAcceleration === "prefer-hardware" && support.config?.hardwareAcceleration !== hardwareAcceleration)
		return;
	if (!support.supported) return false;

	const effect = new Effect();
	try {
		const result = await probeEncoder(config, effect);
		return !!result && "reported" in result;
	} finally {
		effect.close();
	}
}

// Each profile is probed, since one can fail where another works: Firefox's software H.264 reorders
// High and Main frames and buffers Baseline's, so it reports none usable for realtime.
async function supported(codecs: string[], preference: HardwareAcceleration): Promise<boolean | undefined> {
	let unknown = false;
	for (const codec of codecs) {
		if (preference === "prefer-software" && codec.startsWith("av01")) continue;
		const result = await sample(codec, preference);
		if (result) return true;
		if (result === undefined) unknown = true;
	}
	return unknown ? undefined : false;
}

/** Probe each acceleration preference until a usable profile is found. */
export async function probe(...codecs: string[]): Promise<Codec> {
	const software = (await supported(codecs, "prefer-software")) === true;
	const hardware = hardwareReliable() ? await supported(codecs, "prefer-hardware") : undefined;
	return { hardware, software };
}
