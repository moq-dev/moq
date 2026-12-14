import type { WireRoute } from "./hop.ts";
import type * as Identity from "./identity.ts";
import { compareRoutes, routeHops, routeKey } from "./internal.ts";
import type * as Path from "./path.ts";
import { Sorted } from "./util/sorted.ts";

/** A route filed at `prefix`, `depth` segments deep, and {@link arrival}d `arrival`th. @internal */
export interface Filing {
	readonly prefix: Path.Valid;
	readonly depth: number;
	readonly arrival: number;
	readonly route: WireRoute;
}

interface Row<K> extends Filing {
	readonly key: K;
	/** Its depth less how far above its filing it was made: only the most specific compete. */
	readonly specificity: number;
	/** Filed at the ranked path itself, which skips the hash. */
	readonly exact: boolean;
	/** The hash it ranks by beneath the ranked path, keyed on that path. */
	readonly hash: bigint;
}

/**
 * The routes covering one path, kept in the order {@link bestOfTier} ranks them, so that a route
 * arriving, changing, or leaving costs a log factor in the routes held, and the best one is read
 * off the front, skipping only what an identity's higher epoch supersedes.
 *
 * Every arrival is distinct, so the order is total. It departs from {@link bestOfTier} only
 * where that one is not an order: on a 64-bit hash collision between a lite-07 claim and a
 * route that is not one, the claim ranks first.
 *
 * @internal
 */
export class Ranking<K> {
	readonly path: Path.Valid;
	readonly #rows = new Map<K, Row<K>>();
	readonly #sorted: Sorted<Row<K>, Row<K>>;
	readonly #identities = new Map<Identity.Valid | undefined, Set<Row<K>>>();
	// Each identity's rows above epoch 0: only those can supersede another.
	readonly #raised = new Map<Identity.Valid | undefined, Set<Row<K>>>();

	constructor(path: Path.Valid) {
		this.path = path;
		this.#sorted = new Sorted<Row<K>, Row<K>>(
			(row) => row,
			(a, b) => compare(a, b),
		);
	}

	/** How many routes it holds. */
	get size(): number {
		return this.#rows.size;
	}

	/**
	 * File the route `key` as `filing`, replacing what it was filed as. A route filed again at the
	 * same arrival, re-priced, keeps its identity's place among {@link identities}, which a reader
	 * is replayed in; one arriving anew, restarted, moves it last, as the newest.
	 */
	set(key: K, filing: Filing): void {
		const old = this.#rows.get(key);
		const keep = old && old.arrival === filing.arrival && old.route.identity === filing.route.identity;
		if (old) {
			this.#sorted.delete(old);
			remove(this.#raised, old);
			if (!keep) remove(this.#identities, old);
		}
		const exact = filing.prefix === this.path;
		const row: Row<K> = {
			...filing,
			key,
			specificity: filing.depth - Number(filing.route.above ?? 0n),
			exact,
			hash: exact ? 0n : routeKey(this.path, filing.route),
		};
		this.#rows.set(key, row);
		this.#sorted.insert(row);
		const own = keep && this.#identities.get(old.route.identity);
		if (own) {
			own.delete(old);
			own.add(row);
		} else {
			add(this.#identities, row);
		}
		if ((row.route.epoch ?? 0n) > 0n) add(this.#raised, row);
	}

	/** Drop the route `key`, if held. */
	delete(key: K): void {
		const row = this.#rows.get(key);
		if (!row) return;
		this.#rows.delete(key);
		this.#sorted.delete(row);
		remove(this.#identities, row);
		remove(this.#raised, row);
	}

	/** The best route, as {@link bestOfTier} picks it among every route held. */
	best(): (Filing & { readonly key: K }) | undefined {
		const first = this.#sorted.first();
		if (!first) return undefined;
		// The first of the most specific tier that no route of its identity supersedes there, which
		// precedes every less specific route: an identity's highest epoch in a tier is never
		// superseded in it.
		for (const row of this.#sorted.from(first)) if (!this.#superseded(row)) return row;
		return undefined;
	}

	/** Every route held, in no particular order. */
	*rows(): Generator<Filing & { readonly key: K }> {
		yield* this.#rows.values();
	}

	/** The identities its routes carry, oldest first: by when each was filed, or last arrived anew. */
	identities(): Iterable<Identity.Valid | undefined> {
		return this.#identities.keys();
	}

	/** Whether a route carries `identity`. */
	carries(identity: Identity.Valid | undefined): boolean {
		return this.#identities.has(identity);
	}

	/** The routes carrying `identity`. */
	of(identity: Identity.Valid | undefined): Iterable<Filing & { readonly key: K }> {
		return this.#identities.get(identity) ?? [];
	}

	// Whether a route of the same identity and tier carries a higher epoch.
	#superseded(row: Row<K>): boolean {
		const epoch = row.route.epoch ?? 0n;
		for (const other of this.#raised.get(row.route.identity) ?? []) {
			if (other.specificity === row.specificity && (other.route.epoch ?? 0n) > epoch) return true;
		}
		return false;
	}
}

// As bestOfTier ranks two routes of one tier, the most specific tier first: compareTier, then
// compareTie. Across filings a full tie goes to the newest, as within one, whose order follows
// arrival; beneath the path, between two routes that are not lite-07 claims, to the oldest.
function compare<K>(a: Row<K>, b: Row<K>): number {
	const order =
		b.specificity - a.specificity ||
		compareRoutes(a.route, b.route) ||
		routeHops(a.route) - routeHops(b.route) ||
		Number(b.exact) - Number(a.exact);
	if (order !== 0 || a.exact) return order || b.arrival - a.arrival;
	if (a.hash !== b.hash) return a.hash < b.hash ? -1 : 1;
	const held = Number(!a.route.claimed) - Number(!b.route.claimed);
	if (held !== 0) return held;
	return a.route.claimed ? b.arrival - a.arrival : a.arrival - b.arrival;
}

function add<V extends { readonly route: WireRoute }>(index: Map<Identity.Valid | undefined, Set<V>>, value: V) {
	const identity = value.route.identity;
	const set = index.get(identity);
	if (set) set.add(value);
	else index.set(identity, new Set([value]));
}

function remove<V extends { readonly route: WireRoute }>(index: Map<Identity.Valid | undefined, Set<V>>, value: V) {
	const identity = value.route.identity;
	const set = index.get(identity);
	if (!set?.delete(value)) return;
	if (set.size === 0) index.delete(identity);
}
