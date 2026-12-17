/**
 * The page under measurement: the demo's player and nothing else.
 *
 * The element and its registration imports are the ones `demo/web` uses, so a regression in the
 * element's attribute handling or the worklet reaches these numbers the way it reaches a viewer.
 * Everything comes from the query string, so one build serves every row:
 *
 *     ?url=http://127.0.0.1:4499&broadcast=tone-opus.hang&delay=auto
 *
 * `&bluetooth=<ms>` simulates a Bluetooth sink's output latency while unmuted, below.
 *
 * The driver drains the probe through `globalThis.audioQuality`.
 *
 * @module
 */
import "@moq/watch/element";
import type MoqWatch from "@moq/watch/element";
import { type Probe, probe } from "./probe.ts";

const params = new URLSearchParams(location.search);
const required = (name: string): string => {
	const value = params.get(name);
	if (!value) throw new Error(`missing ?${name}`);
	return value;
};

// A Bluetooth sink: Chromium headless has no such device, so the context reports one. Unmuted, the
// output sounds `bluetooth` ms later than the context says, as an A2DP sink waking on unmute does; the
// output timestamp moves back by the same amount, so the position and the latency agree. Muted, it
// reports what the device does. Patched before the player creates its context.
const bluetooth = Number(params.get("bluetooth") ?? 0);
let wake = bluetooth;
if (bluetooth > 0) {
	const latency = Object.getOwnPropertyDescriptor(AudioContext.prototype, "outputLatency");
	Object.defineProperty(AudioContext.prototype, "outputLatency", {
		configurable: true,
		get(this: AudioContext) {
			return (latency?.get?.call(this) ?? 0) + wake / 1000;
		},
	});
	const stamp = AudioContext.prototype.getOutputTimestamp;
	AudioContext.prototype.getOutputTimestamp = function (this: AudioContext) {
		const position = stamp.call(this);
		if (position.contextTime === undefined) return position;
		return { ...position, contextTime: Math.max(0, position.contextTime - wake / 1000) };
	};
}

const watch = document.createElement("moq-watch") as MoqWatch;
watch.setAttribute("url", required("url"));
watch.setAttribute("name", required("broadcast"));
// "auto" adapts, and is what every profile but the control runs. A fixed delay carries its unit:
// the element rejects `delay="250"`.
watch.setAttribute("delay", params.get("delay") ?? "auto");
watch.appendChild(document.createElement("canvas"));
// The player picks a rendition no larger than it is shown, so a player shown at the top rung's size
// leaves bandwidth alone to choose the rung. The tone rows have no picture to show.
watch.style.display = "block";
watch.style.width = "640px";
watch.style.height = "480px";
document.body.appendChild(watch);

// Audio is the measurement: muted, nothing would reach the ring. Volume first, because un-muting
// restores the stashed volume.
watch.volume = 1;
watch.muted = false;
watch.paused = false;

declare global {
	var audioQuality: Probe;
}
globalThis.audioQuality = probe(watch, params.get("capture") === "true", params.get("record") === "true");
if (bluetooth > 0) {
	const mute = globalThis.audioQuality.mute;
	globalThis.audioQuality.mute = (muted) => {
		wake = muted ? 0 : bluetooth;
		mute(muted);
	};
}
