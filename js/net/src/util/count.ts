import { Derived, type Dispose, type Getter, Signal } from "@moq/signals";

/** A count of what something holds, and whether it holds nothing. */
export class Count {
	readonly #count = new Signal(0);
	/** Whether nothing is held. */
	readonly zero: Getter<boolean> = new Derived([this.#count], (count) => count === 0);

	/** Count one until the returned dispose, which is idempotent. */
	hold(): Dispose {
		this.#count.update((count) => count + 1);
		let held = true;
		return () => {
			if (!held) return;
			held = false;
			this.#count.update((count) => count - 1);
		};
	}

	/** Count `task` until it settles, returning it. */
	track<T>(task: Promise<T>): Promise<T> {
		return task.finally(this.hold());
	}
}
