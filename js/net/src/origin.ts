/**
 * A broadcast routing table, independent of any connection.
 *
 * Publish broadcasts into an origin and hand the origin to one or more connections to
 * serve them; the broadcasts outlive any single session. Hand the same (or another)
 * origin to a connection's `consume` option and the peer's announced routes appear
 * in the table too, under whatever its readers watch: each route covers a path prefix,
 * and a request for a path under it resolves through the session that announced it.
 * Mirrors the `origin` module in `rs/moq-net`.
 *
 * @module
 */
import { Derived, type Dispose, type GetPromise, type Getter, Once, race, Signal } from "@moq/signals";
import type * as Announce from "./announce.ts";
import * as announce from "./announced.ts";
import type { Credential } from "./auth.ts";
import * as broadcast from "./broadcast.ts";
import { StreamCode, StreamError } from "./error.ts";
import { type Cost, routesEqual, WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import {
	arrival,
	bestOfTier,
	claiming,
	compareRoutes,
	compareTie,
	compareTier,
	coveringPrefixes,
	type Filed,
	firstEligible,
	hiddenBelow,
	hooks,
	receive,
	routeHops,
	superseded,
} from "./internal.ts";
import * as Path from "./path.ts";
import { type Alternates, Front } from "./resume.ts";
import { closeUnwanted } from "./util/announce.ts";
import {
	type Advertised,
	type Advertisements,
	type Exactly,
	type InterestListener,
	registerWire,
	type Served,
	sameIdentity,
	wireOf,
} from "./wire.ts";

export type { Cost, RouteInfo } from "./hop.ts";

/** The rooted permissions shared by a handle and every route it inserts. */
class Scope {
	static readonly all = new Scope(Path.empty());

	readonly root: Path.Valid;
	/** The absolute prefixes this handle reaches; unset for every path. */
	readonly allowed?: Path.Prefixes;
	/**
	 * The absolute exact paths this handle is limited to within `allowed`: each reaches itself but
	 * nothing beneath it, unless that is one of them too. Unset for no limit. Only local filtering:
	 * what the handle asks its peer about stays `allowed`.
	 */
	readonly exact?: ReadonlySet<Path.Valid>;

	constructor(root: Path.Valid, allowed?: Path.Prefixes, exact?: ReadonlySet<Path.Valid>) {
		this.root = root;
		this.allowed = allowed;
		this.exact = exact;
	}

	narrow(root: Path.Valid, prefixes: Path.Prefixes): Scope {
		const joined = Path.encode(Path.join(this.root, root));
		return this.#limit(joined, prefixes.rooted(joined), this.exact);
	}

	/** {@link narrow}, limited to exactly the root-relative `paths`. Mirrors rs/moq-net's `scope_exact`. */
	narrowExact(root: Path.Valid, paths: Iterable<Path.Valid>): Scope {
		const joined = Path.encode(Path.join(this.root, root));
		const absolute = [...paths].map((path) => Path.encode(Path.join(joined, path)));
		return this.#limit(joined, new Path.Prefixes(absolute.map((path) => Path.Prefix.parse(path))), absolute);
	}

	/**
	 * This scope rooted at `root`, narrowed to `rooted` and, when given, to exactly the `paths` it
	 * already reaches. With exact paths, `allowed` keeps only the prefixes naming them, so it never
	 * holds one a dropped exact path left behind. Mirrors rs/moq-net's `OriginScope::limit`.
	 */
	#limit(root: Path.Valid, rooted: Path.Prefixes, paths?: Iterable<Path.Valid>): Scope {
		let allowed = this.allowed?.intersect(rooted) ?? rooted;
		let exact: Set<Path.Valid> | undefined;
		if (paths) {
			exact = new Set();
			for (const path of paths) if (allowed.matches(path) && this.admits(path)) exact.add(path);
			allowed = allowed.intersect(new Path.Prefixes([...exact].map((path) => Path.Prefix.parse(path))));
		}
		if (allowed.size === 0) throw new Error("origin scopes do not overlap");
		return new Scope(root, allowed, exact);
	}

	/** Every path at or above one of the exact paths, built on first use. */
	#covered?: Set<string>;

	/** The exact paths in order, built on first use. */
	#sorted?: Path.Valid[];

	/** The exact paths at or beneath `prefix`: itself looked up, the rest the run starting `prefix/`. */
	*#exactFrom(prefix: Path.Valid): Generator<Path.Valid> {
		if (!this.exact) return;
		if (prefix === Path.empty()) {
			yield* this.exact;
			return;
		}
		if (this.exact.has(prefix)) yield prefix;
		this.#sorted ??= [...this.exact].sort();
		const sorted = this.#sorted;
		const below = `${prefix}/`;
		let lo = 0;
		let hi = sorted.length;
		while (lo < hi) {
			const mid = (lo + hi) >>> 1;
			if (sorted[mid] < below) lo = mid + 1;
			else hi = mid;
		}
		for (; sorted[lo]?.startsWith(below); lo++) yield sorted[lo];
	}

	/** Whether one of the exact paths at or beneath the absolute `prefix` passes `test`; true for no limit. */
	some(prefix: Path.Valid, test: (path: Path.Valid) => boolean): boolean {
		if (!this.exact) return true;
		for (const path of this.#exactFrom(prefix)) if (test(path)) return true;
		return false;
	}

	/**
	 * Whether an advertisement filed at or above the absolute `from`, limited to `only` when
	 * given, serves a path at or beneath `from` that this scope may ask for: for one that serves
	 * only the path it is filed at (`alone`), that path. Mirrors rs/moq-net's `TableCursor::shares`.
	 */
	shares(from: Path.Valid, only: Exactly | undefined, alone?: Path.Valid): boolean {
		if (!only) return true;
		if (alone !== undefined) return Path.hasPrefix(from, alone) && this.matches(alone);
		// Neither scope changes once made, so each row is worked out once, not on every route change.
		let known = this.#shared.get(only);
		if (!known) {
			known = new Map();
			this.#shared.set(only, known);
		}
		let shares = known.get(from);
		if (shares === undefined) {
			shares = only.some(from, (path) => this.matches(path));
			known.set(from, shares);
		}
		return shares;
	}

	/** What {@link shares} found, by the advertising handle's limit and then the row. */
	#shared = new WeakMap<Exactly, Map<Path.Valid, boolean>>();

	matches(path: Path.Valid): boolean {
		return (this.allowed?.matches(path) ?? true) && this.admits(path);
	}

	/** Whether the absolute `path` itself survives the exact paths: one of them. */
	admits(path: Path.Valid): boolean {
		return this.exact?.has(path) ?? true;
	}

	/** Whether a route at the absolute `prefix` covers one of the exact paths: one at or beneath it. */
	reaches(prefix: Path.Valid): boolean {
		if (!this.exact) return true;
		if (!this.#covered) {
			this.#covered = new Set([""]);
			for (const exact of this.exact) {
				for (let at = exact.indexOf("/"); at !== -1; at = exact.indexOf("/", at + 1)) {
					this.#covered.add(exact.slice(0, at));
				}
				this.#covered.add(exact);
			}
		}
		return this.#covered.has(prefix);
	}

	/**
	 * Where a claim at the absolute `prefix` is filed, so each place serves its whole subtree,
	 * with how many segments beneath the claim's prefix it lies: without exact paths the prefix
	 * itself when this scope covers it, and otherwise each of its prefixes beneath it. With exact
	 * paths, a claim made here (`spread`) is filed at every exact path at or beneath the prefix.
	 * A peer's announcement is filed at the prefix alone when it is an exact path, and otherwise
	 * at each exact path beneath it: it may be a broadcast, which serves nothing deeper. Mirrors
	 * rs/moq-net's `filed`.
	 */
	filed(prefix: Path.Valid, spread = true): [Path.Valid, bigint][] {
		if (!this.exact && (!this.allowed || this.allowed.matches(prefix))) return [[prefix, 0n]];
		const depth = Path.parts(prefix).length;
		// With exact paths, a listing shows a route only at one of them, so the claim is filed at
		// each it covers rather than at the prefixes naming them.
		const places = this.exact
			? !spread && this.exact.has(prefix)
				? [prefix]
				: [...this.#exactFrom(prefix)]
			: (this.allowed?.toArray() ?? []).map((member) => member.text as Path.Valid);
		return places
			.filter(
				(at) =>
					Path.check(at) === undefined && Path.hasPrefix(prefix, at) && (this.allowed?.matches(at) ?? true),
			)
			.map((at) => [at, BigInt(Path.parts(at).length - depth)]);
	}

	path(path: Path.Valid): Path.Valid {
		const joined = Path.encode(Path.join(this.root, path));
		if (!this.matches(joined)) throw new Error("path is outside the origin scope");
		return joined;
	}

	prefix(prefix: Path.Valid): Path.Valid {
		const joined = Path.encode(Path.join(this.root, prefix));
		if (!this.overlaps(joined)) throw new Error("prefix is outside the origin scope");
		return joined;
	}

	/**
	 * The absolute subtrees a reader of `prefix`, relative to the root, lists within this scope.
	 * Throws {@link Path.InvalidPrefix} for a prefix holding a `*`, which no grant can name, and
	 * an error for one past the wire limits, which no session could ask its peer about.
	 */
	listed(prefix: Path.Valid): Path.Prefixes {
		const rooted = new Path.Prefixes([Path.Prefix.parse(Path.encode(Path.join(this.root, prefix)))]);
		if (!this.allowed) return rooted;
		// A grant can still name a path the wire refuses, past its limits or ending in an escaped
		// `/`; no session could ask about it. Nor is a member holding no exact path listed.
		const listed = this.allowed.intersect(rooted).toArray();
		return new Path.Prefixes(
			listed.filter(
				(member) => Path.tryDecode(member.text) !== undefined && this.reaches(member.text as Path.Valid),
			),
		);
	}

	/** The root-relative prefixes this scope asks its peer about: its own, already disjoint. */
	#heads(): Path.Valid[] {
		if (!this.allowed) return [Path.empty()];
		return [...this.allowed.rebase(this.root)]
			.map((prefix) => prefix.text as Path.Valid)
			.filter((head) => Path.tryDecode(head) !== undefined);
	}

	#headsCache?: Path.Valid[];

	/**
	 * The root-relative prefixes a session asks its peer about for one watched absolute prefix:
	 * a watch above a head requests the head, since this scope may not ask for more, and a
	 * watch inside one requests itself.
	 */
	interests(absolute: Path.Valid): Path.Valid[] {
		if (this === Scope.all) return [absolute];
		this.#headsCache ??= this.#heads();
		const relative = Path.stripPrefix(this.root, absolute);
		if (relative === null) return Path.hasPrefix(absolute, this.root) ? [...this.#headsCache] : [];
		const out: Path.Valid[] = [];
		for (const head of this.#headsCache) {
			if (Path.hasPrefix(relative, head)) out.push(head);
			else if (Path.hasPrefix(head, relative) && this.overlaps(absolute)) return [relative];
		}
		return out;
	}

	/** Whether this scope allows everything beneath the root-relative `prefix`. */
	covers(prefix: Path.Valid): boolean {
		// An exact path never reaches what lies beneath it.
		return !this.exact && this.allows(prefix);
	}

	/** Whether this scope allows the root-relative `path` itself. */
	allows(path: Path.Valid): boolean {
		if (this === Scope.all) return true;
		// A peer's prefix may fit the wire alone and overflow once joined: nothing allowed lies there.
		const joined = Path.tryJoin(this.root, path);
		return joined !== undefined && Path.check(joined) === undefined && this.matches(joined);
	}

	/** Whether this scope allows anything at or beneath the root-relative `prefix`. */
	shows(prefix: Path.Valid): boolean {
		if (this === Scope.all) return true;
		const joined = Path.tryJoin(this.root, prefix);
		return joined !== undefined && this.overlaps(joined);
	}

	/** Whether this scope allows anything beneath the absolute `prefix`. */
	overlaps(prefix: Path.Valid): boolean {
		return (this.allowed?.overlaps(prefix) ?? true) && this.reaches(prefix);
	}

	/** The exact paths within this scope, relative to its root. */
	projectPaths<T>(values: ReadonlyMap<Path.Valid, T>): ReadonlyMap<Path.Valid, T> {
		if (this === Scope.all) return values;

		const out = new Map<Path.Valid, T>();
		for (const [path, value] of values) {
			if (!this.matches(path)) continue;
			const relative = Path.stripPrefix(this.root, path);
			if (relative !== null) out.set(relative, value);
		}
		return out;
	}

	/**
	 * The advertisements that may serve this scope, relative to its root. Every prefix at or
	 * above the root presents as the empty path, as far above it as its claim is above the root,
	 * most specific first, since that is the order a request beneath the root resolves in.
	 */
	projectRoutes(values: Advertisements | undefined): Advertisements | undefined {
		if (!values || this === Scope.all) return values;
		const out = new Map<Path.Valid, readonly Advertised[]>();
		const covering: [Path.Valid, Advertised[]][] = [];
		const rootDepth = Path.parts(this.root).length;
		for (const [path, candidates] of values) {
			const relative = Path.stripPrefix(this.root, path);
			const above = relative === null || relative === Path.empty();
			if (above && !Path.hasPrefix(path, this.root)) continue;
			// A route serves the whole subtree it is filed at, so it may serve this scope when the two overlap.
			if (!this.overlaps(path)) continue;
			// One limited to exact paths stays only while one of them, at or beneath both the row and the
			// root, is a path this scope may ask for: whoever reads this row keeps those that serve the
			// path asked for.
			const from = above ? this.root : path;
			const shown = ({ only, alone }: Advertised) => this.shares(from, only, alone);
			const visible = candidates.every(shown) ? candidates : candidates.filter(shown);
			if (visible.length === 0) continue;
			if (!above) {
				out.set(relative, visible);
				continue;
			}
			// Hold the empty path's place in the order until every covering prefix is known.
			if (covering.length === 0) out.set(Path.empty(), []);
			// Raised to the root, a claim is that much further above it, so its Above names its own
			// prefix: claims of one prefix supersede each other wherever each is filed. It keeps
			// where it is filed, so a read beneath the root ranks it as a request there resolves, and
			// its place among its filing's claims, which the merged row below no longer shows.
			const raised = BigInt(rootDepth - Path.parts(path).length);
			covering.push([
				path,
				visible.map((value, order) =>
					raised === 0n
						? { ...value, order }
						: {
								...value,
								filed: path,
								order,
								route: { ...value.route, above: (value.route.above ?? 0n) + raised },
							},
				),
			]);
		}
		if (covering.length > 0) {
			// The most specific claim first, as a request beneath the root resolves; claims of one
			// prefix rank against each other wherever each is filed, hashed on the root, as a
			// request for it resolves.
			const ranked = covering.flatMap(([prefix, visible]) =>
				visible.map((value) => ({
					value,
					prefix,
					depth: Path.parts(prefix).length,
					order: value.order ?? 0,
					arrival: arrival(value.ref),
					route: value.route,
				})),
			);
			// A broadcast published above the root serves only its own path, so a tier-mate that
			// serves the root ranks ahead of it, as `presented` ranks them.
			const serves = (entry: (typeof ranked)[number]) => !entry.value.exact || entry.prefix === this.root;
			ranked.sort(
				(a, b) =>
					Number((a.route.above ?? 0n) - (b.route.above ?? 0n)) ||
					Number(serves(b)) - Number(serves(a)) ||
					compareTier(this.root, a, b) ||
					compareTie(this.root, a, b),
			);
			out.set(
				Path.empty(),
				ranked.map(({ value }) => value),
			);
		}
		return out;
	}
}

/** One segment of the watched-prefix trie, kept while it or anything beneath it is watched. */
interface WatchNode {
	readonly path: Path.Valid;
	readonly parent?: WatchNode;
	readonly children: Map<string, WatchNode>;
	/** How many open watchers name exactly this prefix. */
	count: number;
}

/** Whether something strictly above `node` is watched, so `node` rides its request. */
function coveredAbove(node: WatchNode): boolean {
	for (let above = node.parent; above; above = above.parent) if (above.count > 0) return true;
	return false;
}

/** The broadest watched prefixes strictly beneath `node`: the ones it covers. */
function frontier(node: WatchNode, out: Path.Valid[] = []): Path.Valid[] {
	for (const child of node.children.values()) {
		if (child.count > 0) out.push(child.path);
		else frontier(child, out);
	}
	return out;
}

/**
 * One requested path: the notify node for everything watching it.
 *
 * `route` is the only reactive part, and the only thing a {@link Request} subscribes to, so
 * a publish or retraction anywhere else in the table cannot wake it. The origin's tables stay
 * the storage; this is a per-path view onto them, refreshed by whichever mutator touched the
 * path. The alternative, deriving each request over the whole `local`/`remote` maps, wakes
 * every open request on every unrelated change.
 *
 * `answer` is one session's: when that session dies the request it resolved ends, since the
 * next session is another publisher identity unless an identity says otherwise. A slot still
 * waiting is answered by the next session.
 *
 * `handles` holds the `closed` of each open {@link Requesting} on the path.
 *
 * A refusal is terminal, even while another source still serves: the slot ends, every handle
 * closes with the handler's error, and the slot leaves the table, so the next request asks
 * afresh. A refusal never falls through to a broader prefix or another advertiser.
 */
interface RequestSlot {
	/** Open plain handles that can use a peer without discovery. */
	blind: number;
	answer?: broadcast.Consumer;
	readonly handles: Set<Once<Error | null>>;
	/** Pending plain handles, each ending itself once synced discovery leaves it no route. */
	readonly absent: Set<() => void>;
	/**
	 * Called each time the table moves for the path while the slot keeps its route and no takeover
	 * is pending: the evidence a read stranded on that route waits for.
	 */
	readonly moved: Set<() => void>;
	/**
	 * Open handles pinned to an identity on a slot that is not pinned itself, which they share while
	 * that identity wins the path: each ends on a refusal that speaks for its identity even once
	 * another identity wins, as its own resolution would meet it.
	 */
	readonly pinned: Set<{ readonly identity: Identity.Valid; refuse(err: Error): void }>;
	readonly route: Signal<Resolution | undefined>;
	/** The front a detached slot took from the table, closed with its last handle. */
	retired?: broadcast.Consumer;
	/** The route a detached slot asked to take over under the same identity, until it answers. */
	failover?: RouteEntry;
	/**
	 * The identity a pinned slot resolves through its own routes, as Rust's lookup does, while
	 * another identity wins the path. Such a slot is detached from the start: never in the
	 * table's `requests`, it is shared only by requests pinned to the same identity.
	 */
	readonly pin?: Identity.Valid;
}

/** One path resolution and the identity of the route that can currently serve it. */
interface Resolution {
	readonly front?: broadcast.Consumer;
	readonly identity?: Identity.Valid;
	/** The epoch of the identity the front came from: a request selecting another one never joins it. */
	readonly epoch?: bigint;
	/** The local broadcast or route entry's ref the front came from, when it did. */
	readonly source?: object;
	/** Whether the front is the local broadcast, whose word on a track no route news overtakes. */
	readonly local?: boolean;
	/** Whether the front came from a lite-07 peer's claim, whose refusal is final once its identity loses the path. */
	readonly claim?: boolean;
	/** Kept while a cheaper route of the identity has yet to answer: a takeover is pending. */
	readonly pending?: boolean;
}

/**
 * One advertised prefix: hops and cost, plus an optional server that answers
 * requests beneath it.
 *
 * The preferred entry per prefix is the one requests resolve through. An originated
 * entry is forwarded by sessions; a received one is not, so a shared origin
 * cannot echo a peer's announcements back to it.
 */
interface RouteEntry {
	readonly ref: object;
	readonly scope: Scope;
	readonly route: Signal<WireRoute>;
	readonly originated: boolean;
	readonly server?: ServeState;
	/**
	 * Set as a received route leaves because its session lost it, rather than its announcer
	 * ending it: readers then see it go offline, not end.
	 */
	lost: boolean;
	/**
	 * Whether it serves only the path it is filed at: a claim from a handle limited to exact
	 * paths, made here or filed at one beneath its prefix, which is filed at each exact path it
	 * covers. Mirrors rs/moq-net's `RouteEntry::alone`.
	 */
	readonly alone: boolean;
}

/** Whether `entry` may serve a request for `path`. */
function admits(entry: RouteEntry, path: Path.Valid): boolean {
	return entry.scope.matches(path);
}

/** One advertisement at a prefix. `exact` marks an announced local broadcast, which is only its own path. */
interface Candidate extends Advertised {
	readonly exact: boolean;
	/** Whether the route left because its session lost it; see {@link RouteEntry.lost}. */
	readonly lost?: () => boolean;
}

/**
 * Orders advertisements at a prefix: the most specific claim, then the better route, then a
 * local broadcast on a tie, then fewer hops. A remaining tie is left to the table's newest-first
 * order; see {@link compareTier}.
 */
function compareCandidates(a: Candidate, b: Candidate): number {
	const above = (a.route.above ?? 0n) - (b.route.above ?? 0n);
	return (
		(above < 0n ? -1 : above > 0n ? 1 : 0) ||
		compareRoutes(a.route, b.route) ||
		Number(b.exact) - Number(a.exact) ||
		routeHops(a.route) - routeHops(b.route)
	);
}

/** Whether a session received `entry`, so it is never forwarded to a peer. */
function received(entry: RouteEntry): boolean {
	return !entry.originated;
}

/**
 * Which claims a lookup passes over: a route entry or an announced local broadcast, with the route
 * it is advertised with. A passed-over claim neither wins nor shadows.
 */
type Skip = (claim: RouteEntry | broadcast.Consumer, route: WireRoute) => boolean;

/** What a peer cannot be served through: a received route, or one of another identity than it pinned. */
function unservable(identity: Identity.Valid | undefined): Skip {
	return (claim, route) =>
		(!(claim instanceof broadcast.Consumer) && received(claim)) ||
		(identity !== undefined && route.identity !== identity);
}

/** Whether `slot` still serves an older epoch while it waits on its identity's newer one: nobody joins it meanwhile. */
function outdated(slot: RequestSlot): boolean {
	const current = slot.route.peek();
	if (current?.front === undefined || slot.failover === undefined) return false;
	return (slot.failover.route.peek().epoch ?? 0n) !== (current.epoch ?? 0n);
}

function unroutable(): StreamError {
	return new StreamError(StreamCode.Unroutable, { message: "unroutable" });
}

// A selected handler refused these requests; a coalesced route gap can have the same error.
const refusedRequests = new WeakSet<GetPromise<Error | null>>();

/** A claim's queue of requests, from {@link Producer.claim}: what a handler drains. */
class ServeState {
	readonly root: Path.Valid;
	/** The prefix the route claims; every served path is at or beneath it. */
	readonly prefix: Path.Valid;

	constructor(root: Path.Valid, prefix: Path.Valid) {
		this.root = root;
		this.prefix = prefix;
	}

	queue = new Signal(new Set<Request>());
	pending = new Map<Path.Valid, Request>();
	served = new Map<Path.Valid, broadcast.Consumer>();
	rejected = new Map<Path.Valid, Error>();
	// demand() is the only reader of `rejected`. A Consumer.request refusal never
	// re-enqueues, so storing the error without a waiter would pin every unique
	// path until the route dies.
	demanding = new Map<Path.Valid, number>();
	closed = new Once<Error | null>();
	settled = new Signal(0);
	/** Counts {@link reset}s, so a waiter can tell its request was released rather than answered. */
	resets = 0;
	/**
	 * Whether the origin publishes a broadcast of another identity that wins the absolute `path`.
	 * Set on an application's claim, whose handler may answer with such a broadcast under that
	 * broadcast's own identity: a request still reaching the claim past it can only be pinned to
	 * the claim's, and is refused rather than start a second job. Mirrors the Rust
	 * `ServeState::publishing`.
	 */
	publishes: (path: Path.Valid) => boolean = () => false;
	/**
	 * The claim's cost while it is announced at its own {@link prefix}, where a job answering it
	 * ranks in the claim's tier, cost first. See {@link Request.route}.
	 */
	cost: () => Cost | undefined = () => undefined;
	/** The announced cost of each job's route at the claim's own {@link prefix}, undefined while hidden. */
	readonly jobs = new Set<() => Cost | undefined>();

	/** Whether `cost` prices a job at the claim's own prefix above the announced claim. */
	exceeds(cost: Cost): boolean {
		const claim = this.cost();
		return claim !== undefined && cost > claim;
	}

	/** Whether `cost` prices the claim below one of its announced jobs at its own prefix. */
	undercuts(cost: Cost): boolean {
		for (const job of this.jobs) {
			const priced = job();
			if (priced !== undefined && priced > cost) return true;
		}
		return false;
	}
	onChange: (path: Path.Valid) => void = () => {};
	onReject: (path: Path.Valid, err: Error) => void = () => {};

	enqueue(path: Path.Valid): void {
		if (this.closed.peek() !== undefined) return;
		this.rejected.delete(path);
		if (this.pending.has(path)) return;
		const live = this.served.get(path);
		if (live && live.closed.peek() === undefined) return;
		const request = makeRequest(Path.stripPrefix(this.root, path) ?? Path.empty(), this);
		this.pending.set(path, request);
		this.queue.mutate((queue) => {
			queue.add(request);
		});
	}

	/** Withdraw only this pending request; a later answer cannot replace a newer one. */
	forget(path: Path.Valid, request: Request): void {
		if (this.pending.get(path) !== request) return;
		this.pending.delete(path);
		this.queue.mutate((queue) => {
			queue.delete(request);
		});
		this.rejected.delete(path);
		finishRequest(request);
	}

	accept(request: Request, front: broadcast.Consumer): void {
		const path = Path.join(this.root, request.path);
		if (this.closed.peek() !== undefined || this.pending.get(path) !== request) {
			front.close();
			return;
		}
		this.pending.delete(path);
		const existing = this.served.get(path);
		if (existing && existing.closed.peek() === undefined) {
			front.close();
			this.onChange(path);
			this.settled.update((n) => n + 1);
			return;
		}
		// A route claiming a prefix names no broadcast, so a path it serves on request has no
		// inventory to list.
		if (path !== this.prefix) hooks.stampUnlisted(front);
		this.served.set(path, front);
		void front.closed.then(() => {
			if (this.served.get(path) !== front) return;
			this.served.delete(path);
			this.onChange(path);
		});
		this.onChange(path);
		this.settled.update((n) => n + 1);
	}

	has(request: Request): boolean {
		return this.closed.peek() === undefined && this.pending.get(Path.join(this.root, request.path)) === request;
	}

	reject(request: Request, err: Error): void {
		const path = Path.join(this.root, request.path);
		if (this.pending.get(path) !== request) return;
		this.pending.delete(path);
		if (this.demanding.has(path)) this.rejected.set(path, err);
		this.onReject(path, err);
		this.settled.update((n) => n + 1);
	}

	/**
	 * A job's exact route just took `request`'s path under an identity of its own, so the claim
	 * never answers with it: that would hand requesters resolved under the claim's identity another
	 * stream. The request is refused instead, and its requesters resolve the path afresh: an
	 * unpinned one onto the job, a peer naming no identity once the job's announcement reaches
	 * it, and one pinned to the claim's identity is refused.
	 */
	release(request: Request): void {
		const path = Path.join(this.root, request.path);
		// Already forgotten when nothing else wanted it once the route landed.
		this.forget(path, request);
		this.onReject(path, unroutable());
		this.settled.update((n) => n + 1);
	}

	close(abort?: Error): void {
		if (this.closed.peek() !== undefined) return;
		this.closed.set(abort ?? unroutable());
		this.reset();
	}

	/**
	 * Release answers and the requests handlers hold when the publisher identity changes: a
	 * handler's late answer is for the old one, and the requesters ask the new one again.
	 */
	reset(): void {
		this.resets++;
		const queued = [...this.pending.values()];
		this.pending.clear();
		this.queue.mutate((queue) => {
			queue.clear();
		});
		for (const request of queued) {
			finishRequest(request);
		}
		const served = [...this.served];
		this.served.clear();
		for (const [path, front] of served) {
			front.close();
			this.onChange(path);
		}
		this.rejected.clear();
		this.demanding.clear();
		this.settled.update((n) => n + 1);
	}
}

interface Presented extends Advertised {
	/** See {@link Candidate.lost}. */
	readonly lost?: () => boolean;
}

/** What one announcement listing presents of the candidate table. */
interface ListingView {
	/** Where the absolute `path` presents, relative to the listing's root; undefined if nowhere. */
	key(path: Path.Valid): Path.Valid | undefined;
	/** Every path the listing presents. */
	all(): Map<Path.Valid, Presented>;
	/** What the listing presents now where the absolute `path` {@link key}s, undefined if nothing. */
	at(path: Path.Valid): Presented | undefined;
}

// Which routes a listing reports relative to each listed prefix: those at or beneath it, those
// that could serve it from above too (`covering`), or only those at or above it (`exact`).
type Reach = "beneath" | "both" | "above";

// Navigation belongs to relative references, resolved before publication.
function publishPath(path: Path.Valid): void {
	nameable(path);
	if (Path.parts(path).some((segment) => segment === "." || segment === "..")) {
		throw new Error("broadcast path contains a navigation segment");
	}
}

// A `*` stays out of every path while a prefix refuses one (so a pattern written where a
// prefix belongs fails loudly): a broadcast no listing can root at, and that pre-0.22
// subscribers read as a wildcard, is refused before it is published or watched.
function nameable(path: Path.Valid): void {
	if (path.includes("*")) throw new Error("path contains a `*`");
}

// A broadcast created through the origin: its producer, and the handle the origin routes.
interface Created {
	producer: broadcast.Producer;
	front: broadcast.Consumer;
	/** Its own path, when its handle is limited to exact paths: it shadows nothing beneath it. */
	only?: Exactly;
}

// End a created broadcast the origin no longer routes. Consumer handles never end a produced
// broadcast, so the origin closes its producer; tracks already subscribed keep serving.
function retire({ producer, front }: Created): void {
	front.close();
	producer.close();
}

/** Reactive backing state shared by origin producers and consumers. */
class OriginState {
	// Both tables decouple the application producing into the origin from the
	// connections serving or feeding it. Emptied once the origin closes, after which
	// `closed` refuses late writes.
	//
	// Created is what this endpoint publishes, keyed by exact path, announced or not.
	// Local is the announced subset, with its route in advertisedLocal: a broadcast
	// exists for nobody, here or at a peer, until it announces. Routes is the
	// advertisement table: prefixes a dynamic handle or a received session covers,
	// newest first. Local and routes stay separate so a session can never announce a
	// received entry back to a peer, which is what makes an origin shared by both
	// directions echo-free.
	created = new Map<Path.Valid, Created>();
	local = new Signal(new Map<Path.Valid, broadcast.Consumer>());
	advertisedLocal = new Signal(new Map<Path.Valid, WireRoute>());
	routes = new Signal(new Map<Path.Valid, RouteEntry[]>());

	// The candidate table announcement listings share, patched at each path a write {@link changed}
	// while a listing is open, so an announce costs its own path however many routes the origin
	// holds. The first write with no listing open drops it, so does the origin closing, and the
	// next listing rebuilds it; until then a new listing reuses it as it stands, still current.
	#snapshot: Map<Path.Valid, readonly Candidate[]> | undefined;
	// Each open listing's changed paths it has yet to present.
	#listings = new Set<Set<Path.Valid>>();

	/**
	 * Record that the candidates at `paths` changed. Every write to `local`, `advertisedLocal`,
	 * `routes`, or a filed entry's route calls this after the write, before its notification lands.
	 */
	changed(paths: Iterable<Path.Valid>): void {
		if (this.#listings.size === 0) {
			this.#snapshot = undefined;
			return;
		}
		for (const path of paths) {
			if (this.#snapshot) {
				const list = this.#candidatesAt(path);
				if (list.length > 0) this.#snapshot.set(path, list);
				else this.#snapshot.delete(path);
			}
			for (const pending of this.#listings) pending.add(path);
		}
	}

	/** Collect the paths {@link changed} from now on, for one listing, until the returned dispose. */
	listen(): [Set<Path.Valid>, Dispose] {
		const pending = new Set<Path.Valid>();
		this.#listings.add(pending);
		return [pending, () => this.#listings.delete(pending)];
	}

	/** Drop the candidate table along with the tables it reads, once the origin closes. */
	clearSnapshot(): void {
		this.#snapshot = undefined;
	}

	/** The candidate table, shared by announcement listings, current as of every {@link changed} write. */
	snapshot(): ReadonlyMap<Path.Valid, readonly Candidate[]> {
		this.#snapshot ??= this.candidates();
		return this.#snapshot;
	}

	/**
	 * Every advertisement per prefix, most preferred first, without the `skip`ped entries.
	 * Readers select after filtering by their scope, then drop what a higher epoch of the
	 * same identity supersedes (see {@link firstEligible}), so a route they cannot see never
	 * hides one they can.
	 */
	candidates(skip?: (entry: RouteEntry) => boolean): Map<Path.Valid, Candidate[]> {
		const out = new Map<Path.Valid, Candidate[]>();
		const routes = this.routes.peek();
		for (const path of routes.keys()) {
			const list = this.#candidatesAt(path, skip);
			if (list.length > 0) out.set(path, list);
		}
		for (const path of this.local.peek().keys()) {
			if (!routes.has(path)) out.set(path, this.#candidatesAt(path));
		}
		return out;
	}

	#candidatesAt(path: Path.Valid, skip?: (entry: RouteEntry) => boolean): Candidate[] {
		const list: Candidate[] = [];
		for (const entry of this.routes.peek().get(path) ?? []) {
			if (skip?.(entry)) continue;
			list.push({
				ref: entry.ref,
				route: entry.route.peek(),
				exact: false,
				only: entry.scope.exact && entry.scope,
				alone: entry.alone ? path : undefined,
				lost: () => entry.lost,
			});
		}
		const front = this.local.peek().get(path);
		if (front) {
			list.push({
				ref: front,
				route: this.advertisedLocal.peek().get(path) ?? WireRoute.default,
				exact: true,
				only: this.created.get(path)?.only,
			});
		}
		// Stable, so equal routes keep the table's newest-first order.
		if (list.length > 1) list.sort(compareCandidates);
		return list;
	}

	// Originated advertisements sessions should forward: exact-path announces plus
	// originated dynamics. Ref is the local front or the route entry, so a
	// republish diffs as retract-then-announce and a re-price as another active.
	// Undefined once the origin closes, which ends the sessions publishing it.
	originated = new Signal<Advertisements | undefined>(new Map());

	// Every open prefix route's server, advertised or not, so the origin's close ends each
	// handler loop even for a route that is hidden or withdrawn.
	servers = new Set<ServeState>();

	// Broadcasts materialized from a served route, keyed by exact path. Shared by every
	// request for the path so repeats reuse one accept; dropped (and closed) when the
	// providing route goes away or the last request releases it.
	materialized = new Map<
		Path.Valid,
		{
			entry: RouteEntry;
			front: broadcast.Consumer;
			identity?: Identity.Valid;
			epoch?: bigint;
			source: object;
			claim?: boolean;
		}
	>();

	// Paths consumers asked for without waiting for an announcement; attached sessions
	// answer them with blind subscriptions. Never announced: an answered request is assumed
	// present, not known live, so it must not read as an availability claim.
	requests = new Signal(new Map<Path.Valid, RequestSlot>());

	// Path-local wakeups for followers, which survive the end of a resolved identity.
	// A counter rather than the identity: the identity is a plain object, so two routes with
	// identical metadata compare equal, and a coalesced write could hide a takeover
	// or the origin closing. Watchers read the table and `closed` themselves when woken.
	watchers = new Map<Path.Valid, { users: number; version: Signal<number> }>();
	/** Whether each logical front's read payload tracks keep a standby; see {@link ProducerOptions.standby}. */
	standby = false;
	/**
	 * The requests standbys hold open through a route other than the one a path resolves to, by
	 * path and route, counted: neither {@link forget} nor {@link closeUnheld} lets them go.
	 */
	standbyHolds = new Map<Path.Valid, Map<RouteEntry, number>>();

	// Slots taken out of `requests` because another identity won their path, still open for
	// their handles. Nothing joins them, but they are refreshed with the table, so one ends
	// once its own identity stops serving, except retained answers from an in-place Restart.
	detached = new Map<Path.Valid, Set<RequestSlot>>();

	// An in-place Restart forgets served answers for future requests, but resolved handles
	// retain their old broadcast without participating in routing or same-identity failover.
	retained = new WeakSet<RequestSlot>();

	// How many sessions are attached, and how many of those support broadcast discovery.
	// What backs the public `discovery` getter.
	sessions = new Signal({ total: 0, discovery: 0 });

	// The prefixes whose initial announcements a session is still delivering, counted. An
	// announcement stream overlapping one has not synced yet.
	snapshots = new Signal(new Map<Path.Valid, number>());

	/** Hold an initial set in flight under the absolute `prefix` until the returned dispose. */
	addSnapshot(prefix: Path.Valid): Dispose {
		this.snapshots.mutate((counts) => {
			counts.set(prefix, (counts.get(prefix) ?? 0) + 1);
		});
		let landed = false;
		return () => {
			if (landed) return;
			landed = true;
			this.snapshots.mutate((counts) => {
				const count = (counts.get(prefix) ?? 0) - 1;
				if (count > 0) counts.set(prefix, count);
				else counts.delete(prefix);
			});
			this.settle(prefix);
		};
	}

	// The prefixes whose pending plain requests may have lost their last reason to wait.
	#unsettled = new Set<Path.Valid>();

	/**
	 * Recheck the pending plain requests under the absolute `prefix` once the current task
	 * settles, so a session releasing its initial set and downgrading reads as one step.
	 */
	settle(prefix: Path.Valid): void {
		if (this.#unsettled.size === 0) queueMicrotask(() => this.#settled());
		this.#unsettled.add(prefix);
	}

	#settled(): void {
		const requests = this.requests.peek();
		const visited = new Set<WatchNode>();
		for (const prefix of this.#unsettled) {
			// Every request watches its own path, so the watches beneath the prefix name exactly
			// the requests it can settle, without scanning the rest of the table.
			let node: WatchNode | undefined = this.#watches;
			for (const part of Path.parts(prefix)) node = node?.children.get(part);
			const stack = node ? [node] : [];
			for (let next = stack.pop(); next; next = stack.pop()) {
				if (visited.has(next)) continue;
				visited.add(next);
				// Children first: settling a request may prune its node.
				stack.push(...next.children.values());
				const slot = requests.get(next.path);
				if (slot) for (const absent of [...slot.absent]) absent();
				// A pinned slot waits detached.
				for (const other of [...(this.detached.get(next.path) ?? [])]) {
					for (const absent of [...other.absent]) absent();
				}
			}
		}
		this.#unsettled.clear();
	}

	/** Whether every attached session discovers and none owes an initial set covering `path`. */
	synced(path: Path.Valid): boolean {
		const { total, discovery } = this.sessions.peek();
		if (total === 0 || discovery < total) return false;
		const snapshots = this.snapshots.peek();
		for (const prefix of coveringPrefixes(path)) if (snapshots.has(prefix)) return false;
		return true;
	}

	// The literal heads readers are watching, counted, as a trie: announcement streams,
	// requests, and followers. Sessions ask their peer for announcements under the broadest of
	// these and nothing else, and hear each change to that covering set as it happens, so a
	// watch coming or going touches only its prefix and the watches directly above or below.
	#watches: WatchNode = { path: Path.empty(), children: new Map(), count: 0 };
	#interests = new Set<InterestListener>();

	/** Count `heads` as watched until the returned dispose runs. */
	watch(heads: readonly Path.Valid[]): Dispose {
		for (const head of heads) this.#watchOne(head);
		let released = false;
		return () => {
			if (released) return;
			released = true;
			for (const head of heads) this.#unwatchOne(head);
		};
	}

	#watchOne(head: Path.Valid): void {
		let node = this.#watches;
		for (const part of Path.parts(head)) {
			let child = node.children.get(part);
			if (!child) {
				child = { path: Path.join(node.path, part as Path.Valid), parent: node, children: new Map(), count: 0 };
				node.children.set(part, child);
			}
			node = child;
		}
		if (node.count++ > 0 || coveredAbove(node)) return;
		// Opened before the narrower ones it covers are released, so nothing retracts.
		this.#emit(node.path, true);
		for (const narrower of frontier(node)) this.#emit(narrower, false);
	}

	#unwatchOne(head: Path.Valid): void {
		let node: WatchNode | undefined = this.#watches;
		for (const part of Path.parts(head)) node = node?.children.get(part);
		if (!node || node.count === 0) throw new Error("unwatched prefix released");
		if (--node.count === 0 && !coveredAbove(node)) {
			for (const narrower of frontier(node)) this.#emit(narrower, true);
			this.#emit(node.path, false);
		}
		// Prune the segments nothing watches any more.
		while (node.parent && node.count === 0 && node.children.size === 0) {
			node.parent.children.delete(Path.parts(node.path).at(-1) ?? "");
			node = node.parent;
		}
	}

	#emit(prefix: Path.Valid, wanted: boolean): void {
		for (const listener of this.#interests) listener(prefix, wanted);
	}

	/**
	 * Hear every change to the covering set of watches, starting with each prefix in it now.
	 * Returns the unsubscribe.
	 */
	interests(listener: InterestListener): Dispose {
		this.#interests.add(listener);
		if (this.#watches.count > 0) listener(this.#watches.path, true);
		else for (const prefix of frontier(this.#watches)) listener(prefix, true);
		return () => this.#interests.delete(listener);
	}

	closed = new Once<Error | null>();

	/**
	 * Recompute what `path` resolves to, waking only the requests watching that path.
	 *
	 * A no-op for a path nobody requested, so the common case (publishing into a table
	 * nobody is asking about) costs a map lookup. Call after any write that could change
	 * the answer for a single path.
	 */
	refresh(path: Path.Valid): void {
		this.watchers.get(path)?.version.update((n) => n + 1);
		const slot = this.requests.peek().get(path);
		const detached = [...(this.detached.get(path) ?? [])];
		if (slot) this.reroute(path, slot);
		for (const other of detached) this.reroute(path, other);
		this.forget(path);
	}

	/** Release unanswered requests no wire waiter or local route still needs. */
	forget(path: Path.Valid): void {
		const slot = this.requests.peek().get(path);
		// An empty slot remains joinable until its deferred teardown removes it.
		const best = slot ? this.bestEntry(path) : undefined;
		const wanted = best && !this.localWins(path, best) ? best.server : undefined;
		const failovers = this.detached.get(path);
		// A claim filed at nested exact paths serves through one server from every filing, so a
		// hold on any filing keeps the server's pending request.
		const standbys = this.standbyHolds.get(path);
		let held: Set<ServeState | undefined> | undefined;
		for (const prefix of coveringPrefixes(path)) {
			for (const entry of this.routes.peek().get(prefix) ?? []) {
				const server = entry.server;
				const pending = server?.pending.get(path);
				if (!server || !pending || server.demanding.has(path) || server === wanted) continue;
				if (standbys && [...standbys.keys()].some((standby) => standby.server === server)) continue;
				if (failovers) {
					// Build once, only when pending work needs a failover ownership check.
					if (!held) {
						held = new Set();
						for (const slot of failovers) {
							if (slot.handles.size > 0 && slot.failover) held.add(slot.failover.server);
						}
					}
					if (held.has(server)) continue;
				}
				server.forget(path, pending);
			}
		}
	}

	/**
	 * Recompute what `slot` resolves to. A slot never moves to another publisher identity: while
	 * its own still serves and another wins `path`, it keeps what it resolved for the handles
	 * already on it and the next request resolves the winner on a slot of its own; once its own
	 * stops serving, it ends, except for an answer retained across an in-place Restart.
	 */
	reroute(path: Path.Valid, slot: RequestSlot): void {
		const before = slot.route.peek()?.source;
		this.#reroute(path, slot);
		// Only the same route still winning, with no takeover pending, is news for a read stranded
		// on it, as the Rust front unstrands only when the selected route is the serving one.
		const after = slot.route.peek();
		if (before === undefined || after?.source !== before || after.pending || slot.failover) return;
		for (const moved of [...slot.moved]) moved();
	}

	#reroute(path: Path.Valid, slot: RequestSlot): void {
		if (this.retained.has(slot)) return;
		const current = slot.route.peek();
		// A pinned slot follows its identity before it resolves; once resolved, the detached branch
		// passes its source along, so losing its identity's last route ends it even while parked.
		if (slot.pin !== undefined && !current?.source) {
			this.follow(path, slot, slot.pin, undefined);
			return;
		}
		// A detached slot follows its identity once resolved, parked or not.
		if (current?.source && this.detached.get(path)?.has(slot)) {
			this.follow(path, slot, current.identity, current.source);
			return;
		}
		if (current?.front && current.source) {
			if (!this.serves(path, current.source, current.identity, false)) {
				this.drop(path, slot, unroutable());
				return;
			}
			const next = this.identity(path);
			const held = { ref: current.source, route: { identity: current.identity } };
			if (next && !sameIdentity(held, next)) {
				this.retire(path, slot);
				return;
			}
			// Another epoch of the identity wins: the slot's handles move onto it once it answers, but
			// nobody joins them meanwhile, since an older epoch never stands in for a newer one.
			if (next && (next.route.epoch ?? 0n) !== (current.epoch ?? 0n)) {
				this.retire(path, slot);
				this.follow(path, slot, current.identity, current.source);
				return;
			}
		}
		slot.route.set(this.route(path, slot));
	}

	/**
	 * Keep `slot` on `identity` through its cheapest route, as Rust's lookup does whichever
	 * identity wins `path`: a local broadcast announced under it, else its best route, each serving
	 * the same bytes. A move to a route that has not answered yet keeps the front `source` gave
	 * until it does. Without a route a resolved slot ends, and an unresolved one waits, its handles
	 * ending once discovery syncs. Without an identity, nothing says another source serves the same
	 * bytes, so the slot stays on `source` until it stops serving.
	 */
	follow(
		path: Path.Valid,
		slot: RequestSlot,
		identity: Identity.Valid | undefined,
		source: object | undefined,
	): void {
		// A slot it follows records a pending takeover in `failover`, so one the slot was taken
		// out of the table with is stale.
		const current = slot.route.peek();
		if (current?.pending) slot.route.set({ ...current, pending: false });
		if (identity === undefined) {
			if (source && this.serves(path, source, identity, true)) return;
			this.drop(path, slot, unroutable());
			return;
		}
		// A broadcast of the identity above `path` shadows its broader routes, as in Rust's lookup.
		const skip: Skip = (claim, route) =>
			route.identity !== identity || (!(claim instanceof broadcast.Consumer) && !claim.server);
		const entry = this.bestEntry(path, skip);
		const local = this.local.peek().get(path);
		if (
			local &&
			this.advertisedLocal.peek().get(path)?.identity === identity &&
			this.localWins(path, entry, skip)
		) {
			slot.failover = undefined;
			if (source === local) return;
			this.retain(path, slot, undefined);
			const epoch = this.advertisedLocal.peek().get(path)?.epoch;
			slot.route.set({ front: local, identity, epoch, source: local, local: true });
			return;
		}
		if (!entry?.server) {
			slot.failover = undefined;
			if (source) this.drop(path, slot, unroutable());
			else slot.route.set(undefined);
			return;
		}
		if (entry.ref === source && current?.front !== undefined && current.front.closed.peek() === undefined) {
			// Already on the cheapest, still answering: a takeover still pending speaks for nobody.
			slot.failover = undefined;
			return;
		}
		// An application's claim refuses a path this origin publishes, rather than ask its
		// handler for another job or hand out an answer it held from before: see
		// {@link ServeState.publishes}.
		if (entry.server.publishes(path)) {
			slot.failover = undefined;
			for (const closed of slot.handles) refusedRequests.add(closed);
			this.drop(path, slot, unroutable());
			return;
		}
		const served = entry.server.served.get(path);
		if (!served || served.closed.peek() !== undefined) {
			// Held by the slot, so the pending request outlives a forget.
			slot.failover = entry;
			entry.server.enqueue(path);
			if (!source) slot.route.set({ identity });
			// Its answer closed: readers park on the identity until the route answers again.
			else if (current?.front?.closed.peek() !== undefined) {
				slot.route.set({ identity, epoch: current?.epoch, source });
			}
			return;
		}
		slot.failover = undefined;
		this.retain(path, slot, served);
		const { epoch, claimed } = entry.route.peek();
		slot.route.set({ front: served, identity, epoch, source: entry.ref, claim: claimed });
	}

	/**
	 * The routes a logical front of `identity` at `epoch` switches its tracks between at `path`,
	 * for their standbys, until the returned `close`; the returned `epoch` follows the front onto a
	 * newer epoch it serves. Routes are named by their entries' refs, the most specific claims first
	 * and then by rank. Mirrors the Rust front driver's alternates.
	 */
	alternates(
		path: Path.Valid,
		identity: Identity.Valid,
		epoch: bigint | undefined,
	): {
		alternates: Alternates;
		epoch: (next: bigint | undefined) => void;
		close: Dispose;
	} {
		let watch = this.watchers.get(path);
		if (!watch) {
			watch = { users: 0, version: new Signal(0) };
			this.watchers.set(path, watch);
		}
		watch.users++;
		const watched = watch;
		const entries = (): RouteEntry[] => {
			const ranked: { entry: RouteEntry; depth: number; route: WireRoute }[] = [];
			let depth = 0;
			for (const prefix of coveringPrefixes(path)) {
				for (const entry of this.routes.peek().get(prefix) ?? []) {
					const route = entry.route.peek();
					if (!entry.server || !admits(entry, path) || route.identity !== identity) continue;
					if ((route.epoch ?? 0n) !== (epoch ?? 0n)) continue;
					ranked.push({ entry, depth, route });
				}
				depth++;
			}
			ranked.sort((a, b) => a.depth - b.depth || compareRoutes(a.route, b.route));
			return ranked.map(({ entry }) => entry);
		};
		// A claim filed at nested exact paths is one route, however many of its filings admit the path.
		const refs = () => [...new Set(entries().map((entry) => entry.ref))];
		const routes = new Signal<readonly object[]>(refs());
		const update = () => {
			const next = refs();
			const current = routes.peek();
			if (next.length !== current.length || next.some((ref, index) => ref !== current[index]))
				routes.set(next, true);
		};
		const unsubscribe = watched.version.subscribe(update);
		let closed = false;
		return {
			epoch: (next) => {
				if ((next ?? 0n) === (epoch ?? 0n)) return;
				epoch = next;
				update();
			},
			alternates: {
				routes,
				request: (ref, signal) => {
					const entry = entries().find((candidate) => candidate.ref === ref);
					return entry ? this.#requestThrough(path, entry, signal) : Promise.resolve(undefined);
				},
			},
			close: () => {
				if (closed) return;
				closed = true;
				unsubscribe();
				if (--watched.users === 0 && this.watchers.get(path) === watched) this.watchers.delete(path);
			},
		};
	}

	/**
	 * Ask `entry`'s route for `path` whichever route the path resolves to, holding the request open
	 * until `signal` aborts: its broadcast, or undefined once it refuses, the route ends, or `signal`
	 * aborts first.
	 */
	async #requestThrough(
		path: Path.Valid,
		entry: RouteEntry,
		signal: AbortSignal,
	): Promise<broadcast.Consumer | undefined> {
		const server = entry.server;
		if (!server || signal.aborted) return undefined;
		let holds = this.standbyHolds.get(path);
		if (!holds) {
			holds = new Map();
			this.standbyHolds.set(path, holds);
		}
		holds.set(entry, (holds.get(entry) ?? 0) + 1);
		const release = () => {
			const held = this.standbyHolds.get(path);
			const count = (held?.get(entry) ?? 1) - 1;
			if (count > 0) {
				held?.set(entry, count);
				return;
			}
			held?.delete(entry);
			if (held?.size === 0) this.standbyHolds.delete(path);
			// Nothing else asking, the request is withdrawn, and an answer nothing else holds closes.
			this.forget(path);
			const served = server.served.get(path);
			if (served) this.closeUnheld(path, served);
		};
		if (signal.aborted) release();
		else signal.addEventListener("abort", release, { once: true });
		let wake = () => {};
		const woken = () => wake();
		signal.addEventListener("abort", woken, { once: true });
		try {
			return await this.#awaitServed(path, server, signal, (resolve) => {
				wake = resolve;
			});
		} finally {
			signal.removeEventListener("abort", woken);
		}
	}

	/** Wait for `server` to answer `path`; see {@link #requestThrough}. */
	async #awaitServed(
		path: Path.Valid,
		server: ServeState,
		signal: AbortSignal,
		onWake: (resolve: () => void) => void,
	): Promise<broadcast.Consumer | undefined> {
		for (;;) {
			if (signal.aborted || server.closed.peek() !== undefined) return undefined;
			const served = server.served.get(path);
			if (served && served.closed.peek() === undefined) return served;
			if (server.publishes(path)) return undefined;
			server.enqueue(path);
			if (!server.pending.has(path)) return undefined;
			// Settles on an answer, a refusal, or a reset; the abort and the route's end wake it too.
			const { promise, resolve } = Promise.withResolvers<void>();
			const dispose = server.settled.changed(() => resolve());
			onWake(resolve);
			await race([promise, server.closed]);
			dispose();
			if (signal.aborted) return undefined;
			const answered = server.served.get(path);
			if (answered && answered.closed.peek() === undefined) return answered;
			if (!server.pending.has(path)) return undefined;
		}
	}

	/**
	 * Make `front` the session answer `slot` holds, closing the one it held unless the cache or
	 * another detached slot shares it: a session serves one answer per path, so a pinned slot and
	 * the path's own requests can take the same one.
	 */
	retain(path: Path.Valid, slot: RequestSlot, front: broadcast.Consumer | undefined): void {
		const previous = slot.retired;
		slot.retired = front;
		if (previous && previous !== front) this.closeUnheld(path, previous);
	}

	/** Close a session answer nothing at `path` holds any more: neither the cache nor a detached slot. */
	closeUnheld(path: Path.Valid, front: broadcast.Consumer): void {
		if (this.materialized.get(path)?.front === front) return;
		for (const entry of this.standbyHolds.get(path)?.keys() ?? [])
			if (entry.server?.served.get(path) === front) return;
		for (const slot of this.detached.get(path) ?? []) if (slot.retired === front) return;
		front.close();
	}

	/**
	 * Whether the identity `source` served under `identity` still serves `path`. Under an
	 * identity any route of it does, unless `exact` asks for `source` itself; without one only
	 * `source` does, since nothing says another serves the same bytes.
	 */
	serves(path: Path.Valid, source: object, identity: Identity.Valid | undefined, exact: boolean): boolean {
		const matches = (candidate: object) => candidate === source || (!exact && identity !== undefined);
		const local = this.local.peek().get(path);
		const advertised = this.advertisedLocal.peek().get(path);
		if (local && advertised && advertised.identity === identity && matches(local)) return true;
		for (const [prefix, entries] of this.routes.peek()) {
			if (!Path.hasPrefix(prefix, path)) continue;
			for (const entry of entries) {
				if (!entry.server || !admits(entry, path) || entry.route.peek().identity !== identity) continue;
				if (matches(entry.ref)) return true;
			}
		}
		return false;
	}

	/** The publisher identity a request for `path` resolves through, when one serves it. */
	identity(path: Path.Valid): Served | undefined {
		const entry = this.bestEntry(path);
		const local = this.local.peek().get(path);
		if (local && this.localWins(path, entry)) {
			const advertised = this.advertisedLocal.peek().get(path);
			return { ref: local, route: { identity: advertised?.identity, epoch: advertised?.epoch } };
		}
		if (!entry?.server) return undefined;
		return { ref: entry.ref, route: entry.route.peek() };
	}

	/**
	 * Take `slot` out of the table with what it resolved: its handles stay on that identity
	 * until they close, and nothing joins it again.
	 */
	retire(path: Path.Valid, slot: RequestSlot): void {
		this.requests.mutate((map) => {
			if (map.get(path) === slot) map.delete(path);
		});
		let detached = this.detached.get(path);
		if (!detached) {
			detached = new Set();
			this.detached.set(path, detached);
		}
		detached.add(slot);
		const cached = this.materialized.get(path);
		if (cached && cached.front === slot.route.peek()?.front) {
			this.materialized.delete(path);
			slot.retired = cached.front;
		}
	}

	/** Preserve this route's resolved answers before its server resets for another identity. */
	restart(entry: RouteEntry): void {
		for (const path of entry.server?.served.keys() ?? []) {
			const joined = this.requests.peek().get(path);
			const slots = [...(this.detached.get(path) ?? [])];
			if (joined) slots.push(joined);
			for (const slot of slots) {
				const current = slot.route.peek();
				if (
					!current?.front ||
					current.front.closed.peek() !== undefined ||
					current.source !== entry.ref ||
					this.retained.has(slot)
				)
					continue;
				this.retire(path, slot);
				// reset() releases the server's front; retain a separate owner even when no
				// request has read active yet and therefore no per-request clone exists.
				slot.retired = current.front.clone();
				slot.failover = undefined;
				this.retained.add(slot);
			}
		}
	}

	/** Whether a plain request needs the non-discovery session's blind answer. */
	blind(slot: RequestSlot): boolean {
		if (slot.blind === 0) return false;
		const { total, discovery } = this.sessions.peek();
		return discovery < total;
	}

	/**
	 * `entry` refused `path` with `err`: the request ends with `err`, even while another
	 * source serves, since asking the next candidate would turn one refusal into a request
	 * per candidate.
	 */
	refuse(path: Path.Valid, entry: RouteEntry, err: Error): void {
		// A detached slot failing over to this route ends with its answer.
		for (const other of [...(this.detached.get(path) ?? [])]) {
			if (other.failover === entry) {
				for (const closed of other.handles) refusedRequests.add(closed);
				this.drop(path, other, err);
			}
		}
		const slot = this.requests.peek().get(path);
		if (!slot) return;
		// Only the route the request is waiting on speaks for it; one superseded by another
		// route or a local broadcast has a moot answer. Not for a handle pinned to the refusing
		// claim's identity while this origin publishes the path, though: that claim refuses every
		// request for the path (see ServeState.publishes), so it would refuse the handle's own.
		if (this.bestEntry(path) !== entry || this.localWins(path, entry)) {
			if (!entry.server?.publishes(path)) return;
			const refused = entry.route.peek().identity;
			for (const pinned of [...slot.pinned]) if (pinned.identity === refused) pinned.refuse(err);
			return;
		}
		for (const closed of slot.handles) refusedRequests.add(closed);
		this.drop(path, slot, err);
	}

	/** End `slot` with `err`, wherever it is held: it leaves the table and every handle closes. */
	drop(path: Path.Valid, slot: RequestSlot, err: Error): void {
		const joined = this.requests.peek().get(path) === slot;
		if (joined) {
			this.requests.mutate((map) => {
				map.delete(path);
			});
		}
		this.detach(path, slot);
		slot.failover = undefined;
		slot.answer?.close();
		slot.answer = undefined;
		slot.route.set(undefined);
		if (joined) this.releaseMaterialized(path);
		this.forget(path);
		for (const closed of slot.handles) closed.set(err);
		slot.handles.clear();
	}

	/** Forget a detached slot, releasing the front it took. */
	detach(path: Path.Valid, slot: RequestSlot): void {
		const detached = this.detached.get(path);
		if (!detached?.delete(slot)) return;
		if (detached.size === 0) this.detached.delete(path);
		this.retain(path, slot, undefined);
	}

	/**
	 * Recompute every open request covered by `prefix`, after a route was inserted or
	 * removed there: a route covers many paths, so a single-path refresh is not enough.
	 * Every materialized broadcast belongs to an open request, so rerouting them also
	 * releases a retracted route's session subscription even when nothing reads it again.
	 */
	refreshPrefix(prefix: Path.Valid): void {
		for (const [path, watch] of this.watchers) if (Path.hasPrefix(prefix, path)) watch.version.update((n) => n + 1);
		const detached = [...this.detached].map(([path, slots]) => [path, [...slots]] as const);
		for (const [path, slot] of [...this.requests.peek()]) {
			if (Path.hasPrefix(prefix, path)) this.reroute(path, slot);
		}
		for (const [path, slots] of detached) {
			if (!Path.hasPrefix(prefix, path)) continue;
			for (const slot of slots) this.reroute(path, slot);
		}
		for (const path of this.requests.peek().keys()) if (Path.hasPrefix(prefix, path)) this.forget(path);
		// Read again: a slot rerouting may have retired into it, releasing what it waited on.
		for (const path of this.detached.keys()) if (Path.hasPrefix(prefix, path)) this.forget(path);
	}

	/**
	 * Recompute `path` and every request beneath it, after a broadcast there changed: as a claim
	 * on its subtree it can shadow or supersede what those resolve to. Found through the watch
	 * trie, which holds every request's path, so a publish costs its own subtree rather than a
	 * scan of every open request.
	 */
	refreshBeneath(path: Path.Valid): void {
		this.refresh(path);
		let node: WatchNode | undefined = this.#watches;
		for (const part of Path.parts(path)) node = node?.children.get(part);
		if (!node) return;
		// Collected first: a reroute can end a request, which prunes the trie.
		const beneath: Path.Valid[] = [];
		const stack = [...node.children.values()];
		for (let next = stack.pop(); next; next = stack.pop()) {
			if (next.count > 0) beneath.push(next.path);
			stack.push(...next.children.values());
		}
		for (const covered of beneath) this.refresh(covered);
	}

	/** Rebuild the publisher-facing originated table after an advertisement write. */
	rebuildOriginated(): void {
		if (this.closed.peek() !== undefined) {
			this.originated.set(undefined);
			return;
		}
		// A local broadcast and an originated dynamic at one path compete on cost, as they do for requests.
		this.originated.set(this.candidates(received));
	}

	/**
	 * Release the materialized broadcast for `path`, once its last request is gone: the
	 * cache exists to share one session subscription between requests, not to outlive
	 * them.
	 */
	releaseMaterialized(path: Path.Valid): void {
		const cached = this.materialized.get(path);
		if (!cached) return;
		this.materialized.delete(path);
		this.closeUnheld(path, cached.front);
	}

	/**
	 * The best route entry among the most specific claims covering `path`, ignoring skipped ones.
	 * An announced local broadcast published above `path` is one of those claims: it serves only
	 * its own path, so a tier-mate that serves `path` outranks it, but it still supersedes an older
	 * epoch of its identity and shadows broader claims, and undefined means it won. One published
	 * through {@link Producer.scopeExact} is no claim on what lies beneath it at all. The local
	 * broadcast at `path` itself competes through {@link localWins}. Mirrors
	 * `RouteTable::best_route` in rs/moq-net.
	 */
	bestEntry(path: Path.Valid, skip?: Skip): RouteEntry | undefined {
		const routes = this.routes.peek();
		const local = this.local.peek();
		const advertised = this.advertisedLocal.peek();
		const filed: Filed<RouteEntry | broadcast.Consumer>[] = [];
		const exact = Path.parts(path).length;
		let depth = exact;
		for (const prefix of coveringPrefixes(path)) {
			let order = 0;
			for (const entry of routes.get(prefix) ?? []) {
				const route = entry.route.peek();
				if (!admits(entry, path) || skip?.(entry, route)) continue;
				filed.push({
					prefix,
					depth,
					order: order++,
					arrival: arrival(entry.ref),
					candidate: entry,
					route,
				});
			}
			// One from a handle limited to exact paths claims nothing beneath its own, as in Rust's
			// `RouteEntry::authorizes`.
			const front = depth < exact && !this.created.get(prefix)?.only ? local.get(prefix) : undefined;
			const route = front && advertised.get(prefix);
			if (front && route && !skip?.(front, route))
				filed.push({ prefix, depth, order, arrival: arrival(front), candidate: front, route });
			depth--;
		}
		const own = local.has(path) ? advertised.get(path) : undefined;
		const best = bestOfTier(path, filed, {
			others: (specificity) => (own && specificity === exact ? [own] : []),
			serves: (entry) => !(entry.candidate instanceof broadcast.Consumer),
		})?.candidate;
		return best instanceof broadcast.Consumer ? undefined : best;
	}

	/**
	 * Whether the announced local broadcast at `path` wins over `entry`, the best route a
	 * session or dynamic handle announced there. They compare as any two routes do: an
	 * identified route strictly cheaper than the local one wins, and the local broadcast wins a
	 * tie. A route at a shorter prefix never competes, since the most specific prefix wins
	 * outright. A higher epoch of the local broadcast's identity at the path supersedes it, among
	 * the routes `skip` leaves, which must be what `entry` was chosen from. False when nothing is
	 * announced locally at `path`.
	 */
	localWins(path: Path.Valid, entry: RouteEntry | undefined, skip?: Skip): boolean {
		const local = this.advertisedLocal.peek().get(path);
		if (!local || !this.local.peek().has(path)) return false;
		if (!entry || !this.routes.peek().get(path)?.includes(entry)) return true;
		const remote = entry.route.peek();
		// A broadcast exactly here shadows every broader claim shown here, whatever its epoch or
		// cost: the best claim is that broad only when each one is.
		if ((remote.above ?? 0n) > 0n) return true;
		// Within one identity only the higher epoch is eligible, however cheap the other is, so
		// any route at the path the request could take supersedes the local broadcast, not only
		// the best one.
		const rivals = (this.routes.peek().get(path) ?? [])
			.filter((candidate) => candidate.scope.matches(path))
			.map((candidate) => [candidate, candidate.route.peek()] as const)
			.filter(([candidate, rival]) => !(skip?.(candidate, rival) ?? false))
			.map(([, rival]) => rival)
			// A broader claim shown here competes with nothing the local broadcast competes with.
			.filter((rival) => (rival.above ?? 0n) === 0n);
		if (superseded(local, rivals)) return false;
		if (superseded(remote, [local])) return true;
		return compareRoutes(local, remote) <= 0;
	}

	/**
	 * Whether a claim of `identity` serving `path` refuses a new request pinned to it, because
	 * this origin publishes the path under another identity (see {@link publishes}).
	 */
	refuses(path: Path.Valid, identity: Identity.Valid): boolean {
		const skip: Skip = (claim, route) =>
			route.identity !== identity || (!(claim instanceof broadcast.Consumer) && !claim.server);
		return this.bestEntry(path, skip)?.server?.publishes(path) ?? false;
	}

	/**
	 * Whether an announced local broadcast of another identity than `identity` wins `path`, so a
	 * request reaching a claim of `identity` for it can only be pinned to that identity. Another
	 * epoch of `identity` continues its stream, so it does not count. Mirrors the Rust `publishes`.
	 */
	publishes(path: Path.Valid, identity: Identity.Valid | undefined): boolean {
		const local = this.advertisedLocal.peek().get(path);
		if (!local || local.identity === identity) return false;
		return this.localWins(path, this.bestEntry(path));
	}

	/**
	 * What `path` resolves to: an announced local publish, a broadcast materialized from
	 * the best covering route, or the blind answer.
	 *
	 * Materialization is lazy and cached per path: the first request under a route opens
	 * the providing session's subscription and repeats share it. A better route is made
	 * before the old one breaks: the current front keeps serving until the new route
	 * answers (then swaps) or refuses (then the request ends). A retracted route swaps at once.
	 */
	route(path: Path.Valid, slot: Pick<RequestSlot, "answer">): Resolution | undefined {
		const entry = this.bestEntry(path);
		const local = this.local.peek().get(path);
		if (local && this.localWins(path, entry)) {
			// Nothing reads a remote front the local broadcast replaced, so close its session subscription.
			this.releaseMaterialized(path);
			const advertised = this.advertisedLocal.peek().get(path);
			return {
				front: local,
				identity: advertised?.identity,
				epoch: advertised?.epoch,
				source: local,
				local: true,
			};
		}

		let cached = this.materialized.get(path);
		if (cached && cached.front.closed.peek() !== undefined) {
			this.materialized.delete(path);
			cached = undefined;
		}
		const identity = entry?.route.peek().identity;
		const epoch = entry?.route.peek().epoch;
		if (cached && cached.entry === entry && cached.identity === identity && cached.epoch === epoch) return cached;
		if (!entry?.server) {
			this.releaseMaterialized(path);
			return slot.answer ? { front: slot.answer } : undefined;
		}

		const served = entry.server.served.get(path);
		if (served && served.closed.peek() === undefined) {
			const claim = entry.route.peek().claimed;
			const resolution = { entry, front: served, identity, epoch, source: entry.ref, claim };
			this.materialized.set(path, resolution);
			if (cached && cached.front !== served) this.closeUnheld(path, cached.front);
			return resolution;
		}

		entry.server.enqueue(path);
		// The same identity and epoch over another route: the old front serves until the new one
		// answers. An older epoch never stands in for a newer one.
		const kept = cached?.identity === identity && (cached?.epoch ?? 0n) === (epoch ?? 0n) ? cached : undefined;
		return {
			front: kept?.front,
			identity,
			epoch: kept?.epoch,
			source: kept?.source,
			claim: kept?.claim,
			pending: true,
		};
	}
}

/**
 * The read side of an origin, borrowed: resolve broadcasts by path and watch what is
 * available, without publishing into it or owning its lifecycle.
 *
 * Code that only reads an origin should accept this type. {@link Consumer} implements it
 * and {@link Table} extends it, so `producer.consume()`, a borrowed table, and a structural
 * equivalent all fit.
 *
 * @public
 */
export interface Reader {
	/** Settles once the origin closes; see {@link Consumer.closed}. */
	readonly closed: GetPromise<Error | null>;

	/** Whether every attached session announces into the table; see {@link Consumer.discovery}. */
	readonly discovery: Getter<boolean | undefined>;

	/** Resolve one publisher identity at `path`; see {@link Consumer.request}. */
	request(path: Path.Valid, options?: RequestOptions): Requesting;

	/** Follow `path` across publisher identities; see {@link Consumer.follow}. */
	follow(path: Path.Valid, options?: FollowOptions): Following;

	/** The available broadcasts at or beneath `prefix`, as a live stream; see {@link Consumer.announced}. */
	announced(prefix?: Path.Valid, options?: Announce.Options): Announce.Consumer;
}

/**
 * A non-owning handle on an origin: publish into it and read it, without its lifecycle.
 *
 * What a shared connection lends out. {@link Producer} implements it, so code that is
 * handed an origin rather than owning one should accept this type: closing the origin
 * stays the owner's alone, and a borrower cannot express it. A borrower that only reads
 * should accept {@link Reader} instead, so `producer.consume()` fits too.
 *
 * @public
 */
export interface Table extends Reader {
	/** Create a route at exactly `path`, owning a new broadcast; see {@link Producer.route}. */
	route(path: Path.Valid, options?: RouteOptions): Route;

	/** Claim `prefix`, yielding the requests beneath it; see {@link Producer.claim}. */
	claim(prefix: Path.Valid, options?: RouteOptions): Claim;
}

/**
 * How an application advertises a {@link Route} or {@link Claim}: its visibility at creation,
 * its price, its credential, and, rarely, a stable identity.
 *
 * The default announces at once, at cost 0, under the session's scope, serving a fresh random
 * identity minted when the route or claim is created.
 */
export interface RouteOptions {
	/**
	 * Create the route hidden: it exists for nobody until it announces. For a
	 * publisher that fills its catalog first, or answers a negotiation, before readers may find it.
	 */
	hidden?: boolean;
	/**
	 * What pulling content via this route costs: lower wins among routes covering the same
	 * prefix and anonymity. A publisher prices content it already produces at zero, and content
	 * it would have to start producing on demand higher.
	 */
	cost?: Cost;
	/**
	 * The credential the advertising request carries, from `auth.add()`. Only a session built
	 * on the handle that issued it presents it, as the token on its moq-transport
	 * PUBLISH_NAMESPACE; every other session advertises the route under its own scope.
	 */
	auth?: Credential;
	/**
	 * Serve this stable identity `id` at `epoch`, in place of a freshly minted one.
	 *
	 * Only for a publisher that continues the identity's key space across restarts,
	 * announcing a higher `epoch` each time, such as a counter persisted on disk. Readers
	 * stitch every route of one identity together, so a publisher that restarts its group
	 * keys under an old identity splices unrelated groups into their tracks. The highest
	 * epoch wins over every older one of the identity, cheaper or not. Naming an identity grants
	 * nothing: publishing still needs the path's grant.
	 */
	identity?: { id: Identity.Valid; epoch: bigint };
}

/** Options for a new {@link Producer}. */
export interface ProducerOptions {
	/**
	 * Whether a track read here watches a second route to the same broadcast and moves to it once
	 * its own stalls: off (the default) or on. Mirrors the Rust `origin::Config::standby`.
	 *
	 * On, each track a reader here subscribes to for its payload holds a metadata-only
	 * subscription, a standby, on the next-best route to the same broadcast identity. When a frame
	 * the standby reported is still missing from the route the track reads after the readers'
	 * budget (the widest max age they ask, or 2 s), that track alone moves to the standby's route,
	 * resuming from its first missing frame, and the route it left serves it again only once that
	 * one stops. This recovers a route that died without a close before the transport's idle
	 * timeout, and one whose session stays up while its media stalls. A standby about doubles a
	 * track's subscription state and sends its headers down a second path: a node on links that
	 * stall turns it on, a CDN tier leaves it off. Off, it costs nothing. Only a route that carries
	 * the broadcast's identity (moq-lite-07) can be a standby. A reader that only fetches groups, or
	 * only asks a track's info, gets no standby.
	 */
	standby?: boolean;
}

/** Options for resolving one publisher identity with {@link Consumer.request}. */
export interface RequestOptions {
	/** Refuse a different publisher identity, including an asynchronous answer or a retry. */
	identity?: Identity.Valid;
}

/** Options for following a broadcast path with {@link Consumer.follow}. */
export interface FollowOptions {
	/** Follow only this publisher identity, waiting for it to return across gaps. */
	identity?: Identity.Valid;
}

// Route constructors, assigned in the classes' static blocks so no class exposes one.
let makeRoute: (broadcast: broadcast.Producer, control: RouteControl) => Route;
let makeClaim: (control: RouteControl, requested: () => AsyncIterableIterator<Request>) => Claim;
let exactRoute: (producer: Producer, path: Path.Valid, options: RouteOptions, request: Request) => Route;

/**
 * The write side of an origin: route broadcasts into it by path and advertise them.
 *
 * Independent of any connection. A connection given this origin (via its `publish` option)
 * announces and serves the table's originated advertisements for as long as the session
 * lasts; the broadcasts themselves live until their producer closes or {@link close} tears
 * the origin down. A reconnecting session re-announces the table on each attach, so
 * advertisements made while offline surface on the next connection.
 *
 * Create a {@link route} at a path and fill its broadcast; create it hidden and
 * {@link Route.announce} it once its first tracks exist, since nobody can see or reach a hidden
 * route. To publish broadcasts on demand instead, {@link claim} a prefix and answer the
 * requests beneath it.
 *
 * @public
 */
export class Producer implements Table {
	#state = new OriginState();
	#scope = Scope.all;
	#priority = 0;
	#requests?: Getter<ReadonlyMap<Path.Valid, RequestSlot>>;

	// Set on a derived handle, which borrows the origin: what it registered, so its close
	// releases only that. The owner has none, since its close ends the whole origin.
	#borrowed?: { releases: Set<Dispose>; closed: boolean };

	// The reader backing the passthroughs, so holding a Producer never requires the
	// consume().x() stutter for everyday reads. One object, so `discovery` keeps its
	// identity across reads.
	#reader = makeConsumer(this.#state, this.#scope);

	static {
		exactRoute = (producer, path, options, request) => producer.#exact(path, options, request);
		hooks.alternateRoutes = (producer, path, identity, epoch) => {
			const alternates = producer.#state.alternates(path, identity, epoch);
			const routes = alternates.alternates.routes.peek();
			alternates.close();
			return routes;
		};
	}

	/** An origin; see {@link ProducerOptions}. */
	constructor(options: ProducerOptions = {}) {
		this.#state.standby = options.standby ?? false;
		const thisProducer = this;
		registerWire(this, {
			receive: (prefix, route) => this.#receive(prefix, route),
			interests: (listener) => {
				if (this.#borrowed?.closed) return () => {};
				// What the listener currently wants, so a derived handle's close can retract it
				// and its session stops asking the peer for announcements nothing will land.
				const wants = new Map<Path.Valid, number>();
				const unlisten = this.#state.interests((absolute, wanted) => {
					for (const prefix of this.#scope.interests(absolute)) {
						const count = (wants.get(prefix) ?? 0) + (wanted ? 1 : -1);
						if (count > 0) wants.set(prefix, count);
						else wants.delete(prefix);
						listener(prefix, wanted);
					}
				});
				return this.#hold(() => {
					unlisten();
					for (const [prefix, count] of wants) for (let i = 0; i < count; i++) listener(prefix, false);
				});
			},
			// A peer's route holding a `*`, or one that overflows the path bounds once rooted, is
			// skipped: `receive` would refuse it (see `nameable`), and that throw would end
			// discovery for the whole session.
			accepts: (prefix) => {
				if (prefix.includes("*")) return false;
				const path = Path.tryJoin(this.#scope.root, prefix);
				// The wire still counts escaped `/`s, which `receive` checks when it encodes the path.
				return path !== undefined && Path.check(path) === undefined && this.#scope.overlaps(path);
			},
			attach: (discovery) => this.#attach(discovery),
			snapshot: (prefix) =>
				this.#borrowed?.closed ? () => {} : this.#hold(this.#state.addSnapshot(this.#scope.prefix(prefix))),
			get requests() {
				if (thisProducer.#scope === Scope.all) return thisProducer.#state.requests;
				thisProducer.#requests ??= new Derived([thisProducer.#state.requests], (requests) =>
					thisProducer.#scope.projectPaths(requests),
				);
				return thisProducer.#requests;
			},
			changed: () => this.#changed(),
			blind: (slot) => this.#state.blind(slot as RequestSlot),
			answer: (path, front) => this.#answer(this.#scope.path(path), front),
			routes: (path) => wireOf(this.#reader).routes(path),
			get priority() {
				return thisProducer.#priority;
			},
		});
	}

	/**
	 * Narrow this handle to `prefixes` beneath `root`, presenting paths relative to that root.
	 * Each prefix covers its whole subtree. The result borrows the origin; see {@link close}.
	 */
	scope(root: Path.Valid, prefixes: Path.Prefixes): Producer {
		if (this.#borrowed?.closed) throw new Error("origin handle is closed");
		return this.#derive(this.#scope.narrow(root, prefixes), this.#priority);
	}

	/**
	 * Narrow this handle to exactly `paths` beneath `root`, presenting paths relative to that root:
	 * each path itself, but nothing beneath it unless that is in `paths` too. As {@link scope}, but a
	 * broadcast beneath one of the paths is neither published, read, nor discovered through the
	 * result; what a session asks its peer about still names each path as a prefix. The result
	 * borrows the origin; see {@link close}.
	 *
	 * A claim through the result is announced at each exact path at or beneath its prefix. What a
	 * peer announces through the result is filed at its own prefix when that is one of the exact
	 * paths, since it may be a broadcast that serves nothing deeper, and otherwise at each exact
	 * path beneath it. A plain listing for a reader limited to a deeper exact path, such as
	 * `room/a/b` beneath a peer's claim on `room`, then shows nothing, though its request is
	 * served; a covering listing shows the claim.
	 *
	 * A moq-lite-07 peer is not told a claim through the result for now: it would read the claim
	 * as serving every path beneath the exact paths, and the claim cannot carry the limit yet. Its
	 * moq-lite-06 and moq-transport peers are, and a broadcast through the result is told on every
	 * version.
	 */
	scopeExact(root: Path.Valid, paths: Iterable<Path.Valid>): Producer {
		if (this.#borrowed?.closed) throw new Error("origin handle is closed");
		return this.#derive(this.#scope.narrowExact(root, paths), this.#priority);
	}

	/**
	 * Rank the link a session given this handle as its `consume` origin lands its routes
	 * through: higher wins, and every handle starts at the neutral 0. An integer from -128 to 127.
	 *
	 * Only an identity's newest epoch is eligible, but among eligible routes priority decides
	 * before cost, so links to different operators rank by this instead of comparing their
	 * prices. On moq-lite-07 a route ranks by the lowest priority of any link on its path. The
	 * result borrows the origin, as {@link scope}'s does, and its own derived handles keep its
	 * priority.
	 */
	withPriority(priority: number): Producer {
		if (this.#borrowed?.closed) throw new Error("origin handle is closed");
		if (!Number.isInteger(priority) || priority < -128 || priority > 127) {
			throw new RangeError("origin priority must be an integer from -128 to 127");
		}
		return this.#derive(this.#scope, priority);
	}

	#derive(scope: Scope, priority: number): Producer {
		const producer = new Producer();
		producer.#state = this.#state;
		producer.#scope = scope;
		producer.#priority = priority;
		producer.#reader = makeConsumer(this.#state, scope);
		producer.#borrowed = { releases: new Set(), closed: false };
		return producer;
	}

	/**
	 * Settles once the origin closes: `null` on a clean close, or the abort {@link Error}.
	 * Peek it synchronously (`undefined` while open), observe it reactively, or `await` it.
	 */
	get closed(): GetPromise<Error | null> {
		return this.#state.closed;
	}

	/**
	 * Create a route at exactly `path`, owning a new broadcast to fill.
	 *
	 * This is how local content enters an origin. Fill the broadcast through
	 * {@link Route.broadcast}. The route serves a fresh random identity, minted here and kept
	 * for its lifetime, across {@link Route.withdraw} and {@link Route.announce}, since its
	 * keys continue: a new route is a new stream that never splices into an old one. A
	 * publisher that continues one key space across restarts may name a stable identity
	 * instead ({@link RouteOptions.identity}).
	 *
	 * Announced at once unless created {@link RouteOptions.hidden | hidden}. A hidden route
	 * exists for nobody until {@link Route.announce}: announce streams skip it and a request
	 * for its path finds nothing, on this origin exactly as at a peer. Create it hidden when
	 * the tracks a subscriber needs first, such as a catalog, are not there yet. To serve paths
	 * on demand without publishing each one, use {@link claim}.
	 *
	 * Closing the route retracts it and closes its broadcast, and so does closing the
	 * broadcast. Creating a path again supersedes the previous route: the origin retracts it
	 * and closes its broadcast, and tracks already subscribed keep serving until they end. At
	 * the same identity, a local broadcast competes on cost and wins ties.
	 */
	route(path: Path.Valid, options: RouteOptions = {}): Route {
		return this.#exact(path, options);
	}

	/** An exact route at `path`, answering `request` on its first announce when it is a job's. */
	#exact(path: Path.Valid, options: RouteOptions, request?: Request): Route {
		path = this.#scope.path(path);
		if (this.#borrowed?.closed) throw new Error("origin handle is closed");
		publishPath(path);
		if (this.#state.closed.peek() !== undefined) throw new Error("origin is closed");
		const created = this.#state.created;
		// Normalized first, so a bad cost throws before anything is created.
		let info = WireRoute.normalize({
			identity: options.identity?.id ?? Identity.random(),
			epoch: options.identity?.epoch ?? 0n,
			cost: options.cost,
			auth: options.auth,
		});
		// A job at its claim's own prefix ranks in the claim's tier, cost first: priced above the
		// claim, it would lose its path to the claim, which would ask for another job.
		const claim = request && jobServer(request).prefix === path ? jobServer(request) : undefined;
		if (claim?.exceeds(info.cost)) {
			rejectJob(request as Request, unroutable());
			throw unroutable();
		}

		const producer = new broadcast.Producer();
		hooks.stampPath(producer, path);
		const front = producer.consume();
		const announced = () => this.#state.local.peek().get(path) === front;
		const retract = () => this.#retractExact(path, front);
		const only = this.#scope.exact && {
			admits: (at: Path.Valid) => at === path,
			reaches: (prefix: Path.Valid) => Path.hasPrefix(prefix, path),
			some: (prefix: Path.Valid, test: (at: Path.Valid) => boolean) => Path.hasPrefix(prefix, path) && test(path),
		};
		const entry = { producer, front, only };
		const previous = created.get(path);
		created.set(path, entry);
		if (previous) {
			this.#retractExact(path, previous.front);
			retire(previous);
		}

		// The request a job's route releases when it first announces.
		let pending = request;
		const priced = () => (announced() ? info.cost : undefined);
		claim?.jobs.add(priced);
		// Drop the route when its broadcast closes, unless a recreate already replaced it: a
		// stale broadcast closing must not unpublish the live one. Clearing `created` also stops
		// a later announce. A job's unanswered request can never be answered now.
		const release = this.#hold(() => {
			stop();
			retract();
			claim?.jobs.delete(priced);
			if (created.get(path) === entry) created.delete(path);
			retire(entry);
			const job = pending;
			pending = undefined;
			if (job) rejectJob(job, unroutable());
		});
		// Synchronous, so a request made right after the broadcast closes finds it gone.
		const stop = hooks.onClosed(producer, release);

		const announce = () => {
			if (producer.closed.peek() !== undefined) throw new Error("broadcast is closed");
			const job = pending;
			if (!job) {
				if (claim?.exceeds(info.cost)) throw unroutable();
				this.#advertiseExact(path, front, info);
				return;
			}
			pending = undefined;
			try {
				// A request released meanwhile can never be answered, so this route never announces.
				if (!jobPending(job) || claim?.exceeds(info.cost)) throw unroutable();
				this.#advertiseExact(path, front, info);
			} catch (err) {
				release();
				rejectJob(job, err instanceof Error ? err : new Error(String(err)));
				throw err;
			}
			// After the route lands, so a requester the release sends back resolves the path onto it.
			releaseJob(job);
		};
		const change = (next: WireRoute) => {
			if (producer.closed.peek() !== undefined) throw new Error("broadcast is closed");
			if (this.#state.closed.peek() !== undefined) throw new Error("origin is closed");
			if (next.cost !== info.cost && claim?.exceeds(next.cost)) throw unroutable();
			info = next;
			if (announced()) this.#advertiseExact(path, front, info);
		};

		const route = makeRoute(producer, {
			identity: () => info.identity as Identity.Valid,
			announce,
			withdraw: retract,
			announced,
			change: (update) => change(WireRoute.normalize({ ...info, ...update })),
			close: release,
			end: release,
			info: () => (announced() ? this.#state.advertisedLocal.peek().get(path) : undefined),
			update: (next) => {
				const named = WireRoute.normalize(next);
				// Refused before it is kept, so a refused price never lingers for a later change.
				if (claim?.exceeds(named.cost)) throw unroutable();
				info = named.identity === undefined ? { ...named, identity: info.identity, epoch: info.epoch } : named;
				announce();
			},
		});
		if (!options.hidden) announce();
		return route;
	}

	#advertiseExact(path: Path.Valid, front: broadcast.Consumer, route: WireRoute): void {
		if (this.#state.closed.peek() !== undefined) throw new Error("origin is closed");
		if (this.#state.created.get(path)?.front !== front) throw new Error("broadcast is closed");
		// Both maps move together, so every reader sees the broadcast and its route at once.
		this.#state.local.mutate((broadcasts) => {
			broadcasts.set(path, front);
		});
		this.#state.advertisedLocal.mutate((advertised) => {
			advertised.set(path, route);
		});
		this.#state.changed([path]);
		this.#state.rebuildOriginated();
		this.#state.refreshBeneath(path);
	}

	#retractExact(path: Path.Valid, front: broadcast.Consumer): void {
		if (this.#state.local.peek().get(path) !== front) return;
		this.#state.local.mutate((broadcasts) => {
			broadcasts.delete(path);
		});
		this.#state.advertisedLocal.mutate((advertised) => {
			advertised.delete(path);
		});
		this.#state.changed([path]);
		this.#state.rebuildOriginated();
		this.#state.refreshBeneath(path);
	}

	/**
	 * Claim `prefix`, yielding the requests beneath it.
	 *
	 * A route is always a prefix on the wire: a claim covers `prefix` and every path beneath it
	 * (the empty prefix claims every path). A service that only serves some of them advertises
	 * the covering prefix and rejects the rest as they are requested; consumers filter
	 * announced paths locally. The claim is priced, credentialed and shown like an exact
	 * route, and forwarded by sessions while it is visible.
	 *
	 * A consumer resolving a path under it that no announced local broadcast wins is handed to
	 * {@link Claim.requested} as a {@link Request}: answer it by serving a broadcast already held
	 * ({@link Request.serve}), under this claim's identity, or by creating the path's own exact
	 * route ({@link Request.route}), a job. The claim keeps its identity, minted unless
	 * {@link RouteOptions.identity} names one, for as long as it lives: each job's exact route
	 * carries its own, so a job that ends and restarts is a new stream at its path without
	 * touching the claim or its other paths. A publisher that knows its broadcasts creates each
	 * one's exact {@link route} instead, so subscribers can enumerate them.
	 */
	claim(prefix: Path.Valid, options: RouteOptions = {}): Claim {
		const info = WireRoute.normalize({
			identity: options.identity?.id,
			epoch: options.identity?.epoch,
			cost: options.cost,
			auth: options.auth,
		});
		return this.#serving(prefix, info, true, true, !options.hidden);
	}

	/**
	 * Land a route a peer announced, taken as given. Not originated, so a session never announces it
	 * back.
	 */
	#receive(prefix: Path.Valid, route?: Partial<WireRoute>): Claim {
		return this.#serving(prefix, WireRoute.normalize(route), false, false, true);
	}

	#serving(prefix: Path.Valid, route: WireRoute, originated: boolean, publishes: boolean, visible: boolean): Claim {
		prefix = this.#scope.prefix(prefix);
		// A route that names no identity serves one of its own.
		if (route.identity === undefined) route = { ...route, identity: Identity.random(), epoch: 0n };
		publishPath(prefix);
		const server = new ServeState(this.#scope.root, prefix);
		server.onChange = (path) => this.#state.refresh(path);
		if (publishes) server.publishes = (path) => this.#state.publishes(path, current.identity);
		// Filed where the scope lets it serve whole subtrees, each place as many segments above
		// its path as the claim is broader: one claim, with one ref and one server.
		const ref = {};
		let current = route;
		const lowered = (route: WireRoute, below: bigint): WireRoute =>
			below === 0n ? route : { ...route, above: (route.above ?? 0n) + below };
		const filed = this.#scope.filed(prefix, originated).map(([at, below]) => {
			const entry: RouteEntry = {
				ref,
				scope: this.#scope,
				route: new Signal(lowered(route, below)),
				originated,
				server,
				lost: false,
				alone: this.#scope.exact !== undefined && (originated || below > 0n),
			};
			return { at, below, entry };
		});
		if (filed.length === 0) throw new Error("prefix is outside the origin scope");
		const filings = filed.map(({ at }) => at);
		const byPath = new Map(filed.map((filing) => [filing.at, filing]));
		server.onReject = (path, err) => {
			// Exact paths nest, and a request resolves through the deepest filing covering it.
			for (const prefix of coveringPrefixes(path)) {
				const place = byPath.get(prefix);
				if (place) return this.#state.refuse(path, place.entry, err);
			}
		};
		const refresh = () => {
			this.#state.rebuildOriginated();
			for (const { at } of filed) this.#state.refreshPrefix(at);
		};

		let inserted = false;
		let ended = false;
		// Closing the origin drops the whole table without visiting each route, so a route
		// still marked inserted learns of it here, matching an exact route's "origin is closed".
		const open = () => {
			if (ended) throw new Error("claim is closed");
			if (this.#state.closed.peek() === undefined) return;
			inserted = false;
			throw new Error("origin is closed");
		};
		// Only a claim filed at its own prefix shares a tier with a job there.
		const own = filed.some(({ below }) => below === 0n);
		server.cost = () => (own && inserted && this.#state.closed.peek() === undefined ? current.cost : undefined);
		const insert = () => {
			open();
			if (inserted) return;
			if (own && server.undercuts(current.cost)) throw unroutable();
			this.#state.routes.mutate((routes) => {
				for (const { at, entry } of filed) {
					const entries = routes.get(at);
					if (entries) entries.unshift(entry);
					else routes.set(at, [entry]);
				}
			});
			this.#state.changed(filings);
			// Newest at each filing, so newest across them too, as Rust files a new entry each time.
			receive(ref);
			inserted = true;
			refresh();
		};
		// Take the entries out of the table, then end (or renew) the server before the requests
		// beneath them reroute, so none of them resolves through an answer it already gave.
		const remove = (server: () => void) => {
			if (inserted) {
				inserted = false;
				this.#state.routes.mutate((routes) => {
					for (const { at, entry } of filed) {
						const entries = routes.get(at);
						if (!entries) continue;
						const index = entries.indexOf(entry);
						if (index < 0) continue;
						entries.splice(index, 1);
						if (entries.length === 0) routes.delete(at);
					}
				});
				this.#state.changed(filings);
			}
			server();
			refresh();
		};
		// A received route torn down by any path (its handle, or the scoped handle it came through)
		// was lost with its session; only its announcer ending it on the wire withdraws it.
		let lost = !originated;
		const release = this.#hold(() => {
			if (!ended) for (const { entry } of filed) entry.lost = lost;
			ended = true;
			this.#state.servers.delete(server);
			remove(() => server.close());
		});
		// A route made after its origin (or this handle) closed is born retracted.
		if (this.#borrowed?.closed || this.#state.closed.peek() !== undefined) {
			ended = true;
			server.close();
		} else {
			this.#state.servers.add(server);
			if (visible) insert();
		}

		const update = (next: WireRoute) => {
			open();
			const previous = current.identity;
			const restart = inserted && previous !== next.identity;
			const renewed = previous !== next.identity || (current.epoch ?? 0n) !== (next.epoch ?? 0n);
			current = next;
			for (const { below, entry } of filed) {
				if (restart) this.#state.restart(entry);
				entry.route.set(lowered(next, below));
			}
			if (previous !== next.identity) server.reset();
			if (!inserted) return;
			// A claim is new when it restarts, so it moves to the newest place and yields a tie
			// it held to one that kept its identity (see compareTie), at each filing and across them.
			if (renewed) receive(ref);
			this.#state.routes.mutate((routes) => {
				if (!renewed) return;
				for (const { at, entry } of filed) {
					const entries = routes.get(at);
					const index = entries?.indexOf(entry) ?? -1;
					if (!entries || index <= 0) continue;
					entries.splice(index, 1);
					entries.unshift(entry);
				}
			});
			this.#state.changed(filings);
			refresh();
		};

		const publisher = publishes ? this : undefined;
		return makeClaim(
			{
				identity: () => current.identity as Identity.Valid,
				announce: insert,
				withdraw: () => {
					if (ended || !inserted) return;
					remove(() => server.reset());
				},
				announced: () => inserted && this.#state.closed.peek() === undefined,
				change: (changed) => {
					const next = WireRoute.normalize({ ...current, ...changed });
					if (own && next.cost !== current.cost && server.undercuts(next.cost)) throw unroutable();
					update(next);
				},
				close: release,
				end: () => {
					lost = false;
					release();
				},
				info: () => (inserted && this.#state.closed.peek() === undefined ? current : undefined),
				update: (next) => {
					// A route naming no identity keeps the one it serves.
					const named = WireRoute.normalize(next);
					update(
						named.identity === undefined
							? { ...named, identity: current.identity, epoch: current.epoch }
							: named,
					);
					insert();
				},
			},
			() => serveRequests(server, publisher),
		);
	}

	/**
	 * Register an attached session, counting it toward the `discovery` state. Returns the
	 * detach; call it exactly once when the session dies.
	 */
	#attach(discovery: boolean): Dispose {
		if (this.#borrowed?.closed) return () => {};
		this.#sessions(1, discovery);
		return this.#hold(() => this.#sessions(-1, discovery));
	}

	#sessions(delta: number, discovery: boolean): void {
		this.#state.sessions.update(({ total, discovery: d }) => ({
			total: total + delta,
			discovery: d + (discovery ? delta : 0),
		}));
		// Losing a session without discovery can leave every pending request synced.
		this.#state.settle(Path.empty());
	}

	// Run `release` once, at the first of its own call or this derived handle's close, so a
	// borrower's close withdraws what it registered. The owner's close tears down everything.
	#hold(release: Dispose): Dispose {
		const borrowed = this.#borrowed;
		let done = false;
		const held = () => {
			if (done) return;
			done = true;
			borrowed?.releases.delete(held);
			release();
		};
		borrowed?.releases.add(held);
		return held;
	}

	/**
	 * Resolves once anything a serving session scans changes: the open requests, either
	 * side of the routing table, or the attached sessions that decide which requests are blind.
	 */
	#changed(): GetPromise<unknown> {
		return Signal.race(
			this.#state.requests,
			this.#state.local,
			this.#state.routes,
			this.#state.advertisedLocal,
			this.#state.sessions,
		);
	}

	/**
	 * Provide `front` as the answer for the open request on `path`, taking ownership of it.
	 *
	 * Returns undefined (releasing the front) when the request is gone or already answered;
	 * first session in wins, and a loser must stay eligible to answer later. The returned
	 * withdraw releases the front and, if it was the standing answer, vacates the slot and
	 * wakes the other serving loops so a standby session answers immediately; call it when
	 * the session dies.
	 */
	#answer(path: Path.Valid, front: broadcast.Consumer): Dispose | undefined {
		const slot = this.#state.requests.peek().get(path);
		if (!slot || slot.answer !== undefined || this.#borrowed?.closed) {
			front.close();
			return undefined;
		}
		slot.answer = front;
		this.#state.refresh(path);

		return this.#hold(() => {
			if (slot.answer === front) {
				// A request the answer resolved ends with its session: the next session is another
				// publisher identity, since nothing (no identity) says it serves the same bytes.
				if (slot.route.peek()?.front === front) {
					this.#state.drop(path, slot, unroutable());
				} else {
					slot.answer = undefined;
					this.#state.refresh(path);
					// The route signal only reaches this path's requesters; poke the map so every
					// serving loop re-scans and one of them re-answers.
					this.#state.requests.mutate(() => {});
				}
			}
			front.close();
		});
	}

	/** A read handle for this origin, the side a connection's `publish` option borrows. */
	consume(): Consumer {
		return makeConsumer(this.#state, this.#scope);
	}

	/** Whether every attached session announces into the table; see {@link Consumer.discovery}. */
	get discovery(): Getter<boolean | undefined> {
		return this.#reader.discovery;
	}

	/** Resolve one publisher identity at `path`; see {@link Consumer.request}. */
	request(path: Path.Valid, options?: RequestOptions): Requesting {
		return this.#reader.request(path, options);
	}

	/** Follow `path` across publisher identities; see {@link Consumer.follow}. */
	follow(path: Path.Valid, options?: FollowOptions): Following {
		return this.#reader.follow(path, options);
	}

	/** The available broadcasts at or beneath `prefix`, as a live stream; see {@link Consumer.announced}. */
	announced(prefix?: Path.Valid, options?: Announce.Options): Announce.Consumer {
		return this.#reader.announced(prefix, options);
	}

	/** Every route change at or beneath `prefix`; see {@link Consumer.routes}. @internal */
	routes(prefix?: Path.Valid, options?: Announce.Options): announce.Routes {
		return this.#reader.routes(prefix, options);
	}

	/**
	 * Close the origin, every broadcast it still routes, and its announcement streams. Idempotent.
	 *
	 * A handle from {@link scope} borrows the origin: closing it
	 * withdraws only the broadcasts, routes, and sessions (with their answers) registered
	 * through it and refuses new ones, ignoring `abort`. Only the handle made with `new Producer()` closes the origin.
	 */
	close(abort?: Error) {
		const borrowed = this.#borrowed;
		if (borrowed) {
			if (borrowed.closed) return;
			borrowed.closed = true;
			for (const release of [...borrowed.releases]) release();
			borrowed.releases.clear();
			return;
		}
		if (this.#state.closed.peek() !== undefined) return;
		this.#state.closed.set(abort ?? null);
		for (const watch of this.#state.watchers.values()) watch.version.update((n) => n + 1);
		// Cleared before the broadcasts close, so each route's synchronous retraction finds
		// nothing left to rebuild rather than rebuilding the table once per route.
		const created = this.#state.created;
		this.#state.created = new Map();
		this.#state.local.update(() => new Map());
		this.#state.advertisedLocal.update(() => new Map());
		for (const entry of created.values()) retire(entry);
		this.#state.routes.update((routes) => {
			for (const entries of routes.values()) {
				for (const entry of entries) entry.server?.close(abort);
			}
			return new Map();
		});
		this.#state.clearSnapshot();
		// A hidden or withdrawn prefix route is out of the table but its handler still waits.
		for (const server of this.#state.servers) server.close(abort);
		this.#state.servers.clear();
		this.#state.originated.update(() => undefined);
		// Materialized broadcasts are handles we opened; release them.
		for (const cached of this.#state.materialized.values()) {
			cached.front.close();
		}
		this.#state.materialized.clear();
		// Every open request ends with the origin, pending or resolved, so an await never hangs.
		const ended: RequestSlot[] = [];
		this.#state.requests.update((requests) => {
			for (const slot of requests.values()) {
				slot.answer?.close();
				slot.answer = undefined;
				slot.route.set(undefined);
				ended.push(slot);
			}
			return new Map();
		});
		for (const [path, slots] of [...this.#state.detached]) {
			for (const slot of slots) {
				this.#state.detach(path, slot);
				slot.route.set(undefined);
				ended.push(slot);
			}
		}
		for (const slot of ended) {
			for (const closed of slot.handles) if (closed.peek() === undefined) closed.set(abort ?? null);
		}
	}
}

// Constructs a Consumer from within this module without exposing a public constructor
// that would leak the unexported OriginState. Assigned in the class's static block.
let makeConsumer: (state: OriginState, scope: Scope) => Consumer;

// Same for Requesting and Following: a public constructor would let a caller forge a handle that no origin
// ever registered, whose lifecycle guarantees are then false. `@internal` alone would not
// stop it, since the declaration emit keeps the constructor.
let makeRequesting: (
	path: Path.Valid,
	active: Getter<broadcast.Consumer | undefined>,
	closed: Once<Error | null>,
	dispose: Dispose,
) => Requesting;

let makeFollowing: (
	path: Path.Valid,
	active: Getter<broadcast.Consumer | undefined>,
	closed: Once<Error | null>,
	dispose: Dispose,
) => Following;

let makeRequest: (path: Path.Valid, server: ServeState) => Request;
let finishRequest: (request: Request) => void;
let setRequestPublisher: (request: Request, publisher: Producer | undefined) => void;
let jobPending: (request: Request) => boolean;
let releaseJob: (request: Request) => void;
let rejectJob: (request: Request, err: Error) => void;
let jobServer: (request: Request) => ServeState;

/**
 * An owned request for one publisher identity at a broadcast path; see {@link Consumer.request}.
 *
 * Await {@link broadcast} for the broadcast, as Rust awaits `request(path)`; read {@link active} and
 * {@link closed} to follow it reactively instead. The handle is not itself awaitable, so an
 * `await` or an async return never takes the broadcast out from under the request that owns it.
 *
 * ```ts
 * const request = origin.request(Path.from("room"));
 * const broadcast = await request.broadcast();
 * ```
 *
 * @public
 */
export class Requesting {
	/** The requested path. */
	readonly path: Path.Valid;

	/**
	 * The accepted broadcast, or undefined while the request is pending.
	 * Another route of the same identity taking over keeps
	 * this handle: its tracks resume on that route from the first group each reader lacks.
	 * Closing this handle affects only this request.
	 */
	readonly active: Getter<broadcast.Consumer | undefined>;

	/**
	 * Settles on refusal, origin shutdown, explicit close, or the accepted identity ending.
	 * Fails `Unroutable` while pending once discovery syncs without a route for it.
	 */
	readonly closed: GetPromise<Error | null>;

	#dispose: Dispose;
	#disposed = false;
	#answer?: Promise<broadcast.Consumer>;

	private constructor(
		path: Path.Valid,
		active: Getter<broadcast.Consumer | undefined>,
		closed: GetPromise<Error | null>,
		dispose: Dispose,
	) {
		this.path = path;
		this.active = active;
		this.closed = closed;
		this.#dispose = dispose;
	}

	static {
		makeRequesting = (path, active, closed, dispose) => new Requesting(path, active, closed, dispose);
	}

	/**
	 * Resolves with the broadcast once {@link active} holds one. Rejects with the error
	 * {@link closed} carries if the request ends first, such as `Unroutable`, or with a
	 * `StreamCode.Cancel` error if it closed cleanly: this handle or its origin was closed. The
	 * answer is fixed by the first call, and every later call gets the same one. The request
	 * still owns the broadcast, so close the request, not only the broadcast, when done.
	 */
	broadcast(): Promise<broadcast.Consumer> {
		this.#answer ??= answer(this.active, this.closed);
		return this.#answer;
	}

	/** Withdraw the request. The path stays routed for any other open request. Idempotent. */
	close(): void {
		if (this.#disposed) return;
		this.#disposed = true;
		this.#dispose();
	}
}

// The first of `active` holding a broadcast or `closed` settling, as a promise.
function answer(
	active: Getter<broadcast.Consumer | undefined>,
	closed: GetPromise<Error | null>,
): Promise<broadcast.Consumer> {
	return new Promise((resolve, reject) => {
		let done = false;
		const stops: Dispose[] = [];
		const check = () => {
			if (done) return;
			const ended = closed.peek();
			const value = ended === undefined ? active.peek() : undefined;
			if (ended === undefined && !value) return;
			done = true;
			for (const stop of stops) stop();
			if (value) resolve(value);
			else reject(ended ?? new StreamError(StreamCode.Cancel, { message: "request closed" }));
		};
		check();
		if (!done) stops.push(active.subscribe(check), closed.subscribe(check));
	});
}

/**
 * An owned follower of the publisher identities announced at a broadcast path; see {@link Consumer.follow}.
 *
 * @public
 */
export class Following {
	/** The followed path. */
	readonly path: Path.Valid;

	/**
	 * The current announced broadcast, or undefined between publisher identities.
	 * Moves to each new identity, or waits for the pinned identity when one was requested.
	 * Another route of the same identity keeps this handle and resumes its tracks.
	 * Closing this handle affects only this follower.
	 */
	readonly active: Getter<broadcast.Consumer | undefined>;

	/**
	 * Settles on refusal, origin shutdown, or explicit close.
	 * Waits through gaps in announcements for a later start, even when pinned to an identity.
	 */
	readonly closed: GetPromise<Error | null>;

	#dispose: Dispose;
	#disposed = false;

	private constructor(
		path: Path.Valid,
		active: Getter<broadcast.Consumer | undefined>,
		closed: GetPromise<Error | null>,
		dispose: Dispose,
	) {
		this.path = path;
		this.active = active;
		this.closed = closed;
		this.#dispose = dispose;
	}

	static {
		makeFollowing = (path, active, closed, dispose) => new Following(path, active, closed, dispose);
	}

	/** Withdraw the follower. The path stays routed for any other open request. Idempotent. */
	close(): void {
		if (this.#disposed) return;
		this.#disposed = true;
		this.#dispose();
	}
}

/**
 * The read side of an origin: resolve broadcasts by path and watch what is available.
 *
 * Obtain one from {@link Producer.consume}. Pass it to a connection's `publish` option to
 * serve the origin's local broadcasts to that peer; read it directly to consume anything
 * the origin routes, locally published or discovered by a session.
 *
 * @public
 */
export class Consumer implements Reader {
	#state: OriginState;
	#scope: Scope;

	private constructor(state: OriginState, scope: Scope) {
		this.#state = state;
		this.#scope = scope;
		// True only when every attached session announces. One session that cannot means the
		// table is an incomplete picture, so a consumer gated on it has to keep its blind
		// fallback: the paths only that session carries never reach the table at all.
		this.#discovery = new Derived([state.sessions], ({ total, discovery }) =>
			total === 0 ? undefined : discovery === total,
		);
		registerWire(this, {
			routes: (path) => this.#routes(scope.path(path)),
			advertised:
				scope === Scope.all
					? state.originated
					: new Derived([state.originated], (routes) => scope.projectRoutes(routes)),
			local: (path, identity) => this.#local(scope.path(path), identity),
			demand: (path, identity, signal) => this.#demand(scope.path(path), identity, signal),
			covers: (prefix: Path.Valid) => scope.covers(prefix),
			shows: (prefix: Path.Valid, advertised?: Advertised) => {
				if (!scope.shows(prefix)) return false;
				if (!advertised?.only) return true;
				const at = Path.tryJoin(scope.root, prefix);
				return at !== undefined && scope.shares(at, advertised.only, advertised.alone);
			},
			allowed: scope.allowed?.rebase(scope.root),
			root: scope.root,
		});
	}

	static {
		makeConsumer = (state, scope) => new Consumer(state, scope);
	}

	/** Settles once the origin closes; see {@link Producer.closed}. */
	get closed(): GetPromise<Error | null> {
		return this.#state.closed;
	}

	/**
	 * Whether the announcement table sees everything the attached sessions can serve.
	 *
	 * Undefined while no session is attached (nothing is known yet), true when every attached
	 * session announces into the table, and false as soon as one does not, where
	 * {@link announced} cannot be complete and consumers should {@link request} paths instead
	 * of waiting. One blind session among several is still false: the paths only it carries
	 * never reach the table, so a consumer that trusted the gate would never see them.
	 */
	get discovery(): Getter<boolean | undefined> {
		return this.#discovery;
	}

	// Derived per access rather than cached: a lightweight mapped view over the session
	// counts, avoiding a Computed's lifecycle.
	readonly #discovery: Getter<boolean | undefined>;

	/**
	 * Whether the table routes `path`, by an announced local publish or an announced
	 * route covering it.
	 *
	 * Availability, not a handle: {@link request} is the only way to consume by path. A
	 * request on a routed path resolves to that route and never to a blind answer, which is
	 * why a serving session leaves it alone.
	 */
	#routes(path: Path.Valid): boolean {
		if (this.#state.local.peek().has(path)) return true;
		return this.#state.bestEntry(path) !== undefined;
	}

	/**
	 * Resolve one publisher identity serving `path`, pinned to `identity` when given.
	 *
	 * The request owns discovery of its path until closed and retries route churn while
	 * pending. It fails `Unroutable` once at least one session is attached and every
	 * session's discovery has synced without a route for it, and can use a session without
	 * discovery instead. With no session attached, such as between reconnects, it waits. Once resolved it keeps
	 * that identity, ending when the identity stops serving. Use {@link follow} to move on
	 * to the next one. Await the handle for the broadcast, or the error ending it first.
	 *
	 * A job's exact route ({@link Request.route}) carries its own identity. On this origin, a
	 * request waiting on the job's claim resolves onto the job once its route announces. Through
	 * a peer's claim, the request resolves the claim's broadcast instead, which is reset once the
	 * job's route announces: read an on-demand job across a session with {@link follow}.
	 */
	request(path: Path.Valid, options: RequestOptions = {}): Requesting {
		return this.#resolve(path, options.identity, false);
	}

	/**
	 * Follow `path` across publisher identities, pinned to `identity` when given.
	 *
	 * `active` moves to each identity announced at the path, clears between them, and never
	 * closes on a gap: a pinned follower waits for its identity to return. Owns discovery of
	 * its path until closed. Requires discovery: a session without it never serves a follower.
	 * A selected handler's refusal or the origin closing ends it.
	 */
	follow(path: Path.Valid, options: FollowOptions = {}): Following {
		const identity = options.identity;
		const absolute = this.#scope.path(path);
		nameable(absolute);
		let watch = this.#state.watchers.get(absolute);
		if (!watch) {
			watch = { users: 0, version: new Signal(0) };
			this.#state.watchers.set(absolute, watch);
		}
		watch.users++;
		const watched = watch;
		let unwatch: Dispose = () => {};
		let previous = this.#state.identity(absolute);
		const active = new Signal<broadcast.Consumer | undefined>(undefined);
		const closed = new Once<Error | null>();
		let current: Requesting | undefined;
		let subscriptions: Dispose[] = [];
		let disposed = false;
		const release = () => {
			for (const stop of subscriptions) stop();
			subscriptions = [];
			current?.close();
			current = undefined;
		};
		const finish = (error: Error | null) => {
			if (disposed) return;
			disposed = true;
			unwatch();
			if (--watched.users === 0) this.#state.watchers.delete(absolute);
			release();
			active.set(undefined);
			closed.set(error);
		};
		const ended = (error: Error | null | undefined, request: Requesting | undefined = current) => {
			if (!error) return;
			// Provenance survives a coalesced end/start, even when both routes serve one identity.
			if (
				error instanceof StreamError &&
				error.code === StreamCode.Unroutable &&
				request &&
				!refusedRequests.has(request.closed)
			) {
				active.set(undefined);
				return;
			}
			finish(error);
		};
		const replace = (next?: Requesting) => {
			if (disposed) {
				next?.close();
				return;
			}
			const value = next?.active.peek();
			if (
				next &&
				current?.closed.peek() === undefined &&
				value &&
				value.closed === current?.active.peek()?.closed &&
				value.identity === current.active.peek()?.identity
			) {
				next.close();
				return;
			}
			release();
			current = next;
			active.set(value);
			if (!next) return;
			subscriptions.push(
				next.active.subscribe((value) => {
					active.set(value);
				}),
			);
			subscriptions.push(next.closed.subscribe((error) => ended(error, next)));
			ended(next.closed.peek(), next);
		};
		try {
			replace(this.#resolve(path, identity, true));
		} catch (error) {
			finish(error instanceof Error ? error : new Error(String(error)));
			throw error;
		}
		const changed = () => {
			const shutdown = this.#state.closed.peek();
			if (shutdown !== undefined) {
				finish(shutdown);
				return;
			}
			// A refusal landing in the same turn as this wakeup is final; never retry past it.
			ended(current?.closed.peek());
			if (disposed) return;
			const next = this.#state.identity(absolute);
			const had = previous !== undefined;
			const same = previous && next && sameIdentity(previous, next);
			previous = next;
			if (!next) {
				if (had) replace(this.#resolve(path, identity, true));
			} else if (!same || !current || current.closed.peek() !== undefined)
				replace(this.#resolve(path, identity, true));
		};
		if (!disposed) {
			unwatch = watched.version.subscribe(changed);
			changed();
		}

		return makeFollowing(path, active, closed, () => finish(null));
	}

	// One resolution of `path`. A follower's (`announced`) takes only an announced front and
	// never reports absence: {@link follow} retries it on the next identity instead.
	#resolve(path: Path.Valid, identity: Identity.Valid | undefined, announced: boolean): Requesting {
		const relative = path;
		path = this.#scope.path(path);
		nameable(path);
		const requests = this.#state.requests.peek();
		if (this.#state.closed.peek() !== undefined) {
			// Closed origin: a request that can never resolve ends at once.
			const closed = new Once<Error | null>();
			closed.set(this.#state.closed.peek() ?? null);
			return makeRequesting(relative, new Signal<broadcast.Consumer | undefined>(undefined), closed, () => {});
		}

		// A pin naming another identity than the winner follows that identity's own routes, on a
		// slot shared only by requests pinned to it, rather than filter the winner afterward.
		const pin =
			identity !== undefined && this.#state.identity(path)?.route.identity !== identity ? identity : undefined;
		let fresh: RequestSlot | undefined;
		// A claim refusing the pin hands a new handle no answer it held from before.
		const refused = pin !== undefined && this.#state.refuses(path, pin);
		let slot =
			pin === undefined
				? requests.get(path)
				: [...(this.#state.detached.get(path) ?? [])].find(
						(other) =>
							other.pin === pin && !refused && !this.#state.retained.has(other) && !outdated(other),
					);
		if (!slot && pin !== undefined) {
			const created: RequestSlot = {
				blind: 0,
				handles: new Set(),
				absent: new Set(),
				moved: new Set(),
				pinned: new Set(),
				route: new Signal<Resolution | undefined>(undefined),
				pin,
			};
			slot = created;
			let detached = this.#state.detached.get(path);
			if (!detached) {
				detached = new Set();
				this.#state.detached.set(path, detached);
			}
			detached.add(created);
			// Followed once this handle is on it, below, since following can refuse it at once.
			fresh = created;
		} else if (!slot) {
			// Seeded through the constructor, so a path the table already routes resolves on the
			// first read. It must not go through a silent set: that still captures the pre-seed
			// value as the baseline the next change is compared against, and never flushes to
			// clear it, so a seeded route retracting to undefined would look like no change and
			// notify nobody.
			const created: RequestSlot = {
				blind: 0,
				handles: new Set(),
				absent: new Set(),
				moved: new Set(),
				pinned: new Set(),
				route: new Signal(this.#state.route(path, {})),
			};
			slot = created;
			this.#state.requests.mutate((map) => {
				map.set(path, created);
			});
		}
		const closed = new Once<Error | null>();
		slot.handles.add(closed);
		// Counted, not subscribed: serving sessions decide blindness from the live discovery state.
		if (!announced) slot.blind += 1;
		// Resolution owns discovery from the first ask, not just after a route arrives.
		const unwatch = this.#state.watch([path]);
		this.#state.requests.mutate(() => {});

		// Hand out a handle of the request's own rather than the table's. Closing a consumer
		// closes the broadcast once it was the last one, and the table often holds the only
		// other handle, so lending its front out means an ordinary close() by one requester
		// can unpublish the path for everybody else.
		const taken = slot;

		// Memoized on the route's ref: the same front resolving again returns the handle
		// we already made, and only a real swap clones a new one (cloning before closing the
		// old, so a broadcast that both routes share never briefly loses its last handle).
		// Under a carried identity the handle is a logical front instead: another route of it
		// serves the same stream, so the front re-sources its tracks and the handle stays.
		let released = false;
		let source: Resolution | undefined;
		let handle: broadcast.Consumer | undefined;
		let logical: Front | undefined;
		// Stops following the routes the logical front's standbys watch.
		let closeAlternates: Dispose = () => {};
		// Moves those routes onto a newer epoch of the identity the logical front serves.
		let alternatesEpoch: (epoch: bigint | undefined) => void = () => {};
		// Whether another identity than the one the handle reads wins the path, judged over every
		// route the origin holds: a claim's refusal is then final. Mirrors the Rust `superseded`.
		const superseded = () => {
			const winner = this.#state.identity(path)?.route.identity;
			return winner !== undefined && winner !== source?.identity;
		};
		const own = (resolution: Resolution | undefined): broadcast.Consumer | undefined => {
			if (released) return undefined;
			// A follower takes only a front something announced; a blind answer is for plain handles.
			const offered = announced && !resolution?.source ? undefined : resolution?.front;
			const front = identity === undefined || resolution?.identity === identity ? offered : undefined;
			const carried = resolution?.identity !== undefined && !Identity.isMinted(resolution.identity);
			if (logical && source?.identity !== undefined && resolution?.identity === source.identity) {
				// Between routes of the identity, readers wait for the next one to answer.
				if (front) {
					alternatesEpoch(resolution?.epoch);
					logical.serve(front, resolution?.local, resolution?.claim, resolution?.source, carried);
				} else logical.park();
				return handle;
			}
			if (front !== source?.front || resolution?.identity !== source?.identity) {
				const previous = handle;
				const concluded = logical;
				source = front ? { front, identity: resolution?.identity } : undefined;
				// A non-claim minted identity names an announcement over a wire that carries none,
				// whose route may answer a re-request with another stream, so nothing re-sources
				// it. A lite-07 claim carrying a minted identity still moves its table across route
				// updates and debounces, so it still uses a logical front (without standbys or
				// mid-serve resubscribe on non-unroutable failures).
				closeAlternates();
				const alternates =
					front && carried && this.#state.standby
						? this.#state.alternates(path, resolution.identity as Identity.Valid, resolution.epoch)
						: undefined;
				closeAlternates = alternates?.close ?? (() => {});
				alternatesEpoch = alternates?.epoch ?? (() => {});
				logical =
					front && (carried || resolution?.claim) ? new Front(superseded, alternates?.alternates) : undefined;
				logical?.serve(
					front as broadcast.Consumer,
					resolution?.local,
					resolution?.claim,
					resolution?.source,
					carried,
				);
				handle = logical ? logical.consumer : front?.clone();
				if (handle) {
					hooks.stampPath(handle, relative);
					hooks.stampIdentity(handle, resolution?.identity);
					// A logical front lists what the route it was made through lists.
					if (front && hooks.unlisted(front)) hooks.stampUnlisted(handle);
				}
				concluded?.conclude();
				previous?.close();
			}
			return handle;
		};

		const route = taken.route;
		const active = new Derived([route], own);

		// Swapping on the read is what keeps a routed path resolving synchronously, but a
		// holder that only ever peeked would then pin a route that has already been retracted
		// until it happened to read again. Following the route as well retires it promptly,
		// and the memo makes the two paths agree: whichever runs first does the swap.
		// A pending plain request reports absence, as Rust's request does, once discovery of
		// its path has synced without a route for its identity. Sessions hold that sync from
		// when the watch opens, so a fresh request waits for its peer's answer. A follower
		// keeps waiting for a start, and a resolved request ends only with its identity.
		const absent = () => {
			if (released || closed.peek() !== undefined) return;
			if (source) {
				taken.absent.delete(absent);
				return;
			}
			const resolution = route.peek();
			if (resolution && (identity === undefined || resolution.identity === identity)) return;
			if (!this.#state.synced(path)) return;
			closed.set(unroutable());
			release();
		};
		if (!announced) taken.absent.add(absent);
		// The table moved while the same route may still win: a read stranded on it asks again.
		// Queued behind the route's own flush, so a route that changed is served first, and
		// checked again then: a takeover gone pending meanwhile is no news.
		const moved = () => {
			const at = route.peek()?.source;
			queueMicrotask(() => {
				const now = route.peek();
				if (released || now?.source !== at || now?.pending || taken.failover) return;
				logical?.moved();
			});
		};
		taken.moved.add(moved);
		const pinned =
			identity !== undefined && taken.pin === undefined
				? {
						identity,
						refuse: (err: Error) => {
							if (released || closed.peek() !== undefined) return;
							refusedRequests.add(closed);
							closed.set(err);
							release();
						},
					}
				: undefined;
		if (pinned) taken.pinned.add(pinned);

		const unsubscribe = route.subscribe((resolution) => {
			own(resolution);
			if (!announced) absent();
		});

		const release = () => {
			// Releases this request's handle; the route itself belongs to the table.
			if (released) return;
			released = true;
			unsubscribe();
			taken.absent.delete(absent);
			taken.moved.delete(moved);
			if (pinned) taken.pinned.delete(pinned);
			logical?.conclude();
			logical = undefined;
			closeAlternates();
			handle?.close();
			handle = undefined;
			source = undefined;

			unwatch();
			taken.handles.delete(closed);
			if (closed.peek() === undefined) closed.set(null);
			if (!announced) taken.blind -= 1;
			this.#state.requests.mutate(() => {});
			if (taken.handles.size > 0) return;

			// Defer the teardown a microtask: an effect whose rerun was triggered by the
			// answer resolving closes its old request and takes a new one in the same tick,
			// and tearing down in between would drop the answer it is about to read.
			queueMicrotask(() => {
				if (taken.handles.size > 0) return;
				// A refused slot already tore itself down, and the path may hold a newer one. A
				// detached slot owns the front it took.
				if (this.#state.requests.peek().get(path) !== taken) {
					this.#state.detach(path, taken);
					this.#state.forget(path);
					return;
				}
				this.#state.requests.mutate((map) => {
					map.delete(path);
				});
				taken.answer?.close();
				taken.answer = undefined;
				taken.route.set(undefined);
				this.#state.releaseMaterialized(path);
				this.#state.forget(path);
			});
		};

		if (fresh) this.#state.follow(path, fresh, identity, undefined);
		if (!announced) absent();
		return makeRequesting(relative, active, closed, release);
	}

	/**
	 * The paths announced at or beneath `prefix`, relative to the root, within this handle's
	 * scope, each reported as it becomes present or absent: every currently advertised one
	 * arrives first as `present`. Another identity taking a path over keeps it present;
	 * {@link follow} it to see the broadcast change. A local broadcast appears once it announces,
	 * exactly as a peer sees it. Only routes at or beneath the prefix are listed, unless
	 * `options.covering` also asks for every route whose subtree overlaps it, a broadcast
	 * included. The stream ends when the origin closes or the consumer is closed. Hidden routes
	 * are left out unless `options.hidden` opts in (see {@link Announce.Options}). While open, it
	 * watches the prefix: a `consume` session asks its peer for announcements there. Throws
	 * {@link Path.InvalidPrefix} for a prefix holding a `*`.
	 */
	announced(prefix: Path.Valid = Path.empty(), options?: Announce.Options): Announce.Consumer {
		return announce.list(this.routes(prefix, options));
	}

	/**
	 * Every change to the routes at or beneath `prefix`, for code that forwards routes: a
	 * re-price is an `update`, and another identity serving a path a `restart`. The prefix,
	 * options and the watch are as for {@link announced}.
	 *
	 * @internal
	 */
	routes(prefix: Path.Valid = Path.empty(), options?: Announce.Options): announce.Routes {
		const producer = new announce.Producer();
		const reach: Reach = options?.exact ? "above" : options?.covering ? "both" : "beneath";
		let listed = this.#scope.listed(prefix);
		// An exact listing asks what could serve the path itself, which a scope reaching only
		// beneath it never lets this handle request: nothing to list or wait on.
		if (reach === "above" && !this.#scope.allows(prefix)) listed = new Path.Prefixes();
		void producer.closed.then(this.#state.watch(listed.toArray().map((member) => member.text as Path.Valid)));
		void this.#runAnnounced(producer, listed, options?.hidden ?? false, reach);
		const consumer = producer.consume();
		// The last reader leaving ends the stream and its watch.
		closeUnwanted(producer);
		return consumer;
	}

	/** What one announcement listing presents of the table, by path or in full. */
	#view(listed: Path.Prefixes, hidden: boolean, reach: Reach): ListingView {
		const scope = this.#scope;
		const root = scope.root;
		// The members are disjoint, so at most one lies at or above a path: found among the path's
		// own prefixes. Those beneath a path are a contiguous run of the sorted texts.
		const heads = listed.toArray().map((member) => member.text as Path.Valid);
		const named = new Set(heads);
		const sorted = [...heads].sort();
		const covering = (path: Path.Valid): Path.Valid | undefined => {
			for (const prefix of coveringPrefixes(path)) if (named.has(prefix)) return prefix;
			return undefined;
		};
		const beneath = (path: Path.Valid) => {
			if (path === Path.empty() || named.has(path)) return sorted.length > 0;
			const below = `${path}/`;
			let lo = 0;
			let hi = sorted.length;
			while (lo < hi) {
				const mid = (lo + hi) >>> 1;
				if (sorted[mid] < below) lo = mid + 1;
				else hi = mid;
			}
			return sorted[lo]?.startsWith(below) ?? false;
		};
		// Every candidate is a claim on the subtree it is filed at, a broadcast included, so a
		// covering reader sees each one whose subtree overlaps its scope, as Rust's cursor does. A
		// segment hidden beneath the member the path falls under hides it; a member beneath the path
		// sees it whole.
		const seen = (path: Path.Valid) => {
			// A route beneath an exact path, and not one itself, serves nothing in scope.
			if (!scope.reaches(path)) return false;
			if (reach !== "beneath" && beneath(path)) return true;
			if (reach === "above") return false;
			const head = covering(path);
			// A route between two nested exact paths serves the deeper one, so a covering reader
			// sees it, as Rust's covering cursor does; a plain listing shows only an exact path.
			const admitted = scope.admits(path) || reach === "both";
			return head !== undefined && admitted && (hidden || !hiddenBelow(head, path));
		};
		// One limited to exact paths shows only while it serves a path at or beneath `from` that
		// this scope may ask for, as the rows a peer is told keep it.
		const sharing = (from: Path.Valid, candidates: readonly Candidate[]) =>
			candidates.filter(({ only, alone }) => scope.shares(from, only, alone));
		// A row above the listed members serves the listing only through them: from each one
		// beneath it, an exact listing asking for that member itself.
		const above = (path: Path.Valid, candidates: readonly Candidate[]) => {
			const members = heads.filter((head) => head !== path && Path.hasPrefix(path, head));
			if (members.length === 0) return sharing(path, candidates);
			return candidates.filter(({ only, alone }) =>
				members.some(
					(head) => (reach !== "above" || (only?.admits(head) ?? true)) && scope.shares(head, only, alone),
				),
			);
		};
		// The root's row stands for a request at the root, where this scope may ask for it: only a
		// candidate that serves the root itself, as a request there resolves. A listing rooted
		// beneath the root sees it only through its own members, as a row above them.
		const rooted = (path: Path.Valid, candidates: readonly Candidate[]) => {
			if (!named.has(root) && heads.length > 0) return above(root, candidates);
			return scope.matches(root) ? sharing(root, claiming(candidates, root)) : above(path, candidates);
		};
		const present = (entry: Candidate): Presented => ({
			ref: entry.ref,
			route: entry.route,
			lost: entry.lost,
		});
		// Every prefix at or above the root presents as the empty path, where the claims covering the
		// root compete as one tier, as a request beneath the root resolves.
		const file = (atRoot: Filed<Candidate>[], path: Path.Valid, candidates: readonly Candidate[]) => {
			const depth = Path.parts(path).length;
			candidates.forEach((candidate, order) => {
				atRoot.push({
					prefix: path,
					depth,
					order,
					arrival: arrival(candidate.ref),
					candidate,
					route: candidate.route,
				});
			});
		};
		// Hashed on the root, as a request for it resolves. A broadcast above the root serves only
		// its own path, so a tier-mate that serves the root ranks ahead of it, as `presented` ranks them.
		const best = (atRoot: Filed<Candidate>[]) => {
			const best = bestOfTier(root, atRoot, {
				serves: (entry) => !entry.candidate.exact || entry.prefix === root,
			});
			return best && present(best.candidate);
		};
		// Where an absolute path presents: beneath the root by its relative path, at or above it as
		// the empty path, and anywhere else not at all.
		const key = (path: Path.Valid): Path.Valid | undefined => {
			const relative = Path.stripPrefix(root, path);
			if (relative !== null) return relative;
			return Path.hasPrefix(path, root) ? Path.empty() : undefined;
		};
		return {
			key,
			all: () => {
				const next = new Map<Path.Valid, Presented>();
				const atRoot: Filed<Candidate>[] = [];
				for (const [path, candidates] of this.#state.snapshot()) {
					if (!seen(path)) continue;
					const relative = key(path);
					if (relative === undefined) continue;
					if (relative === Path.empty()) {
						const claims = rooted(path, candidates);
						if (claims.length === 0) continue;
						// Hold the empty path's place in the order the snapshot lists its first claim.
						if (atRoot.length === 0) next.set(Path.empty(), present(claims[0]));
						file(atRoot, path, claims);
						continue;
					}
					// The preferred candidate wins, unless a higher epoch of its identity supersedes it.
					const entry = firstEligible(above(path, candidates));
					if (entry) next.set(relative, present(entry));
				}
				const covering = best(atRoot);
				if (covering) next.set(Path.empty(), covering);
				return next;
			},
			at: (path) => {
				const snapshot = this.#state.snapshot();
				if (key(path) !== Path.empty()) {
					const candidates = snapshot.get(path);
					const entry = candidates && seen(path) ? firstEligible(above(path, candidates)) : undefined;
					return entry && present(entry);
				}
				const atRoot: Filed<Candidate>[] = [];
				for (const prefix of coveringPrefixes(root)) {
					const candidates = snapshot.get(prefix);
					if (candidates && seen(prefix)) file(atRoot, prefix, rooted(prefix, candidates));
				}
				return best(atRoot);
			},
		};
	}

	async #runAnnounced(
		producer: announce.Producer,
		listed: Path.Prefixes,
		hidden: boolean,
		reach: Reach,
	): Promise<void> {
		const view = this.#view(listed, hidden, reach);
		// The paths written since the last wake: only those can change what this listing presents.
		const [pending, unlisten] = this.#state.listen();
		// Keyed by the presented path (from the origin, not the scope), valued by ref
		// plus route. Diffing the identity rather than mere presence means a republish emits a
		// restart; a re-price of the same identity emits an update.
		let active: Map<Path.Valid, Presented> | undefined;

		try {
			for (;;) {
				if (this.#state.closed.peek() !== undefined) break;

				// The whole table once, then each changed path as presented now, or undefined once gone.
				let next: Map<Path.Valid, Presented | undefined>;
				if (active === undefined) {
					active = new Map();
					next = view.all();
				} else {
					next = new Map();
					for (const path of pending) {
						const relative = view.key(path);
						if (relative !== undefined && !next.has(relative)) next.set(relative, view.at(path));
					}
				}
				pending.clear();

				for (const [path, snap] of next) {
					const prev = active.get(path);
					if (prev && !snap)
						producer.append({
							prefix: path,
							kind: prev.lost?.() ? "offline" : "end",
							route: prev.route,
						});
				}
				for (const [path, snap] of next) {
					const prev = active.get(path);
					if (!snap) {
						active.delete(path);
						continue;
					}
					if (!prev) {
						producer.append({ prefix: path, kind: "start", route: snap.route });
					} else if (!sameIdentity(prev, snap)) {
						producer.append({ prefix: path, kind: "restart", route: snap.route });
					} else if (!routesEqual(prev.route, snap.route)) {
						producer.append({ prefix: path, kind: "update", route: snap.route });
					}
					active.set(path, snap);
				}

				// Synced once no session is still delivering an initial set this stream could
				// list: one under a hidden segment holds only a reader that opts in.
				let behind = false;
				for (const prefix of this.#state.snapshots.peek().keys()) {
					for (const member of listed) {
						if (
							reach === "above"
								? !Path.hasPrefix(prefix, member.text as Path.Valid)
								: !member.overlaps(prefix)
						)
							continue;
						if (hidden || !hiddenBelow(member.text as Path.Valid, prefix)) behind = true;
					}
				}
				if (behind) producer.behind();
				else producer.synced();

				await Signal.race(
					this.#state.local,
					this.#state.advertisedLocal,
					this.#state.routes,
					this.#state.snapshots,
					producer.closed,
				);

				if (producer.closed.peek() !== undefined) return;
			}
		} catch {
			// The reader closed between the check and an append; nothing left to do.
		} finally {
			unlisten();
		}
		producer.close();
	}

	/**
	 * The announced local broadcast at `path`, when it beats the originated routes there.
	 * Resolves through what rebuildOriginated advertised: a peer never sees received routes.
	 */
	#local(path: Path.Valid, identity?: Identity.Valid): broadcast.Consumer | undefined {
		const local = this.#state.local.peek().get(path);
		if (!local) return undefined;
		if (identity !== undefined && this.#state.advertisedLocal.peek().get(path)?.identity !== identity)
			return undefined;
		// Pinned, it competes only with its own identity's routes, whichever identity wins.
		const skip = unservable(identity);
		if (!this.#state.localWins(path, this.#state.bestEntry(path, skip), skip)) return undefined;
		return local;
	}

	/**
	 * Resolve `path` for serving: an announced local broadcast, or wait for an originated
	 * dynamic to accept it. Undefined when nothing here can serve the path.
	 */
	async #demand(
		path: Path.Valid,
		identity?: Identity.Valid,
		signal?: AbortSignal,
	): Promise<broadcast.Consumer | undefined> {
		signal?.throwIfAborted();
		// Nothing can serve a path holding `*` (see `nameable`), so a peer's request for one is
		// refused here rather than handed to a claim whose answer would throw.
		if (path.includes("*")) return undefined;
		const cancelled = new Once<true>();
		let release: Dispose | undefined;
		const abort = () => {
			// Withdraw before a handler can answer in the same turn as cancellation.
			release?.();
			cancelled.set(true);
		};
		signal?.addEventListener("abort", abort, { once: true });
		try {
			// Each pass asks the identity that wins now; an identity change releasing the request starts another.
			for (;;) {
				signal?.throwIfAborted();
				// A peer naming one publisher identity takes that identity's own routes, whichever
				// wins, and is never handed another.
				const local = this.#local(path, identity);
				if (local) return local;
				const entry = this.#state.bestEntry(path, unservable(identity));
				if (!entry?.server) {
					if (
						identity !== undefined &&
						(this.#local(path) || this.#state.bestEntry(path, unservable(undefined))?.server)
					)
						throw unroutable();
					return undefined;
				}

				const server = entry.server;
				// Past a broadcast this origin publishes at the path, such as the job answering it,
				// an application's claim refuses rather than ask its handler for another or hand
				// out an answer it held from before.
				if (server.publishes(path)) throw unroutable();
				const live = server.served.get(path);
				if (live && live.closed.peek() === undefined) return live;

				const resets = server.resets;
				server.enqueue(path);
				server.demanding.set(path, (server.demanding.get(path) ?? 0) + 1);
				release = () => {
					// Abort and finally share this registration; release it only once.
					release = undefined;
					// A reset already cleared the count, and a later pass may have registered anew.
					if (server.resets === resets) {
						const n = (server.demanding.get(path) ?? 1) - 1;
						if (n <= 0) {
							server.demanding.delete(path);
							server.rejected.delete(path);
							// Only the final waiter changes which pending routes are still needed.
							this.#state.forget(path);
						} else server.demanding.set(path, n);
					}
				};
				try {
					for (;;) {
						signal?.throwIfAborted();
						// The route may name another identity by the time its handler answers.
						if (identity !== undefined && entry.route.peek().identity !== identity) throw unroutable();
						const served = server.served.get(path);
						if (served && served.closed.peek() === undefined) return served;
						const rejected = server.rejected.get(path);
						if (rejected) {
							throw rejected;
						}
						const closed = server.closed.peek();
						if (closed !== undefined) {
							if (closed) throw closed;
							return undefined;
						}
						// Released by an identity change, which also dropped this pass's count: ask again.
						if (server.resets !== resets) break;
						if (!server.pending.has(path)) {
							// Released by a job's exact route, a stream of its own: a peer naming no
							// identity subscribes again once that route's announcement reaches it, and
							// one pinned to the claim's identity is refused, unless the job carries it.
							if (identity === undefined) return undefined;
							const job = this.#local(path, identity);
							if (job) return job;
							throw unroutable();
						}
						await race([Signal.race(server.settled, server.closed), cancelled]);
					}
				} finally {
					release?.();
				}
			}
		} finally {
			signal?.removeEventListener("abort", abort);
		}
	}
}

/** What a {@link Route} and a {@link Claim} share: the advertisement and how it is changed. */
interface RouteControl {
	identity(): Identity.Valid;
	announce(): void;
	withdraw(): void;
	announced(): boolean;
	change(update: Partial<Pick<WireRoute, "cost" | "auth">>): void;
	close(): void;
	/** Close as its announcer ending it; {@link close} on a received route means its session lost it. */
	end(): void;
	info(): WireRoute | undefined;
	update(info: Partial<WireRoute>): void;
}

// Expose `control` to the protocol layer, which advertises a route as a session's update does.
function registerControl(handle: Route | Claim, control: RouteControl): void {
	registerWire(handle, {
		get info() {
			return control.info();
		},
		update: (info) => control.update(info),
		end: () => control.end(),
	});
}

/** The requests arriving on a claim's `server`, each answerable with a route of `publisher`'s when it has one. */
async function* serveRequests(server: ServeState, publisher: Producer | undefined): AsyncIterableIterator<Request> {
	let current: Request | undefined;
	const drop = () => {
		current?.reject(unroutable());
		current = undefined;
	};
	// Keep the cursor while draining: restarting it would rescan deleted entries.
	let queued = server.queue.peek().values();
	try {
		for (;;) {
			const next = queued.next();
			if (!next.done) {
				drop();
				server.queue.mutate((queue) => {
					queue.delete(next.value);
				});
				// Only a request pinned to the claim's identity reaches it past a broadcast this
				// origin publishes at the path, such as the job answering it: that stream is not
				// the claim's, so the claim refuses rather than start another. Checked here too,
				// since the broadcast may have landed while the request was queued.
				if (publisher && server.publishes(Path.join(server.root, next.value.path))) {
					next.value.reject(unroutable());
					continue;
				}
				current = next.value;
				setRequestPublisher(current, publisher);
				yield next.value;
				continue;
			}
			if (server.closed.peek() !== undefined) return;
			await Signal.race(server.queue, server.closed);
			queued = server.queue.peek().values();
		}
	} finally {
		drop();
	}
}

/**
 * An exact route in an origin, owning its broadcast.
 *
 * Create one with {@link Producer.route}, or a job's with {@link Request.route}.
 *
 * ```ts
 * // Fill the catalog before readers can find it.
 * const route = origin.route(Path.from("live/alice"), { hidden: true });
 * route.broadcast.createTrack("catalog.json");
 * route.announce(); // visible now, same identity
 * route.setCost(5n); // re-prices in place
 * route.withdraw(); // hidden; announce() again continues the same stream
 * ```
 *
 * {@link close} retracts it and closes its broadcast, and so does closing the broadcast.
 *
 * @public
 */
export class Route {
	/** The broadcast this route owns, to fill with tracks. */
	readonly broadcast: broadcast.Producer;
	readonly #control: RouteControl;

	private constructor(producer: broadcast.Producer, control: RouteControl) {
		this.broadcast = producer;
		this.#control = control;
		registerControl(this, control);
	}

	static {
		makeRoute = (producer, control) => new Route(producer, control);
	}

	/**
	 * The stream this route serves, minted when it was created unless {@link RouteOptions.identity}
	 * named one, and fixed for the route's life.
	 */
	get identity(): Identity.Valid {
		return this.#control.identity();
	}

	/**
	 * Make the route visible, or keep it so. Idempotent.
	 *
	 * Visible to local consumers before it returns. A job's route ({@link Request.route}) also
	 * releases the requesters waiting on its path through the claim, which resolve it afresh: onto
	 * this route, under its own identity, unless pinned to the claim's. Throws once the route or its
	 * broadcast closed, and, announcing nothing, with {@link StreamCode | StreamCode.Unroutable} when
	 * a job's request was released or its claim retracted meanwhile: that route can never announce.
	 * A job's route priced above its visible claim at the claim's own prefix (see
	 * {@link Request.route}) throws the same way, and its first announce can never be retried.
	 */
	announce(): void {
		this.#control.announce();
	}

	/**
	 * Hide the route from everyone, local and remote alike, keeping its broadcast and identity:
	 * {@link announce} brings the same stream back. Requests for the path fail with
	 * {@link StreamCode | StreamCode.Unroutable} meanwhile, while tracks already in flight carry
	 * on to their own end. Idempotent.
	 */
	withdraw(): void {
		this.#control.withdraw();
	}

	/** Whether the route is visible. */
	get announced(): boolean {
		return this.#control.announced();
	}

	/**
	 * Re-price the route: lower wins among routes covering the same prefix and anonymity. A
	 * visible route changes in place, as an update to its readers; a hidden one announces at
	 * this price. Throws once the route or its broadcast closed, and with
	 * {@link StreamCode | StreamCode.Unroutable}, keeping the old price, when a job's route would
	 * cost more than its visible claim at the claim's own prefix (see {@link Request.route}).
	 */
	setCost(cost: Cost): void {
		this.#control.change({ cost });
	}

	/**
	 * Swap the credential the advertising request carries; see {@link RouteOptions.auth}.
	 * Undefined advertises under the session's scope. Throws once the route or its broadcast closed.
	 */
	// fallow-ignore-next-line unused-class-member
	setAuth(auth?: Credential): void {
		this.#control.change({ auth });
	}

	/** Retract the route for good, closing its broadcast and refusing a job's waiting requesters. Idempotent. */
	close(): void {
		this.#control.close();
	}

	/** Calls {@link close}, so `using` retracts the route. */
	[Symbol.dispose](): void {
		this.close();
	}
}

/**
 * A prefix route in an origin: a claim that every path beneath a prefix can be served,
 * answering each request as it arrives.
 *
 * Create one with {@link Producer.claim}. Requests arrive on {@link requested}; answer each by
 * serving a broadcast already held or by creating the path's own {@link Route}.
 *
 * ```ts
 * const claim = origin.claim(Path.from("room"));
 * for await (const request of claim.requested()) {
 * 	const route = request.route({ hidden: true });
 * 	route.broadcast.createTrack("catalog.json");
 * 	route.announce(); // the requesters read it
 * }
 * ```
 *
 * {@link close} retracts it and rejects the requests still waiting.
 *
 * @public
 */
export class Claim {
	readonly #control: RouteControl;
	readonly #requested: () => AsyncIterableIterator<Request>;

	private constructor(control: RouteControl, requested: () => AsyncIterableIterator<Request>) {
		this.#control = control;
		this.#requested = requested;
		registerControl(this, control);
	}

	static {
		makeClaim = (control, requested) => new Claim(control, requested);
	}

	/**
	 * The stream this claim serves, minted when it was created unless {@link RouteOptions.identity}
	 * named one. A session's claim follows its peer's.
	 */
	get identity(): Identity.Valid {
		return this.#control.identity();
	}

	/**
	 * Make the claim visible, or keep it so. Idempotent. Visible to local consumers before it
	 * returns. Throws once the claim or the origin closed, and with
	 * {@link StreamCode | StreamCode.Unroutable}, staying hidden, when it would cost less than a
	 * visible job's route at its own prefix (see {@link Request.route}).
	 */
	announce(): void {
		this.#control.announce();
	}

	/**
	 * Hide the claim from everyone, local and remote alike, keeping its identity: {@link announce}
	 * brings it back. Requests beneath it fail with {@link StreamCode | StreamCode.Unroutable}
	 * meanwhile. Idempotent.
	 */
	withdraw(): void {
		this.#control.withdraw();
	}

	/** Whether the claim is visible. */
	get announced(): boolean {
		return this.#control.announced();
	}

	/**
	 * Re-price the claim: lower wins among routes covering the same prefix and anonymity. A
	 * visible claim changes in place, as an update to its readers; a hidden one announces at
	 * this price. Throws once the claim or the origin closed, and with
	 * {@link StreamCode | StreamCode.Unroutable}, keeping the old price, when the claim would cost
	 * less than a visible job's route at its own prefix (see {@link Request.route}).
	 */
	setCost(cost: Cost): void {
		this.#control.change({ cost });
	}

	/**
	 * Swap the credential the advertising request carries; see {@link RouteOptions.auth}.
	 * Undefined advertises under the session's scope. Throws once the claim or the origin closed.
	 */
	// fallow-ignore-next-line unused-class-member
	setAuth(auth?: Credential): void {
		this.#control.change({ auth });
	}

	/**
	 * The requests beneath this claim, as they arrive, each to answer with {@link Request.serve},
	 * {@link Request.route} or {@link Request.reject}. Advancing the iterator or closing it without
	 * answering rejects the request. Ends once the claim is closed or the origin closes.
	 */
	requested(): AsyncIterableIterator<Request> {
		return this.#requested();
	}

	/** Retract the claim for good, rejecting the requests still waiting. Idempotent. */
	close(): void {
		this.#control.close();
	}

	/** Calls {@link close}, so `using` retracts the claim. */
	[Symbol.dispose](): void {
		this.close();
	}
}

/**
 * A pending request for a broadcast to be served on demand.
 *
 * Yielded by {@link Claim.requested}. Answer it one of three ways: {@link serve} a broadcast
 * already held, under the claim's identity; create the path's own exact route with
 * {@link route}, a job of its own identity; or {@link reject} it with an error. Advancing the iterator or closing it
 * without answering rejects the request.
 *
 * @public
 */
export class Request {
	/** The path that was requested. */
	readonly path: Path.Valid;

	#server: ServeState;
	// Answered by the application, or withdrawn by the origin before it was.
	#state: "pending" | "answered" | "withdrawn" = "pending";
	#publisher?: Producer;
	// Settled once the origin withdraws it: nobody waits on its answer any more.
	#unwanted = new Once<true>();

	private constructor(path: Path.Valid, server: ServeState) {
		this.path = path;
		this.#server = server;
	}

	static {
		makeRequest = (path, server) => new Request(path, server);
		setRequestPublisher = (request, publisher) => {
			request.#publisher = publisher;
		};
		jobPending = (request) => request.#server.has(request);
		// Its exact route owns availability: never cache a published job under the prefix,
		// which would keep serving it after that exact route is withdrawn.
		releaseJob = (request) => request.#server.release(request);
		rejectJob = (request, err) => request.#server.reject(request, err);
		jobServer = (request) => request.#server;
		finishRequest = (request) => {
			request.#state = "withdrawn";
			if (request.#unwanted.peek() === undefined) request.#unwanted.set(true);
		};
	}

	/**
	 * Resolves once no requester waits on the answer any more: each left, or the origin moved
	 * them to another route. Final: a later requester gets a new request.
	 */
	// Public API for a claimant's owner, such as an orchestrator deciding whether to launch work.
	// fallow-ignore-next-line unused-class-member
	async unwanted(): Promise<void> {
		await this.#unwanted;
	}

	/**
	 * Answer with the path's own exact route, owning a new broadcast.
	 *
	 * The route mints its own identity unless `options` names one, as {@link Producer.route}
	 * does: the job is its own stream, so a job that ends and restarts beneath the same claim is a
	 * new stream at its path, and the claim keeps its identity and keeps answering later
	 * requests. A reader that resolved the path through the claim moves to the job's identity as a
	 * new stream: a follower is handed the job's broadcast, and a request pinned to the claim's
	 * identity is refused. Created visible, the route announces now and releases the requesters
	 * waiting on its path, which resolve it afresh. Created {@link RouteOptions.hidden | hidden},
	 * they wait until {@link Route.announce}, so the job can fill its catalog first; closing the
	 * route or its broadcast before then refuses them.
	 *
	 * At the claim's own prefix, the job may cost no more than the claim: both rank in one tier,
	 * where cost comes first, so a pricier job would lose its path to the claim, which would ask for
	 * another job. Neither may be re-priced past the other while both are visible.
	 *
	 * Throws {@link StreamCode | StreamCode.Unroutable} on a request a session forwarded, which can
	 * only {@link serve} its peer's broadcast, when `options` price the job above its claim at the
	 * claim's own prefix, refusing the requesters, and, announcing nothing, once the request was
	 * released or its claim retracted. Otherwise it throws as {@link Producer.route} does.
	 */
	route(options: RouteOptions = {}): Route {
		if (this.#state !== "pending") throw new Error("request is closed");
		if (!this.#publisher) throw unroutable();
		let route: Route;
		try {
			route = exactRoute(this.#publisher, this.path, options, this);
		} finally {
			// Refused for its price, the request is answered: its requesters were refused.
			if (!jobPending(this)) this.#state = "answered";
		}
		this.#state = "answered";
		return route;
	}

	/**
	 * Serve a held broadcast under this claim without announcing an exact route.
	 *
	 * Takes ownership of a consumer; a producer stays the caller's. Every answer at this
	 * path belongs to the claim's identity and must continue the same keys and
	 * bytes. Start a new claim for different content, or use {@link route} for a job
	 * that can restart independently, whose route carries its own identity.
	 */
	serve(source: broadcast.Producer | broadcast.Consumer): void {
		if (this.#state !== "pending") {
			// A withdrawn request takes no answer. Only the handed-off consumer is ours;
			// the application still owns its producer and any other consumers.
			if (this.#state === "withdrawn" && source instanceof broadcast.Consumer) source.close();
			return;
		}
		this.#state = "answered";
		const front = source instanceof broadcast.Producer ? source.consume() : source;
		this.#server.accept(this, front);
	}

	/** Reject the request, resolving every awaiting requester with `err`. */
	reject(err: Error): void {
		if (this.#state !== "pending") return;
		this.#state = "answered";

		this.#server.reject(this, err);
	}
}
