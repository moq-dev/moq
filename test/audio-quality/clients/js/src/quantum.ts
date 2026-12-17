/**
 * What one render quantum at the player's output says about the ring behind it.
 *
 * The player reports, per quantum, how many samples its ring owed and did not supply: none while it
 * is held or in a declared silence. That count, not the PCM, says whether media went missing, since
 * fades, comfort noise and any concealment rewrite the samples around a shortfall. The PCM gives only
 * the power a listener heard.
 *
 * Free of worklet globals so the classification is unit tested rather than trusted.
 *
 * @module
 */
import type { Gap } from "./schema.ts";

/**
 * The key a render worklet sharing the tap's AudioWorkletGlobalScope reports each quantum under:
 * `(frame, missing)`, before any node downstream of it renders that quantum. `@moq/watch`'s
 * `render-worklet.ts` calls it.
 */
export const RENDERED = Symbol.for("@moq/watch/rendered");

/** How the ring filled one quantum. */
export type Fill = "full" | "short" | "silent";

/** One quantum, classified. */
export type Quantum = {
	fill: Fill;
	/** Samples per channel the ring owed and did not supply. */
	missing: number;
	/** Mean square over every sample of every channel. */
	power: number;
};

/** Classify one quantum of planar audio of `length` samples, `missing` of which the ring did not supply. */
export function classify(channels: Float32Array[], length: number, missing: number): Quantum {
	let sum = 0;
	for (const channel of channels) for (const value of channel) sum += value * value;
	const power = channels.length > 0 ? sum / (length * channels.length) : 0;
	const fill = missing <= 0 ? "full" : missing >= length ? "silent" : "short";
	return { fill, missing: Math.max(0, Math.min(missing, length)), power };
}

/** Cumulative counts since the first audible quantum. */
export type Counts = {
	/** Quanta rendered. */
	quanta: number;
	/** Quanta under the silence floor, whatever the reason. */
	quiet: number;
};

/**
 * Folds quanta into {@link Counts}, and closes a {@link Gap} each time the ring fills a quantum again.
 *
 * Nothing before the first non-silent quantum counts: the ring is filling for the first time, which
 * is the tune-in, not a gap.
 */
export class Ledger {
	readonly counts: Counts = { quanta: 0, quiet: 0 };
	readonly #rate: number;
	readonly #floor: number;
	#started = false;
	#open: { frame: number; missing: number; quanta: number; short: number } | undefined;
	#closed: Gap[] = [];

	/** `rate` is the context's sample rate; `floor` is the silence floor as an RMS level. */
	constructor(rate: number, floor: number) {
		this.#rate = rate;
		this.#floor = floor;
	}

	/** Account for one quantum of `length` samples that started at `frame` on the render clock. */
	add(frame: number, length: number, quantum: Quantum): void {
		if (!this.#started) {
			if (quantum.fill === "silent") return;
			this.#started = true;
		}

		this.counts.quanta++;
		if (Math.sqrt(quantum.power) < this.#floor) this.counts.quiet++;
		if (quantum.fill === "full") {
			this.#close();
			return;
		}

		// A short quantum inside an open gap is a ring that got a little and ran out again: still one
		// gap, since only a full quantum ends it.
		this.#open ??= { frame: frame + length - quantum.missing, missing: 0, quanta: 0, short: 0 };
		const open = this.#open;
		open.missing += quantum.missing;
		open.quanta++;
		if (quantum.fill === "short") open.short++;
	}

	/** Gaps closed since the last call. A gap still open is reported once a full quantum ends it. */
	take(): Gap[] {
		return this.#closed.splice(0, this.#closed.length);
	}

	/** Close a gap still open, for the next {@link take}: the measurement ended inside it. */
	finish(): void {
		this.#close();
	}

	#close(): void {
		if (!this.#open) return;
		const ms = (samples: number) => (samples / this.#rate) * 1000;
		const { frame, missing, quanta, short } = this.#open;
		this.#closed.push({ at: ms(frame), ms: ms(missing), quanta, short });
		this.#open = undefined;
	}
}
