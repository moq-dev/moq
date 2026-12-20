import { backend } from "./ambient.ts";
import type { Backend } from "./backend.ts";
import { guard, host, hostNow, type TestGuard } from "./host.ts";
import { type Instant, instantOf } from "./types.ts";

/**
 * The installed clock as it was when {@link Clock.current} captured it.
 *
 * It keeps reading that clock after another is installed or this one closes, so stamps taken
 * through it share one timeline however long they live. Mirrors `kio::clock::Clock`.
 */
export class Clock {
	#backend: Backend;
	#owner?: TestGuard;

	private constructor(backend: Backend, owner?: TestGuard) {
		this.#backend = backend;
		this.#owner = owner;
	}

	/** Capture the installed clock. */
	static current(): Clock {
		const current = backend();
		return new Clock(current, current === host ? guard.test : undefined);
	}

	/** Read the captured clock's monotonic instant. */
	now(): Instant {
		if (this.#backend === host) return instantOf(hostNow(this.#owner));
		return instantOf(this.#backend.now());
	}
}
