import { MAX_RUNS } from "./ledger.ts";
import { Sorted } from "./util/sorted.ts";

/**
 * The most runs one session's proven tails hold together, past the first of each: a few times what
 * one tail keeps before it forgets, so a lone subscription never reaches it. Matches the Rust
 * `MAX_PROVEN_RUNS`.
 */
export const MAX_PROVEN_RUNS = 4 * MAX_RUNS;

/**
 * Caps the runs of one session's proven tails.
 *
 * A proven tail never folds a gap, so its runs grow with whatever the peer leaves open. Past the
 * cap the session's costliest subscription is cut, for a fresh one to resume. Sessions share
 * nothing.
 *
 * @internal
 */
export class Proofs {
	#max: number;
	#runs = 0;
	#opened = 0;
	// Only those holding runs, so an in-order feed never enters it.
	#ranked = new Sorted<Share, Share>(
		(share) => share,
		(a, b) => a.runs - b.runs || a.id - b.id,
	);

	constructor(max = MAX_PROVEN_RUNS) {
		this.#max = max;
	}

	/** The runs held by every subscription not cut. */
	get runs(): number {
		return this.#runs;
	}

	/**
	 * Count a subscription, along with the recoveries that fill its copy. `cut` is called at most
	 * once, in a later microtask, when it is the one to end.
	 */
	open(cut: () => void): Share {
		const share: Share = {
			id: this.#opened++,
			runs: 0,
			count: () => {
				let held = 0;
				return (runs) => {
					if (runs === held) return;
					const change = runs - held;
					held = runs;
					// Cut, it counts nothing while it winds down.
					if (live) this.#add(share, change);
				};
			},
			cut: () => {
				live = false;
				// Later, since a count changes while its tail is being written.
				queueMicrotask(cut);
			},
		};
		let live = true;
		return share;
	}

	#add(share: Share, change: number): void {
		if (share.runs > 0) this.#ranked.delete(share);
		share.runs += change;
		if (share.runs > 0) this.#ranked.insert(share);
		this.#runs += change;
		while (this.#runs > this.#max) {
			const costliest = this.#ranked.last();
			if (!costliest) return;
			this.#ranked.delete(costliest);
			this.#runs -= costliest.runs;
			costliest.runs = 0;
			costliest.cut();
		}
	}
}

/**
 * One subscription's share of its session's {@link Proofs}, shared by every tail feeding its copy.
 *
 * @internal
 */
export interface Share {
	readonly id: number;
	/** The runs its tails hold, none once cut. */
	runs: number;
	/** Count another tail: the call sets how many runs it holds from then on. */
	count(): (runs: number) => void;
	/** Cut the subscription. Called by the {@link Proofs} alone. */
	cut(): void;
}
