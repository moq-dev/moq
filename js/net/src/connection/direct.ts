import type * as Broadcast from "../broadcast.ts";
import { hooks } from "../internal.ts";
import * as Path from "../path.ts";

/**
 * A session's direct (unannounced) broadcasts, shared per path the way the announced consume
 * cache shares them: repeat calls clone one reference-counted broadcast, so its tracks share one
 * upstream subscription each. The session's end ends every one of them, clones included.
 *
 * @internal
 */
export class DirectBroadcasts {
	#live = new Map<Path.Valid, Broadcast.Consumer>();
	#ended = false;

	/**
	 * A handle to `path`'s shared direct broadcast, opening it with `open` when none is live.
	 *
	 * Throws for a path no broadcast can be published at or the wire cannot carry. Mirrors the
	 * Rust `origin::validate_direct_path`.
	 */
	consume(path: Path.Valid, open: () => Broadcast.Consumer): Broadcast.Consumer {
		const reason = Path.unpublishable(path) ?? Path.check(path);
		if (reason !== undefined) throw new Error(reason);

		const live = this.#live.get(path);
		if (live && live.closed.peek() === undefined) return live.clone();

		const consumer = open();
		hooks.stampPath(consumer, path);
		if (this.#ended) {
			hooks.endBroadcast(consumer);
			return consumer;
		}
		this.#live.set(path, consumer);
		void consumer.closed.then(() => {
			if (this.#live.get(path) === consumer) this.#live.delete(path);
		});
		return consumer;
	}

	/** End every direct broadcast for good, whichever handles still hold it. */
	end(): void {
		this.#ended = true;
		for (const consumer of this.#live.values()) hooks.endBroadcast(consumer);
		this.#live.clear();
	}
}
