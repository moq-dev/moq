import type { Wall } from "@moq/clock";
import { Derived, type Getter, Signal } from "@moq/signals";
import type { Grant } from "./auth.ts";
import { Prefix, Prefixes, parts } from "./prefix.ts";
import { Sorted } from "./util/sorted.ts";

const NONE = new Prefixes();
const ALL = Prefixes.all();
type Direction = "publish" | "subscribe";
type Source = Getter<Grant | undefined>;

/** A live reduced union, materialized only when a grant watcher reads it. @internal */
export class Tally {
	readonly publish = new Counts();
	readonly subscribe = new Counts();
	#expires = new Sorted<number, { at: Wall; count: number }>(
		(entry) => entry.at.asUnixMillis(),
		(a, b) => a - b,
	);
	#snapshot?: Grant;

	/** Replace one token and report changes to coverage or earliest expiry. */
	replace(before: Grant | undefined, after: Grant | undefined): boolean {
		const publish = this.publish.replace(before?.publish ?? NONE, after?.publish ?? NONE);
		const subscribe = this.subscribe.replace(before?.subscribe ?? NONE, after?.subscribe ?? NONE);
		const earliest = this.#expires.first()?.at.asUnixMillis();
		if (after?.expires) {
			const at = after.expires;
			const held = this.#expires.ceil(at.asUnixMillis());
			if (held?.at.eq(at)) held.count++;
			else this.#expires.insert({ at, count: 1 });
		}
		if (before?.expires) {
			const key = before.expires.asUnixMillis();
			const held = this.#expires.ceil(key);
			if (!held?.at.eq(before.expires)) throw new Error("expiry was never counted");
			if (--held.count === 0) this.#expires.delete(key);
		}
		if (!publish && !subscribe && earliest === this.#expires.first()?.at.asUnixMillis()) return false;
		this.#snapshot = undefined;
		return true;
	}

	/** A snapshot that can outlive any subsequent edit. */
	union(): Grant {
		this.#snapshot ??= {
			publish: new Prefixes(this.publish.members.from(Prefix.all())),
			subscribe: new Prefixes(this.subscribe.members.from(Prefix.all())),
			expires: this.#expires.first()?.at,
		};
		return this.#snapshot;
	}
}

/** A session getter whose internal readers can subscribe without copying the union. @internal */
export class GrantView extends Derived<[Signal<number>], Grant | undefined> {
	readonly revision: Signal<number>;
	readonly current: () => Tally | undefined;

	constructor(current: () => Tally | undefined) {
		const revision = new Signal(0);
		super([revision], () => current()?.union());
		this.revision = revision;
		this.current = current;
	}
}

/** Wake on grant changes without evaluating a lazy snapshot. @internal */
export function changes(source?: Source) {
	return source instanceof GrantView ? source.revision : source;
}

/** Read one direction directly from a session, or a supplied grant getter. @internal */
export function members(source: Source | undefined, direction: Direction) {
	return source instanceof GrantView ? source.current()?.[direction] : source?.peek()?.[direction];
}

interface Touch {
	epoch: number;
	prefix: Prefix;
}

class Counts {
	#counts = new Sorted<Prefix, { prefix: Prefix; count: number }>((entry) => entry.prefix, Prefix.compare);
	readonly members = new Sorted<Prefix, Prefix>((p) => p, Prefix.compare);
	// One most recent touch per key. When tombstones exceed the live set,
	// readers older than baseEpoch must compare with the current set again.
	#last = new Map<string, number>();
	readonly touches = new Sorted<number, Touch>(
		(entry) => entry.epoch,
		(a, b) => a - b,
	);
	epoch = 0;
	baseEpoch = 0;

	matches(path: string): boolean {
		const segments = parts(path);
		const star = segments.findIndex((part) => part.includes("*"));
		const p = Prefix.parse(star < 0 ? path : segments.slice(0, star).join("/"));
		return this.members.floor(p)?.matches(path) ?? false;
	}

	overlaps(path: string): boolean {
		if (this.matches(path)) return true;
		return !path.includes("*") && (this.members.ceil(Prefix.parse(path))?.overlaps(path) ?? false);
	}

	replace(before: Prefixes, after: Prefixes): boolean {
		const left = before.toArray();
		const right = after.toArray();
		const gone: Prefix[] = [];
		const touched = new Map<string, Prefix>();
		const flip = (p: Prefix) => {
			if (!touched.delete(p.text)) touched.set(p.text, p);
		};
		let i = 0;
		let j = 0;
		while (i < left.length || j < right.length) {
			const order = i === left.length ? 1 : j === right.length ? -1 : Prefix.compare(left[i], right[j]);
			if (order === 0) {
				i++;
				j++;
			} else if (order < 0) gone.push(left[i++]);
			else this.#add(right[j++], flip);
		}
		for (const p of gone) this.#remove(p, flip);
		for (const prefix of touched.values()) {
			const old = this.#last.get(prefix.text);
			if (old !== undefined) this.touches.delete(old);
			this.#last.set(prefix.text, ++this.epoch);
			this.touches.insert({ epoch: this.epoch, prefix });
		}
		while (this.touches.size > 2 * this.members.size) {
			const first = this.touches.first();
			if (!first) throw new Error("missing oldest grant change");
			this.#last.delete(first.prefix.text);
			this.touches.delete(first.epoch);
			this.baseEpoch = first.epoch;
		}
		return touched.size > 0;
	}

	#add(prefix: Prefix, flip: (p: Prefix) => void) {
		const held = this.#counts.ceil(prefix);
		if (held?.prefix.equals(prefix)) {
			held.count++;
			return;
		}
		this.#counts.insert({ prefix, count: 1 });
		if (this.members.floor(prefix)?.matches(prefix.text)) return;
		for (;;) {
			const child = this.members.ceil(prefix);
			if (!child || !prefix.matches(child.text)) break;
			this.members.delete(child);
			flip(child);
		}
		this.members.insert(prefix);
		flip(prefix);
	}

	#remove(prefix: Prefix, flip: (p: Prefix) => void) {
		const held = this.#counts.ceil(prefix);
		if (!held?.prefix.equals(prefix)) throw new Error("prefix was never counted");
		if (--held.count > 0) return;
		this.#counts.delete(prefix);
		if (!this.members.ceil(prefix)?.equals(prefix)) return;
		this.members.delete(prefix);
		flip(prefix);
		let child = this.#counts.ceil(prefix)?.prefix;
		while (child && prefix.matches(child.text)) {
			this.members.insert(child);
			flip(child);
			let next = this.#counts.higher(child)?.prefix;
			// First possible sibling in segment order, skipping every hidden descendant. It fits a
			// prefix since the longer descendant does.
			if (next && child.matches(next.text)) next = this.#counts.ceil(Prefix.parse(`${child.text}\0`))?.prefix;
			child = next;
		}
	}
}

/** Coalesce all changes since one reader's last observation. @internal */
export class Cursor {
	#seen?: Counts | Prefixes;
	#epoch = 0;
	readonly held = new Map<string, Prefix>();

	/** The maximal members this reader lost and gained, including after a reset. */
	read(source: Source | undefined, direction: Direction) {
		const next = members(source, direction) ?? ALL;
		const gone: Prefix[] = [];
		const came: Prefix[] = [];
		if (!(next instanceof Counts) || next !== this.#seen || this.#epoch < next.baseEpoch) {
			const all = next instanceof Counts ? next.members.from(Prefix.all()) : next;
			const current = new Map(Array.from(all, (p) => [p.text, p]));
			for (const p of this.held.values()) if (!current.has(p.text)) gone.push(p);
			for (const p of current.values()) if (!this.held.has(p.text)) came.push(p);
		} else {
			for (const { prefix } of next.touches.from(this.#epoch + 1)) {
				const present = next.members.ceil(prefix)?.equals(prefix) ?? false;
				if (this.held.has(prefix.text) !== present) (present ? came : gone).push(prefix);
			}
		}
		for (const p of gone) this.held.delete(p.text);
		for (const p of came) this.held.set(p.text, p);
		this.#seen = next;
		this.#epoch = next instanceof Counts ? next.epoch : 0;
		return { gone, came };
	}
}
