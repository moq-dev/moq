import { Derived, type Dispose, type Getter, Signal } from "@moq/signals";
import { watchVia } from "./watch.ts";

type Listener<T> = (value: T) => void;

/** A package-private signal whose listeners hold demand for its producer. */
export class Observed<T> extends Signal<T> {
	readonly wanted = new Signal(false);
	#observers = 0;
	// Set while Signal's own watch registers its listener, which is already one per call.
	#watching = false;

	#observe(): Dispose {
		if (++this.#observers === 1) this.wanted.set(true);
		let active = true;
		return () => {
			if (!active) return;
			active = false;
			if (--this.#observers === 0) this.wanted.set(false);
		};
	}

	override subscribe(fn: Listener<T>): Dispose {
		const release = this.#observe();
		// A wrapper per call, so subscribing the same `fn` twice holds demand twice.
		const dispose = super.subscribe(this.#watching ? fn : (value) => fn(value));
		return () => {
			dispose();
			release();
		};
	}

	// Signal's own watch delivers its first call in the same flush as any change before it, but
	// only to the exact listener it registered, so `subscribe` must not wrap that one.
	override watch(fn: Listener<T>): Dispose {
		this.#watching = true;
		try {
			return super.watch(fn);
		} finally {
			this.#watching = false;
		}
	}

	override changed(): Promise<T>;
	override changed(fn: Listener<T>): Dispose;
	override changed(fn?: Listener<T>): Promise<T> | Dispose {
		if (!fn) return new Promise<T>((resolve) => this.changed(resolve));
		const release = this.#observe();
		const dispose = super.changed((value) => {
			// Schedule a reactive reader's next run before publishing unwanted, so its
			// replacement listener coalesces away the temporary gap in demand.
			try {
				fn(value);
			} finally {
				release();
			}
		});
		return () => {
			dispose();
			release();
		};
	}
}

/** A {@link Derived} of a primitive, whose listeners hear only a value unlike the last they saw. */
export class Distinct<
	const S extends readonly Getter<unknown>[],
	T extends string | number | bigint | boolean | undefined,
> extends Derived<S, T> {
	// Derived's `changed` and `watch` listen through this.
	override subscribe(fn: Listener<T>): Dispose {
		let seen = this.peek();
		return super.subscribe((value) => {
			if (value === seen) return;
			seen = value;
			fn(value);
		});
	}
}

/** Forward a changing getter without observing its value until a reader asks. */
export class Follow<T> implements Getter<T | undefined> {
	#source: Getter<Getter<T> | undefined>;

	constructor(source: Getter<Getter<T> | undefined>) {
		this.#source = source;
	}

	peek(): T | undefined {
		return this.#source.peek()?.peek();
	}

	subscribe(fn: Listener<T | undefined>): Dispose {
		let inner: Getter<T> | undefined;
		let stopInner: Dispose | undefined;
		const follow = () => {
			const next = this.#source.peek();
			if (next === inner) return;
			const previous = stopInner;
			inner = next;
			stopInner = inner?.subscribe(() => fn(this.peek()));
			previous?.();
		};
		const stopSource = this.#source.subscribe(() => {
			follow();
			fn(this.peek());
		});
		follow();
		return () => {
			stopSource();
			stopInner?.();
		};
	}

	changed(): Promise<T | undefined>;
	changed(fn: Listener<T | undefined>): Dispose;
	changed(fn?: Listener<T | undefined>): Promise<T | undefined> | Dispose {
		if (!fn) return new Promise<T | undefined>((resolve) => this.changed(resolve));
		let active = true;
		let stopInner: Dispose | undefined;
		let stopSource: Dispose | undefined;
		const dispose = () => {
			active = false;
			stopSource?.();
			stopInner?.();
		};
		const changed = () => {
			if (!active) return;
			active = false;
			try {
				fn(this.peek());
			} finally {
				dispose();
			}
		};
		stopSource = this.#source.changed(changed);
		stopInner = this.#source.peek()?.changed(changed);
		return dispose;
	}

	watch(fn: Listener<T | undefined>): Dispose {
		return watchVia(this, fn);
	}
}
