/**
 * The harness's own AudioWorklet, fanned out from the player's output: it listens and never plays.
 *
 * It sees every render quantum rather than a 250 ms sample of them, which is what lets a gap of a few
 * milliseconds between two probe samples be counted at all. The player's render worklet, in the same
 * global scope, reports what its ring left missing each quantum; see `quantum.ts`, and `clicks.ts` for
 * the discontinuities it listens for, and `peak.ts` for how near full scale it comes. Recording, it also posts the PCM
 * itself, before anything reduces it to counters.
 *
 * @module
 */
import { Detector } from "./clicks.ts";
import { Peak } from "./peak.ts";
import { classify, Ledger, RENDERED } from "./quantum.ts";
import { RECORD_CHANNELS } from "./schema.ts";
import type { TapInit, TapReport } from "./tap.ts";

/** Quanta between reports: about 170 ms at 48 kHz, inside the probe's 250 ms. */
const REPORT_EVERY = 64;

class Tap extends AudioWorkletProcessor {
	#ledger: Ledger;
	#detector = new Detector({ rate: sampleRate });
	#peak = new Peak();
	#since = 0;
	// Recorded quanta since the last report, interleaved, and the render frame the first started at.
	#record: boolean;
	#pcm: Float32Array[] = [];
	#frame: number | undefined;
	// What the player's ring left missing in the latest quantum it rendered.
	#rendered: { frame: number; missing: number } | undefined;

	constructor(options: AudioWorkletNodeOptions) {
		super();
		(globalThis as { [RENDERED]?: (frame: number, missing: number) => void })[RENDERED] = (frame, missing) => {
			this.#rendered = { frame, missing };
		};
		const init = options.processorOptions as TapInit;
		this.#ledger = new Ledger(sampleRate, init.floor);
		this.#record = init.record ?? false;
		// The run is over: close a gap still open and report at once, rather than lose it.
		this.port.onmessage = () => {
			this.#ledger.finish();
			this.#report(true);
		};
	}

	#report(finished = false): void {
		this.#since = 0;
		const counts = {
			...this.#ledger.counts,
			clicks: this.#detector.clicks,
			buzz: (this.#detector.buzz / sampleRate) * 1000,
			clipped: this.#peak.clipped,
		};
		const pcm = this.#pcm;
		this.#pcm = [];
		const report: TapReport = {
			counts,
			gaps: this.#ledger.take(),
			truePeak: this.#peak.take(),
			finished,
			pcm: this.#record && pcm.length > 0 ? { frame: this.#frame ?? 0, chunks: pcm } : undefined,
		};
		this.#frame = undefined;
		this.port.postMessage(
			report,
			pcm.map((chunk) => chunk.buffer as ArrayBuffer),
		);
	}

	process(inputs: Float32Array[][]): boolean {
		const input = inputs[0] ?? [];
		const length = input[0]?.length ?? 128;
		// A quantum the player did not render this frame played nothing at all.
		const missing = this.#rendered?.frame === currentFrame ? this.#rendered.missing : length;
		this.#ledger.add(currentFrame, length, classify(input, length, missing));
		this.#detector.push(input);
		this.#peak.push(input, length);
		if (this.#record) {
			// Always stereo, as the node mixes its input: an unconnected input has no channels, which is silence.
			const chunk = new Float32Array(length * RECORD_CHANNELS);
			for (let c = 0; c < Math.min(input.length, RECORD_CHANNELS); c++) {
				const channel = input[c];
				for (let i = 0; i < length; i++) chunk[i * RECORD_CHANNELS + c] = channel[i];
			}
			this.#frame ??= currentFrame;
			this.#pcm.push(chunk);
		}

		if (++this.#since >= REPORT_EVERY) this.#report();
		return true;
	}
}

registerProcessor("audio-quality-tap", Tap);
