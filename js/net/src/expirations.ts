/**
 * Judges every group parked on one budget together, so a change costs its shared inputs once
 * rather than once per stalled group.
 *
 * @module
 */
import type { Dispose, Getter } from "@moq/signals";
import { watchVia } from "./util/watch.ts";

/**
 * Watches what can change a verdict while anything waits on one. Each change makes one pass over
 * the waiters, sharing what every verdict reads, and wakes only those whose group it gave up.
 *
 * @internal
 */
export class Expirations<Pass> {
	#watch: (judge: () => void) => Dispose[];
	#pass: () => Pass;
	#waiting = new Set<Stale<Pass>>();
	// What is watched while anything waits.
	#unwatch: Dispose[] = [];

	/** `watch` calls `judge` on every change until disposed, and `pass` resolves what one pass shares. */
	constructor(watch: (judge: () => void) => Dispose[], pass: () => Pass) {
		this.#watch = watch;
		this.#pass = pass;
	}

	/**
	 * Notifies once a pass finds `verdict` true. Nothing is watched, or judged, until something
	 * waits on it, which first checks `peek`, the same verdict on its own.
	 */
	stale(peek: () => boolean, verdict: (pass: Pass) => boolean): Getter<boolean> {
		return new Stale(this, peek, verdict);
	}

	/** Judge `stale` on every pass until {@link leave}. */
	join(stale: Stale<Pass>): void {
		this.#waiting.add(stale);
		if (this.#waiting.size === 1) this.#unwatch = this.#watch(() => this.#judge());
	}

	leave(stale: Stale<Pass>): void {
		if (!this.#waiting.delete(stale) || this.#waiting.size > 0) return;
		for (const dispose of this.#unwatch) dispose();
		this.#unwatch = [];
	}

	#judge(): void {
		const pass = this.#pass();
		// Judged before any waiter runs, since one may leave, join, or change another's verdict.
		const given: Stale<Pass>[] = [];
		for (const stale of this.#waiting) if (stale.verdict(pass)) given.push(stale);
		for (const stale of given) stale.notify();
	}
}

// One group's verdict. Listeners are few: its parked read and the watch its publisher holds.
class Stale<Pass> implements Getter<boolean> {
	readonly peek: () => boolean;
	readonly verdict: (pass: Pass) => boolean;
	#expirations: Expirations<Pass>;
	// Each registration under its own key, so one callback registered twice stays two.
	#listeners = new Map<object, (value: boolean) => void>();

	constructor(expirations: Expirations<Pass>, peek: () => boolean, verdict: (pass: Pass) => boolean) {
		this.#expirations = expirations;
		this.peek = peek;
		this.verdict = verdict;
	}

	notify(): void {
		// The live map, so a listener an earlier one disposed stays silent.
		for (const fn of this.#listeners.values()) fn(true);
	}

	subscribe(fn: (value: boolean) => void): Dispose {
		const token = {};
		this.#listeners.set(token, fn);
		if (this.#listeners.size === 1) this.#expirations.join(this);
		return () => {
			if (this.#listeners.delete(token) && this.#listeners.size === 0) this.#expirations.leave(this);
		};
	}

	changed(): Promise<boolean>;
	changed(fn: (value: boolean) => void): Dispose;
	changed(fn?: (value: boolean) => void): Promise<boolean> | Dispose {
		if (!fn) return new Promise((resolve) => this.changed(resolve));
		const dispose = this.subscribe((value) => {
			dispose();
			fn(value);
		});
		return dispose;
	}

	watch(fn: (value: boolean) => void): Dispose {
		return watchVia(this, fn);
	}
}
