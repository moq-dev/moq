import type { Wall } from "@moq/clock";
import type { Grant } from "./auth.ts";
import { Prefix, Prefixes } from "./prefix.ts";

const NONE = new Prefixes();

/**
 * How many grants hold each prefix and each expiry, so replacing one grant costs work in its
 * own prefixes rather than in every grant's: a peer re-granting one small token while others
 * hold large grants re-reads only the small one. Mirrors `rs/moq-net/src/auth/tally.rs`.
 *
 * @internal
 */
export class Tally {
	#publish = new Counts();
	#subscribe = new Counts();
	// By Unix milliseconds. Holds one entry per distinct expiry, at most one per token.
	#expires = new Map<number, { at: Wall; count: number }>();
	// The earliest of #expires, found again only when it is the one that goes: that moves the
	// union, which then costs work in every grant anyway.
	#earliest?: Wall;

	/**
	 * Count `after` in place of `before`, either absent. Returns whether the union may have
	 * changed: some prefix came or went with nothing above it still counted, or the earliest
	 * expiry moved.
	 */
	replace(before: Grant | undefined, after: Grant | undefined): boolean {
		const publish = this.#publish.replace(before?.publish ?? NONE, after?.publish ?? NONE);
		const subscribe = this.#subscribe.replace(before?.subscribe ?? NONE, after?.subscribe ?? NONE);
		const earliest = this.#earliest;
		if (after?.expires !== undefined) this.#count(after.expires);
		if (before?.expires !== undefined) this.#uncount(before.expires);
		const next = this.#earliest;
		const expires = earliest === undefined || next === undefined ? earliest !== next : !earliest.eq(next);
		return publish || subscribe || expires;
	}

	/** The paths any counted grant allows, lapsing at the earliest expiry. */
	union(): Grant {
		return { publish: this.#publish.prefixes(), subscribe: this.#subscribe.prefixes(), expires: this.#earliest };
	}

	// Count one more grant expiring at `at`.
	#count(at: Wall) {
		const key = at.asUnixMillis();
		const held = this.#expires.get(key);
		if (held) held.count += 1;
		else this.#expires.set(key, { at, count: 1 });
		if (this.#earliest === undefined || at.lt(this.#earliest)) this.#earliest = at;
	}

	// Count one grant expiring at `at` less.
	#uncount(at: Wall) {
		const key = at.asUnixMillis();
		const held = this.#expires.get(key);
		if (!held || --held.count > 0) return;
		this.#expires.delete(key);
		if (this.#earliest?.asUnixMillis() !== key) return;
		this.#earliest = undefined;
		for (const { at: other } of this.#expires.values()) {
			if (this.#earliest === undefined || other.lt(this.#earliest)) this.#earliest = other;
		}
	}
}

/** How many grants hold each prefix, by its canonical text. */
class Counts {
	#counts = new Map<string, { prefix: Prefix; count: number }>();

	/**
	 * Count `after` in place of `before`, walking both once in their shared canonical order so a
	 * prefix in both costs nothing. Returns whether what they cover changed.
	 */
	replace(before: Prefixes, after: Prefixes): boolean {
		const left = before.toArray();
		const right = after.toArray();
		let changed = false;
		let i = 0;
		let j = 0;
		while (i < left.length || j < right.length) {
			const order = i === left.length ? 1 : j === right.length ? -1 : Prefix.compare(left[i], right[j]);
			if (order === 0) {
				i++;
				j++;
			} else if (order < 0) {
				changed = this.#remove(left[i++]) || changed;
			} else {
				changed = this.#add(right[j++]) || changed;
			}
		}
		return changed;
	}

	/** The counted prefixes, reduced. */
	prefixes(): Prefixes {
		return new Prefixes(Array.from(this.#counts.values(), ({ prefix }) => prefix));
	}

	// Count `prefix` once more. Returns whether it covers more than before.
	#add(prefix: Prefix): boolean {
		const held = this.#counts.get(prefix.text);
		if (held) {
			held.count += 1;
			return false;
		}
		this.#counts.set(prefix.text, { prefix, count: 1 });
		return !this.#above(prefix);
	}

	// Count `prefix` once less. Returns whether it covers less than before.
	#remove(prefix: Prefix): boolean {
		const held = this.#counts.get(prefix.text);
		// Never reached: a grant changes only through `Presented.regrant`, which counted it. As in
		// rs/moq-net, a miscount leaves the union as it is rather than aborting a session's teardown.
		if (!held) return false;
		if (--held.count > 0) return false;
		this.#counts.delete(prefix.text);
		return !this.#above(prefix);
	}

	// Whether a prefix strictly above `prefix` is counted, so it covers `prefix` either way.
	#above(prefix: Prefix): boolean {
		const segments = prefix.segments;
		for (let n = 0; n < segments.length; n++) {
			if (this.#counts.has(segments.slice(0, n).join("/"))) return true;
		}
		return false;
	}
}
