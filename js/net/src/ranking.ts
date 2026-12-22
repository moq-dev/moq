import type { WireRoute } from "./hop.ts";
import type * as Identity from "./identity.ts";
import { compareRoutes, coveringPrefixes, routeHops, routeKey } from "./internal.ts";
import type * as Path from "./path.ts";
import { Sorted } from "./util/sorted.ts";
import type { Exactly } from "./wire.ts";

/** A route filed at `prefix`, `depth` segments deep, and {@link arrival}d `arrival`th. @internal */
export interface Filing {
	readonly prefix: Path.Valid;
	readonly depth: number;
	readonly arrival: number;
	readonly route: WireRoute;
	/** A local broadcast serves only its filing, but shadows broader claims beneath it. */
	readonly exact?: boolean;
	/** The exact paths its handle is limited to, if any: it serves and shadows only those. */
	readonly only?: Exactly;
	/** Its filing, when it serves only that path: a claim from an exact handle filed at each exact path. */
	readonly alone?: Path.Valid;
}

/**
 * Whether `filing` may serve, or shadow, the absolute `path` at or beneath where it is filed: one
 * from a handle limited to exact paths claims nothing else.
 *
 * Unlike Rust's `RouteEntry::authorizes`, this does not also check `alone`. It need not: the only
 * paths where that check would differ are exact paths strictly beneath an `alone` filing, and the
 * claim is filed at each of those too, under the same server. That deeper filing is more specific,
 * so it ranks ahead of the `alone` one in its identity's place and in the front, and whichever of
 * the two answers, the same server serves. @internal
 */
export function admitted(filing: Filing, path: Path.Valid): boolean {
	return filing.only?.admits(path) ?? true;
}

interface Row<K> extends Filing {
	readonly key: K;
	/** Its depth less how far above its filing it was made: only the most specific compete. */
	readonly specificity: number;
	/** The path that breaks ties for a covering filing, absent for an exact match. */
	readonly below?: Path.Valid;
	/** Computed only for a tie beneath the filing. */
	hash?: bigint;
}

// Within one identity only the highest epoch of the most specific tier competes.
function compareOwn<K>(a: Row<K>, b: Row<K>): number {
	return b.specificity - a.specificity || Number((b.route.epoch ?? 0n) - (a.route.epoch ?? 0n)) || compare(a, b);
}

// Only needed when multiple advertisements carry one identity at one filing.
// Beneath that filing, all claims of the identity hash alike and so do all non-claims.
// Keep one winner of each kind, since their relative hash depends on the reader's path.
class Copies<K> {
	// At most one local broadcast per filing. It cannot displace a serving copy below.
	exact?: Row<K>;
	readonly here = new Sorted<Row<K>, Row<K>>((row) => row, compareOwn);
	readonly claims = new Sorted<Row<K>, Row<K>>((row) => row, compareOwn);
	// Full ties between non-claims go to the oldest beneath the filing.
	readonly others = new Sorted<Row<K>, Row<K>>(
		(row) => row,
		(a, b) =>
			b.specificity - a.specificity ||
			Number((b.route.epoch ?? 0n) - (a.route.epoch ?? 0n)) ||
			compareRoutes(a.route, b.route) ||
			routeHops(a.route) - routeHops(b.route) ||
			a.arrival - b.arrival,
	);

	add(row: Row<K>) {
		this.here.insert(row);
		if (row.exact) this.exact = row;
		else (row.route.claimed ? this.claims : this.others).insert(row);
	}

	delete(row: Row<K>) {
		this.here.delete(row);
		if (row.exact) this.exact = undefined;
		else (row.route.claimed ? this.claims : this.others).delete(row);
	}
}

// Build the indexes on the second key or when handing out a live Map iterator.
// Keep them across withdrawals so iterators stay live and returning rivals reuse them.
class Index<K> {
	readonly rows = new Map<K, Row<K>>();
	readonly sorted = new Sorted<Row<K>, Row<K>>((row) => row, compare);
	readonly identities = new Map<Identity.Valid | undefined, Row<K> | Copies<K>>();
	// Identities with several copies whose first is limited to exact paths: it may not serve a path
	// beneath where a lower copy does. Empty without exact paths.
	readonly limited = new Set<Identity.Valid | undefined>();

	set(row: Row<K>): void {
		const { key, route, arrival } = row;
		const old = this.rows.get(key);
		const identity = route.identity;
		if (old) this.#remove(old, old.arrival === arrival && old.route.identity === identity);
		this.rows.set(key, row);
		const own = this.identities.get(identity);
		if (!own || own === old) {
			this.identities.set(identity, row);
			this.sorted.insert(row);
			return;
		}
		const copies = own instanceof Copies ? own : new Copies<K>();
		if (!(own instanceof Copies)) {
			copies.add(own);
			this.identities.set(identity, copies);
		}
		const first = copies.here.first();
		if (first) this.sorted.delete(first);
		copies.add(row);
		const next = copies.here.first() ?? row;
		this.sorted.insert(next);
		this.#limit(identity, next);
	}

	#limit(identity: Identity.Valid | undefined, first: Row<K> | undefined) {
		if (first?.only) this.limited.add(identity);
		else if (this.limited.size > 0) this.limited.delete(identity);
	}

	/** Drop the route `key`, if held. */
	delete(key: K): void {
		const row = this.rows.get(key);
		if (!row) return;
		this.rows.delete(key);
		this.#remove(row, false);
	}

	#remove(row: Row<K>, keep: boolean) {
		const identity = row.route.identity;
		const own = this.identities.get(identity);
		if (own instanceof Copies) {
			const first = own.here.first();
			if (first) this.sorted.delete(first);
			own.delete(row);
			const next = own.here.first();
			this.#limit(identity, own.here.size > 1 ? next : undefined);
			if (next) {
				if (own.here.size === 1) this.identities.set(identity, next);
				this.sorted.insert(next);
				return;
			}
		} else {
			this.sorted.delete(row);
		}
		if (!keep) this.identities.delete(identity);
	}
}

// SameValueZero, as used by Map, also matches NaN and treats both signs of zero alike.
function sameKey<K>(a: K, b: K): boolean {
	return a === b || Object.is(a, b);
}

/**
 * The routes covering one path, kept in the order {@link bestOfTier} ranks them, so that a route
 * arriving, changing, or leaving costs a log factor in the routes held, and the best one is read
 * off the front. Each identity competes through its best eligible route.
 *
 * Every arrival is distinct, so the order is total. It departs from {@link bestOfTier} only
 * where that one is not an order: on a 64-bit hash collision between a lite-07 claim and a
 * route that is not one, the claim ranks first.
 *
 * @internal
 */
export class Ranking<K> {
	readonly path: Path.Valid;
	#state?: Row<K> | Index<K>;

	constructor(path: Path.Valid) {
		this.path = path;
	}

	/** How many routes it holds. */
	get size(): number {
		const state = this.#state;
		return state instanceof Index ? state.rows.size : state ? 1 : 0;
	}

	#index(): Index<K> {
		const state = this.#state;
		if (state instanceof Index) return state;
		const index = new Index<K>();
		if (state) index.set(state);
		this.#state = index;
		return index;
	}

	/**
	 * File the route `key` as `filing`, replacing what it was filed as. A route filed again at the
	 * same arrival, re-priced, keeps its identity's place among {@link identities}, which a reader
	 * is replayed in; one arriving anew, restarted, moves it last, as the newest.
	 */
	set(key: K, filing: Filing): void {
		const state = this.#state;
		const row = rank(this.path, key, filing);
		if (!state || (!(state instanceof Index) && sameKey(state.key, key))) this.#state = row;
		else this.#index().set(row);
	}

	/** Drop the route `key`, if held. */
	delete(key: K): void {
		const state = this.#state;
		if (state instanceof Index) state.delete(key);
		else if (state && sameKey(state.key, key)) this.#state = undefined;
	}

	/** Whether an identity's first copy here is limited to exact paths while it has others. */
	get limited(): boolean {
		const state = this.#state;
		return state instanceof Index && state.limited.size > 0;
	}

	/** The current filing of a particular source. */
	get(key: K): Filing | undefined {
		const state = this.#state;
		if (state instanceof Index) return state.rows.get(key);
		return state && sameKey(state.key, key) ? state : undefined;
	}

	/** All filings, including those superseded by another epoch. */
	values(): Iterable<Filing & { readonly key: K }> {
		return this.#index().rows.values();
	}

	/**
	 * The best route, as {@link bestOfTier} picks it among every route held, past those of the
	 * `skip`ped identities.
	 */
	best(skip?: ReadonlySet<Identity.Valid | undefined>): (Filing & { readonly key: K }) | undefined {
		const state = this.#state;
		if (!(state instanceof Index)) return state && !skip?.has(state.route.identity) ? state : undefined;
		const first = state.sorted.first();
		if (!first || !skip?.size) return first;
		for (const row of state.sorted.from(first)) if (!skip.has(row.route.identity)) return row;
		return undefined;
	}

	/** Each identity's best route, best first, as {@link best} walks them past the skipped. */
	*ranked(): Generator<Filing & { readonly key: K }> {
		const state = this.#state;
		if (!(state instanceof Index)) {
			if (state) yield state;
			return;
		}
		const first = state.sorted.first();
		if (first) yield* state.sorted.from(first);
	}

	/** The identities its routes carry, oldest first: by when each was filed, or last arrived anew. */
	identities(): Iterable<Identity.Valid | undefined> {
		return this.#index().identities.keys();
	}

	#own(identity: Identity.Valid | undefined): Row<K> | Copies<K> | undefined {
		const state = this.#state;
		if (state instanceof Index) return state.identities.get(identity);
		return state?.route.identity === identity ? state : undefined;
	}

	/** How many copies of this identity it holds. */
	count(identity: Identity.Valid | undefined): number {
		const own = this.#own(identity);
		return own instanceof Copies ? own.here.size : own ? 1 : 0;
	}

	/** Every copy of this identity, including standbys that cannot currently win. */
	*copies(identity: Identity.Valid): Generator<Row<K>> {
		const own = this.#own(identity);
		if (!own) return;
		if (!(own instanceof Copies)) yield own;
		else {
			const first = own.here.first();
			if (first) yield* own.here.from(first);
		}
	}

	/** The candidates of this identity that can win at `path`. */
	*of(identity: Identity.Valid | undefined, path: Path.Valid): Generator<Row<K>> {
		const own = this.#own(identity);
		if (!own) return;
		if (!(own instanceof Copies)) {
			yield own;
		} else if (path === this.path) {
			const first = own.here.first();
			if (first) yield first;
		} else {
			const claim = own.claims.first();
			const other = own.others.first();
			if (claim) yield claim;
			if (other) yield other;
			if (own.exact) yield own.exact;
		}
	}
}

function rank<K>(path: Path.Valid, key: K, filing: Filing): Row<K> {
	return {
		prefix: filing.prefix,
		depth: filing.depth,
		arrival: filing.arrival,
		route: filing.route,
		exact: filing.exact,
		only: filing.only,
		alone: filing.alone,
		key,
		specificity: filing.depth - Number(filing.route.above ?? 0n),
		below: filing.prefix === path ? undefined : path,
	};
}

// As in Rust's Rooted, a path keeps only a short sorted prefix. The limit affects how
// often a departure needs a refill, never which route wins.
const DEPTH = 16;

/**
 * The best identities covering one path. The full indexes live once per filing, shared
 * by every path beneath it. A change can only move its own identity's candidate.
 * @internal
 */
export class Front<K> {
	readonly path: Path.Valid;
	readonly #prefixes: Path.Valid[];
	readonly #filed: ReadonlyMap<Path.Valid, Ranking<K>>;
	readonly #rows: Row<K>[] = [];
	// While truncated, every omitted candidate ranks behind every retained one.
	#truncated = true;
	// Identities with more than one copy here whose best is from a handle limited to exact paths,
	// and those of them it does not even admit at this path: a lower copy may serve where it does not.
	readonly #limited = new Set<Identity.Valid | undefined>();
	readonly #hiding = new Set<Identity.Valid | undefined>();

	constructor(path: Path.Valid, filed: ReadonlyMap<Path.Valid, Ranking<K>>) {
		this.path = path;
		this.#prefixes = [...coveringPrefixes(path)];
		this.#filed = filed;
	}

	/** How many candidates this path retains. */
	get size(): number {
		return this.#rows.length;
	}

	/** Whether an identity's best copy here, limited to exact paths, may hide a lower one that serves the path. */
	get hides(): boolean {
		return this.#hiding.size > 0;
	}

	/** Whether an identity's best copy here is limited to exact paths while it has others. */
	get limited(): boolean {
		return this.#limited.size > 0;
	}

	/** Reconsider just this identity after its filing changed. */
	update(identity: Identity.Valid | undefined): void {
		if (this.#truncated && !this.size) return; // Next best() rebuilds.
		const i = this.#rows.findIndex((row) => row.route.identity === identity);
		if (i >= 0) this.#rows.splice(i, 1);
		this.#limited.delete(identity);
		this.#hiding.delete(identity);
		this.#insert(identity);
	}

	/**
	 * The best route, past those of the `skip`ped identities, refilling only when the last known
	 * candidate has left. Past every retained candidate of a truncated front, none.
	 */
	best(skip?: ReadonlySet<Identity.Valid | undefined>): (Filing & { readonly key: K }) | undefined {
		if (this.#truncated && !this.size) {
			// An exact claim at its own depth outranks every ancestor. Leave the front
			// unbuilt until a withdrawal or a change of Above makes them compete, or while an
			// identity's first copy there is limited to exact paths, which only a built front notes.
			const here = this.#filed.get(this.path);
			const exact = here?.best();
			if (exact && (exact.route.above ?? 0n) === 0n && !here?.limited && !skip?.has(exact.route.identity))
				return exact;

			this.#truncated = false;
			this.#limited.clear();
			this.#hiding.clear();
			const identities = new Set<Identity.Valid | undefined>();
			for (const at of this.#prefixes) {
				for (const id of this.#filed.get(at)?.identities() ?? []) identities.add(id);
			}
			for (const id of identities) this.#insert(id);
		}
		if (!skip?.size) return this.#rows[0];
		return this.#rows.find((row) => !skip.has(row.route.identity));
	}

	/** The best serving or shadowing claim of one pinned identity, regardless of the front. */
	of(identity: Identity.Valid | undefined): Row<K> | undefined {
		return this.#own(identity);
	}

	// Within one identity, specificity comes first, then epoch within that tier.
	// Only the winner competes with the other identities, irrespective of epoch.
	#own(identity: Identity.Valid | undefined): Row<K> | undefined {
		let best: Row<K> | undefined;
		for (const at of this.#prefixes) {
			const ranking = this.#filed.get(at);
			if (!ranking) continue;
			for (const filing of ranking.of(identity, this.path)) {
				const row = at === this.path ? filing : rank(this.path, filing.key, filing);
				if (!best || compareOwn(row, best) < 0) best = row;
			}
		}
		return best;
	}

	/** Whether more than one copy of one identity is filed along this path. */
	#copied(identity: Identity.Valid | undefined): boolean {
		let copies = 0;
		for (const at of this.#prefixes) {
			copies += this.#filed.get(at)?.count(identity) ?? 0;
			if (copies > 1) return true;
		}
		return false;
	}

	#insert(identity: Identity.Valid | undefined): void {
		const best = this.#own(identity);
		if (!best) return;
		// Only a winner limited to exact paths can leave a copy that serves the path behind it.
		if (best.only && this.#copied(identity)) {
			this.#limited.add(identity);
			if (!admitted(best, this.path)) this.#hiding.add(identity);
		}
		const rows = this.#rows;
		let i = rows.length;
		while (i > 0 && compare(best, rows[i - 1]) < 0) i--;
		// After a departure, an omitted route could beat a new tail.
		if (this.#truncated && i === rows.length) return;
		rows.splice(i, 0, best);
		if (rows.length > DEPTH) {
			rows.pop();
			this.#truncated = true;
		}
	}
}

// As bestOfTier ranks two routes of one tier, the most specific tier first: compareTier, then
// compareTie. Across filings a full tie goes to the newest, as within one, whose order follows
// arrival; beneath the path, between two routes that are not lite-07 claims, to the oldest.
function compare<K>(a: Row<K>, b: Row<K>): number {
	const order =
		b.specificity - a.specificity ||
		Number(!b.exact || b.below === undefined) - Number(!a.exact || a.below === undefined) ||
		compareRoutes(a.route, b.route) ||
		Number(b.below === undefined && !!b.exact) - Number(a.below === undefined && !!a.exact) ||
		routeHops(a.route) - routeHops(b.route) ||
		Number(b.below === undefined) - Number(a.below === undefined);
	if (order !== 0 || a.below === undefined || b.below === undefined) return order || b.arrival - a.arrival;
	a.hash ??= routeKey(a.below, a.route);
	b.hash ??= routeKey(b.below, b.route);
	if (a.hash !== b.hash) return a.hash < b.hash ? -1 : 1;
	const held = Number(!a.route.claimed) - Number(!b.route.claimed);
	if (held !== 0) return held;
	return a.route.claimed ? b.arrival - a.arrival : a.arrival - b.arrival;
}

/**
 * The best route covering `path` among those `keep` admits, ranked as {@link Front} ranks them:
 * within one identity only its best kept route competes. A full scan, for a reader or request that
 * passes over routes the incremental front would put first. @internal
 */
export function bestAmong<K>(
	path: Path.Valid,
	filed: ReadonlyMap<Path.Valid, Ranking<K>>,
	keep: (filing: Filing & { readonly key: K }) => boolean,
	prefixes: Iterable<Path.Valid> = coveringPrefixes(path),
	identity?: { readonly id: Identity.Valid | undefined },
): (Filing & { readonly key: K }) | undefined {
	const own = new Map<Identity.Valid | undefined, Row<K>>();
	for (const at of prefixes) {
		for (const filing of filed.get(at)?.values() ?? []) {
			if (identity && filing.route.identity !== identity.id) continue;
			if (!keep(filing)) continue;
			const row = rank(path, filing.key, filing);
			const best = own.get(row.route.identity);
			if (!best || compareOwn(row, best) < 0) own.set(row.route.identity, row);
		}
	}
	let best: Row<K> | undefined;
	for (const row of own.values()) if (!best || compare(row, best) < 0) best = row;
	return best;
}
