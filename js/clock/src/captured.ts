import { backend } from "./ambient.ts";
import type { Backend } from "./backend.ts";
import { type Instant, instantOf } from "./types.ts";

/**
 * The installed clock as it was when {@link Clock.current} captured it.
 *
 * It keeps reading that clock after another is installed or this one closes, so stamps taken
 * through it share one timeline however long they live. Mirrors `kio::clock::Clock`.
 */
export class Clock {
	#backend: Backend;

	private constructor(backend: Backend) {
		this.#backend = backend;
	}

	/** Capture the installed clock. */
	static current(): Clock {
		return new Clock(backend());
	}

	/** Read the captured clock's monotonic instant. */
	now(): Instant {
		return instantOf(this.#backend.now());
	}
}
