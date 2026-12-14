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

// Only the panel's fixed 720p30 samples are reusable. Publishing probes the actual rendition.
const cache = new Map<string, Promise<boolean | undefined>>();

function sample(codec: string, preference: HardwareAcceleration): Promise<boolean | undefined> {
	const key = JSON.stringify([codec, preference]);
	let result = cache.get(key);
	if (!result) {
		result = detect(codec, preference).catch(() => {
			// A busy encoder can fail to open. Let a later report try again.
			cache.delete(key);
			return false;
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

/** Probe the browser's software and hardware support for a video codec. */
export async function probe(codec: string): Promise<Codec> {
	const software = !codec.startsWith("av01") && (await sample(codec, "prefer-software")) === true;
	const hardware = hardwareReliable() ? await sample(codec, "prefer-hardware") : undefined;
	return { hardware, software };
}
