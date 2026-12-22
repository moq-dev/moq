import { MAX_RUNS } from "./ledger.ts";
import { Sorted } from "./util/sorted.ts";

/**
 * The most runs one session's proven copies hold together, past the first of each ledger: a few
 * times what one copy's ledgers keep before they forget, so a lone subscription never reaches it.
 */
export const MAX_PROVEN_RUNS = 4 * MAX_RUNS;

/**
 * What one lite-07 session's copies keep to prove which groups they are owed.
 *
 * A proven ledger never folds a gap, so its runs grow with whatever the peer leaves open. Past
 * the cap the costliest subscription ends, which a fresh one resumes. The Rust side bills its cache
 * pool instead; no pool is billed here.
 *
 * @internal
 */
export class Proofs {
	#max: number;
	#runs = 0;
	#opened = 0;
	// Only those holding runs, so an in-order feed never enters it.
	#ranked = new Sorted<Proof, Proof>(
		(proof) => proof,
		(a, b) => a.runs - b.runs || a.id - b.id,
	);

	constructor(max = MAX_PROVEN_RUNS) {
		this.#max = max;
	}

	/** The runs held by every subscription not ended. */
	get runs(): number {
		return this.#runs;
	}

	/** Count a subscription's proof. `end` is called once, in a later microtask, if it is the one to end. */
	open(end: () => void): Proof {
		return new Proof(this.#opened++, (proof, runs) => this.#set(proof, runs), end);
	}

	#set(proof: Proof, runs: number): void {
		if (proof.runs > 0) this.#ranked.delete(proof);
		this.#runs += runs - proof.runs;
		proof.runs = runs;
		if (runs > 0) this.#ranked.insert(proof);
		while (this.#runs > this.#max) this.#ranked.last()?.end();
	}
}

/**
 * One subscription's share of its session's {@link Proofs}.
 *
 * @internal
 */
export class Proof {
	/** The runs its ledgers hold past their first. Changed only by {@link Proofs}, which ranks by it. */
	runs = 0;
	readonly id: number;
	#set: (proof: Proof, runs: number) => void;
	#end: () => void;
	#closed = false;

	constructor(id: number, set: (proof: Proof, runs: number) => void, end: () => void) {
		this.id = id;
		this.#set = set;
		this.#end = end;
	}

	/** Count one more ledger. Call the result with its size after each change. */
	ledger(): (size: number) => void {
		// The first run is the feed's own, so one in order counts nothing.
		let held = 0;
		return (size) => {
			const runs = Math.max(size - 1, 0);
			if (this.#closed || runs === held) return;
			const total = this.runs + runs - held;
			held = runs;
			this.#set(this, total);
		};
	}

	/** End the subscription, counting it no longer. Deferred, as a ledger is mid-change. */
	end(): void {
		if (this.#closed) return;
		this.close();
		queueMicrotask(this.#end);
	}

	/** Stop counting it. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		if (this.runs > 0) this.#set(this, 0);
	}
}
