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
import { RouteCursor, RouteTable } from "./advertisements.ts";
import type * as Announce from "./announce.ts";
import * as announce from "./announced.ts";
import type { Credential } from "./auth.ts";
import * as broadcast from "./broadcast.ts";
import { NotFound, StreamCode, StreamError } from "./error.ts";
import { type Cost, routesEqual, WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import {
	arrival,
	compareRoutes,
	compareTie,
	compareTier,
	coveringPrefixes,
	hiddenBelow,
	hooks,
	receive,
	routeHops,
} from "./internal.ts";
import * as Path from "./path.ts";
import { admitted, bestAmong, type Filing, Ranking, Front as RouteFront } from "./ranking.ts";
import { type Alternates, Front } from "./resume.ts";
import { Judge, type Rival } from "./rival.ts";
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

export type { Cost, Incarnation, RouteInfo } from "./hop.ts";

/** A scoped table and its position in the origin's change history. */
class Projection extends RouteTable {
	readonly source = new RouteCursor();
}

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

	// The scoped handle can outlive the session. Keep a projection only while a sender holds it.
	#projection?: WeakRef<Projection>;

	/**
	 * The candidates a reader of this scope may use, at or beneath `from`: one limited to exact paths
	 * stays only while one of them, at or beneath both the row and the root, is a path this scope may
	 * ask for. Whoever reads the row keeps those that serve the path asked for.
	 */
	#shown(from: Path.Valid, candidates: readonly Advertised[] | undefined): readonly Advertised[] | undefined {
		if (!candidates) return undefined;
		const shown = ({ only, alone }: Advertised) => this.shares(from, only, alone);
		const visible = candidates.every(shown) ? candidates : candidates.filter(shown);
		return visible.length === 0 ? undefined : visible;
	}

	/** Project changed filings relative to this handle, merging all ancestors at the root. */
	projectRoutes(values: Advertisements | undefined): Advertisements | undefined {
		if (!values) return undefined;
		let out = this.#projection?.deref();
		const paths = out?.source.read(values);
		if (!out || !paths) {
			out = new Projection();
			out.source.read(values);
			this.#projection = new WeakRef(out);
		}
		let rootChanged = false;
		for (const path of paths ?? values.keys()) {
			// A route serves the whole subtree it is filed at, so it may serve this scope when the two overlap.
			if (!this.overlaps(path)) continue;
			if (Path.hasPrefix(path, this.root)) rootChanged = true;
			else {
				const relative = Path.stripPrefix(this.root, path);
				if (relative !== null) out.write(relative, this.#shown(path, values.get(path)));
			}
		}
		if (!rootChanged) return out;

		const covering: [Path.Valid, Advertised[]][] = [];
		const rootDepth = Path.parts(this.root).length;
		for (const path of coveringPrefixes(this.root)) {
			const visible = this.#shown(this.root, values.get(path));
			if (!visible) continue;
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
			out.write(
				Path.empty(),
				ranked.map(({ value }) => value),
			);
		} else out.write(Path.empty(), undefined);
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
	failover?: ServeState;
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
	readonly source?: Source;
	/** Whether the front is the local broadcast, whose word on a track no route news overtakes. */
	readonly local?: boolean;
	/** Whether the front came from a lite-07 peer's claim, whose refusal is final once its identity loses the path. */
	readonly claim?: boolean;
	/** The server already asked for this path, including a pending takeover. */
	readonly pending?: ServeState;
}

// A single claim can be filed at several disjoint prefixes. Its server is its stable
// reference across them; only the filing's Above varies. Broadcasts serve just one path.
type Source = ServeState | broadcast.Consumer;
type Picked = Filing & { readonly key: Source };

function present({ key, route, exact, only, alone }: Picked): Presented {
	return { ref: key, route, exact, only, alone, lost: key instanceof ServeState ? () => key.lost : undefined };
}

/** Whether `slot` still serves an older epoch while it waits on its identity's newer one: nobody joins it meanwhile. */
function outdated(slot: RequestSlot): boolean {
	const current = slot.route.peek();
	if (current?.front === undefined || slot.failover === undefined) return false;
	return (slot.failover.route.epoch ?? 0n) !== (current.epoch ?? 0n);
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

	route: WireRoute;
	/** A received route lost with its session goes offline rather than ending. */
	lost = false;
	readonly #pending: Map<Path.Valid, Set<ServeState>>;

	constructor(root: Path.Valid, prefix: Path.Valid, route: WireRoute, pending: Map<Path.Valid, Set<ServeState>>) {
		this.route = route;
		this.#pending = pending;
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
	 * Whether an application's handler answers the claim's requests, starting a job: a judge never
	 * watches it as its rival, since asking it would start that job while the path's winner may be
	 * healthy. Mirrors the Rust `RouteEntry::answers_on_demand`.
	 */
	onDemand = false;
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
		let servers = this.#pending.get(path);
		if (!servers) {
			servers = new Set();
			this.#pending.set(path, servers);
		}
		servers.add(this);
		this.queue.mutate((queue) => {
			queue.add(request);
		});
	}

	#dequeue(path: Path.Valid): void {
		this.pending.delete(path);
		const servers = this.#pending.get(path);
		servers?.delete(this);
		if (!servers?.size) this.#pending.delete(path);
	}

	/** Withdraw only this pending request; a later answer cannot replace a newer one. */
	forget(path: Path.Valid, request: Request): void {
		if (this.pending.get(path) !== request) return;
		this.#dequeue(path);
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
		this.#dequeue(path);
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
		this.#dequeue(path);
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
		for (const path of this.pending.keys()) this.#dequeue(path);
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
	/** See {@link ServeState.lost}. */
	readonly lost?: () => boolean;
}

/** What one announcement listing presents of the candidate table. */
interface ListingView {
	close(): void;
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

// Why no broadcast may be published at `path`, undefined when one may. Navigation belongs to
// relative references, resolved before publication, and a control character would let a name
// forge lines in logs and listings. `\p{Cc}` is exactly Rust's `char::is_control`.
function unpublishable(path: Path.Valid): string | undefined {
	if (path.includes("*")) return "path contains a `*`";
	if (/\p{Cc}/u.test(path)) return "broadcast path contains a control character";
	if (Path.parts(path).some((segment) => segment === "." || segment === "..")) {
		return "broadcast path contains a navigation segment";
	}
	return undefined;
}

function publishPath(path: Path.Valid): void {
	const reason = unpublishable(path);
	if (reason !== undefined) throw new Error(reason);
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

/**
 * Whether a metadata probe through `row` costs no payload, so a judge may watch it as a rival or
 * judge the identity it serves: a broadcast published here, or a route that carries the identity
 * its publisher named (moq-lite-07). An identity a session minted came over an older hop, even when
 * a lite-07 relay forwards it since, and that hop would fetch the payload a probe asks only the
 * headers of. Mirrors the Rust `RouteEntry::probeable`.
 */
function probeable(row: Filing): boolean {
	const { identity } = row.route;
	return row.exact === true || (identity !== undefined && !Identity.isMinted(identity));
}

/**
 * How specific `row`'s claim is: its depth less how far above its filing it was made. Only the
 * most specific tier competes. Mirrors the Rust `RouteEntry::specificity`.
 */
function specificity(row: Filing): number {
	return row.depth - Number(row.route.above ?? 0n);
}

/** Path-local wakeups for followers, counted by their users; see {@link OriginState.watchers}. */
interface Watcher {
	users: number;
	version: Signal<number>;
}

/** A rival's verdict at a path: `silent` showed no progress while `live` advanced. */
interface Demotion {
	silent: Identity.Valid;
	live: Identity.Valid;
	/**
	 * The newest epoch of `silent` among its routes announced at the path itself when it was proven
	 * silent, the tier a judge serves: a newer one there, its publisher restarted, is heard afresh. A
	 * claim covering the path from above keeps epochs of its own.
	 */
	epoch: bigint;
}

/** Reactive backing state shared by origin producers and consumers. */
class OriginState {
	created = new Map<Path.Valid, Created>();
	local = new Map<Path.Valid, broadcast.Consumer>();
	// Dynamic paths in insertion order. A cold listing replays these before local-only paths.
	routes = new Signal(new Set<Path.Valid>());
	readonly filed = new Map<Path.Valid, Ranking<Source>>();
	// A received claim must never win, or even supersede an epoch, when serving a peer.
	readonly offered = new Map<Path.Valid, Ranking<Source>>();
	readonly pending = new Map<Path.Valid, Set<ServeState>>();

	// Only active paths keep a bounded front. A change visits just those below its filing.
	readonly #active = new Map<Path.Valid, { front: RouteFront<Source>; users: number }>();
	readonly #below = new Map<Path.Valid, Set<RouteFront<Source>>>();

	track(path: Path.Valid): Dispose {
		let active = this.#active.get(path);
		if (!active) {
			const front = new RouteFront(path, this.filed);
			active = { front, users: 0 };
			this.#active.set(path, active);
			for (const prefix of coveringPrefixes(path)) {
				let paths = this.#below.get(prefix);
				if (!paths) {
					paths = new Set();
					this.#below.set(prefix, paths);
				}
				paths.add(front);
			}
		}
		active.users++;
		return () => {
			if (--active.users) return;
			this.#active.delete(path);
			for (const prefix of coveringPrefixes(path)) {
				const paths = this.#below.get(prefix);
				paths?.delete(active.front);
				if (!paths?.size) this.#below.delete(prefix);
			}
		};
	}

	// Preserve replay order while listings are live, without copying any candidates.
	#order?: Set<Path.Valid>;
	#listings = new Set<Set<Path.Valid>>();

	order(): Iterable<Path.Valid> {
		this.#order ??= new Set([...this.routes.peek(), ...this.local.keys()]);
		return this.#order;
	}

	listen(): [Set<Path.Valid>, Dispose] {
		const pending = new Set<Path.Valid>();
		this.#listings.add(pending);
		return [pending, () => this.#listings.delete(pending)];
	}

	/**
	 * File or withdraw one advertisement before any request can reroute. One from a handle limited
	 * to exact paths carries the limit: `only` those paths, or `alone` its filing.
	 */
	file(
		prefix: Path.Valid,
		key: Source,
		route: WireRoute | undefined,
		originated: boolean,
		limit?: { readonly only?: Exactly; readonly alone?: Path.Valid },
	): void {
		const exact = key instanceof broadcast.Consumer;
		const previous = this.filed.get(prefix)?.get(key);
		const filing = route && {
			prefix,
			depth: Path.parts(prefix).length,
			arrival: arrival(key),
			route,
			exact,
			only: limit?.only,
			alone: limit?.alone,
		};
		const change = (table: Map<Path.Valid, Ranking<Source>>) => {
			let ranking = table.get(prefix);
			if (filing) {
				if (!ranking) {
					ranking = new Ranking(prefix);
					table.set(prefix, ranking);
				}
				ranking.set(key, filing);
			} else {
				ranking?.delete(key);
				if (!ranking?.size) table.delete(prefix);
			}
		};
		change(this.filed);
		// A verdict binds routes filed at its path itself, so only this path's verdicts change, and
		// the path lists anew below: a verdict falls back past a live identity a listing cannot see
		// to one it can.
		// A route withdrawn, moved to another identity, or announced from above in place leaves its
		// identity's verdicts as a removal would.
		if (
			previous?.route.identity !== undefined &&
			(previous.route.identity !== filing?.route.identity ||
				specificity(previous) !== (filing && specificity(filing)))
		)
			this.#undemote(prefix, previous.route.identity);
		// One announcing a newer epoch than its identity was proven silent at, its publisher
		// restarted, is heard afresh, even while an older route of it lingers.
		if (filing && filing.route.identity !== undefined && specificity(filing) === filing.depth)
			this.#reheard(prefix, filing.route.identity, filing.route.epoch ?? 0n);
		if (originated) {
			change(this.offered);
			this.originated.mutate((table) => table?.write(prefix, this.#advertisements(prefix)));
		}
		for (const front of this.#below.get(prefix) ?? []) {
			if (previous && (!route || previous.route.identity !== route.identity))
				front.update(previous.route.identity);
			if (route) front.update(route.identity);
		}
		this.routes.mutate((paths) => {
			if (exact) return;
			if (route) paths.add(prefix);
			else if ((this.filed.get(prefix)?.size ?? 0) === Number(this.local.has(prefix))) paths.delete(prefix);
		});
		if (!this.#listings.size) this.#order = undefined;
		else if (this.filed.has(prefix)) this.#order?.add(prefix);
		else this.#order?.delete(prefix);
		for (const pending of this.#listings) pending.add(prefix);
	}

	clearRoutes(): void {
		this.local.clear();
		this.filed.clear();
		this.offered.clear();
		this.demoted.clear();
		this.#order = undefined;
		this.#active.clear();
		this.#below.clear();
		this.routes.mutate((paths) => {
			paths.clear();
		});
	}

	/** The covering winner, including a shadowing broadcast above the path. */
	front(path: Path.Valid): RouteFront<Source> {
		return this.#active.get(path)?.front ?? new RouteFront(path, this.filed);
	}

	/**
	 * A broadcast above the path can win the tier but cannot answer the request. An exact
	 * filing outside its scope cannot even win, including when replacing a demoted route.
	 */
	best(path: Path.Valid, identity?: Identity.Valid, table = this.filed): Source | undefined {
		const row = this.#winner(path, identity, table);
		return row?.exact && row.prefix !== path ? undefined : row?.key;
	}

	/**
	 * Why a peer's request that found no route is refused. `NotFound`, which the peer never asks
	 * again, when it asked a broadcast published here above `path`: the peer is told a claim on
	 * everything beneath one, even from a handle limited to exact paths. A more specific route
	 * serving `path`, even a received one, is what the peer should ask instead, so that and any
	 * other miss is `Unroutable`. Mirrors the Rust `RouteTable::absent`.
	 */
	miss(path: Path.Valid, identity?: Identity.Valid): StreamError {
		// How specific the nearest route serving the path is, among those filed no higher than here.
		let nearest = -1;
		for (const prefix of coveringPrefixes(path)) {
			for (const row of this.filed.get(prefix)?.values() ?? []) {
				if (row.exact && prefix !== path) {
					if (nearest <= row.depth && (identity === undefined || row.route.identity === identity))
						return new NotFound(`broadcast ${path}`);
				} else if (admitted(row, path)) nearest = Math.max(nearest, specificity(row));
			}
		}
		return unroutable();
	}

	#winner(path: Path.Valid, identity?: Identity.Valid, table = this.filed) {
		const front = table === this.filed ? this.front(path) : new RouteFront(path, table);
		const of = (id: Identity.Valid) => {
			const row = front.of(id);
			return row && !admitted(row, path)
				? bestAmong(path, table, (filing) => admitted(filing, path), undefined, { id })
				: row;
		};
		if (identity !== undefined) return of(identity);
		const best = (skip?: ReadonlySet<Identity.Valid | undefined>) => {
			const row = front.best(skip);
			return row && (!admitted(row, path) || front.hides)
				? bestAmong(path, table, (filing) => !skip?.has(filing.route.identity) && admitted(filing, path))
				: row;
		};
		return table === this.filed ? this.demoting(path, best, of) : best();
	}

	/**
	 * What `best` picks at `path` past the verdicts in force there: a winner proven silent gives way
	 * to the identity proven live in its place (as `of` picks its route), down a chain of verdicts,
	 * or failing that to the best identity no verdict demoted, or stands when nothing else serves.
	 * Mirrors the Rust `RouteTable::demoting`.
	 */
	demoting<R extends Filing>(
		path: Path.Valid,
		best: (skip?: ReadonlySet<Identity.Valid | undefined>) => R | undefined,
		of: (identity: Identity.Valid) => R | undefined,
	): R | undefined {
		const winner = best();
		const demotions = winner ? this.demotedAt(path) : [];
		if (!winner || demotions.length === 0) return winner;
		let replacement = winner.route.identity;
		// Each verdict demotes the identity its live one replaced no more, so the chain ends.
		for (let step = 0; step < demotions.length; step++) {
			const next = demotions.find(({ silent }) => silent === replacement);
			if (!next) break;
			replacement = next.live;
		}
		if (replacement === winner.route.identity || replacement === undefined) return winner;
		return of(replacement) ?? best(new Set(demotions.map(({ silent }) => silent))) ?? winner;
	}

	/**
	 * Whether a judge of `identity` at `path` watches a rival: `identity` wins the path, through a
	 * route a metadata probe costs no payload through. Mirrors the Rust judge's selection.
	 */
	#judged(path: Path.Valid, identity: Identity.Valid): boolean {
		const winner = this.#winner(path);
		return winner !== undefined && winner.route.identity === identity && probeable(winner);
	}

	/**
	 * Whether `row`, filed at `path`, is a route a judge of `identity` there may watch as its rival:
	 * another identity's route a metadata probe costs no payload through, announced at the path
	 * itself. A claim covering it from above answers on demand, so asking one, even a tier-mate of a
	 * winning claim such as another worker's of the same pool, would start a job. Only between
	 * routes a probe costs no payload through, the winning one included: a broadcast published here,
	 * or a route that carries the identity its publisher named (moq-lite-07). An identity a session
	 * minted came over an older hop, even when a lite-07 relay forwards it since, and that hop would
	 * fetch the payload a probe asks only the headers of. An application's claim at the path itself,
	 * `key`, answers on demand too ({@link ServeState.onDemand}). Mirrors the Rust `RouteTable::rival_of`.
	 */
	#rivalOf(path: Path.Valid, identity: Identity.Valid, key: Source, row: Filing): boolean {
		const id = row.route.identity;
		return (
			id !== undefined &&
			id !== identity &&
			specificity(row) === Path.parts(path).length &&
			probeable(row) &&
			!(key instanceof ServeState && key.onDemand)
		);
	}

	/**
	 * The route of `id` at `path` a judge of `identity` there may watch as its rival, its best one
	 * there (the newest epoch of its most specific claim), if that is one: a lookup among that
	 * identity's own routes, so a judge pays nothing for the other routes at the path changing.
	 * Mirrors the Rust `RouteTable::rival`.
	 */
	rival(path: Path.Valid, identity: Identity.Valid, id: Identity.Valid): Rival | undefined {
		return this.#judged(path, identity) ? this.#rivalRoute(path, identity, id) : undefined;
	}

	/**
	 * Whether a judge of `identity` at `path` may still watch `rival`'s route: its filing there
	 * still is one, at its identity's newest epoch of the tier. A lookup, so a judge pays nothing
	 * for the other routes at the path changing, its rival's identity's other routes repricing
	 * included. Mirrors the Rust `RouteTable::rival_at`.
	 */
	holdsRival(path: Path.Valid, identity: Identity.Valid, rival: Rival): boolean {
		const ranking = this.filed.get(path);
		const row = ranking?.get(rival.route as Source);
		if (row?.route.identity !== rival.identity || !this.#rivalOf(path, identity, rival.route as Source, row))
			return false;
		// The identity's best copy there is its newest epoch of the most specific tier, this one's.
		for (const best of ranking?.of(rival.identity, path) ?? []) {
			if ((best.route.epoch ?? 0n) > (row.route.epoch ?? 0n)) return false;
			break;
		}
		return this.#judged(path, identity);
	}

	/** {@link rival}, once the judge of `identity` is known to watch one. */
	#rivalRoute(path: Path.Valid, identity: Identity.Valid, id: Identity.Valid): Rival | undefined {
		for (const row of this.filed.get(path)?.of(id, path) ?? []) {
			return this.#rivalOf(path, identity, row.key, row) ? { route: row.key, identity: id } : undefined;
		}
		return undefined;
	}

	/**
	 * The other identities at `path` a judge of `identity` may watch as its rival, best first and
	 * those a verdict {@link demote}d there last: the members of a pass, none unless `identity` wins
	 * the path. One walk of the path's own ranking, taken only once a pass ends. Mirrors the Rust
	 * `RouteTable::rival_identities`.
	 */
	rivalIdentities(path: Path.Valid, identity: Identity.Valid): Identity.Valid[] {
		if (!this.#judged(path, identity)) return [];
		const seen = new Set<Identity.Valid>();
		const picked: Identity.Valid[] = [];
		for (const row of this.filed.get(path)?.ranked() ?? []) {
			const id = row.route.identity;
			if (id === undefined || seen.has(id)) continue;
			seen.add(id);
			if (this.#rivalRoute(path, identity, id)) picked.push(id);
		}
		const demoted = this.demotedAt(path);
		const last = (id: Identity.Valid) => demoted.some(({ silent }) => silent === id);
		return picked.sort((a, b) => Number(last(a)) - Number(last(b)));
	}

	/**
	 * The verdicts of rivals at each path, for unpinned requests, followers, and listings, each in
	 * force while the identity found live serves the path itself, and kept while both identities
	 * have a route announced there: see {@link demote}. Mirrors the Rust `RouteTable::demoted`.
	 */
	readonly demoted = new Map<Path.Valid, Demotion[]>();

	/**
	 * The verdicts {@link demoted} at `path`, each to the furthest replacement down its chain of
	 * verdicts that still has an available route announced at the path itself, past any in between
	 * that cannot reach it for now. One with none in reach is suspended, not forgotten. Mirrors the
	 * Rust `RouteTable::demoted_at`.
	 */
	demotedAt(path: Path.Valid): readonly Demotion[] {
		const demotions = this.demoted.get(path) ?? [];
		const resolved: Demotion[] = [];
		for (const demotion of demotions) {
			let live = demotion.live;
			let reached = this.#exact(path, live, true) ? live : undefined;
			// Each verdict demotes the identity its live one replaced no more, so the chain ends.
			for (let step = 0; step < demotions.length; step++) {
				const next = demotions.find(({ silent }) => silent === live);
				if (!next) break;
				live = next.live;
				if (this.#exact(path, live, true)) reached = live;
			}
			if (reached !== undefined)
				resolved.push(reached === demotion.live ? demotion : { ...demotion, live: reached });
		}
		return resolved;
	}

	/**
	 * Whether a route of `identity` announced at `path` itself, the tier a judge serves and watches,
	 * stands there, and when `available`, can reach it. A claim covering the path from above answers
	 * on demand, so it neither keeps a verdict nor proves anything. Mirrors the Rust
	 * `RouteTable::exact`.
	 */
	#exact(path: Path.Valid, identity: Identity.Valid, available: boolean): boolean {
		for (const row of this.filed.get(path)?.copies(identity) ?? []) {
			if (specificity(row) !== row.depth) continue;
			if (!available || row.route.available !== false) return true;
		}
		return false;
	}

	/**
	 * Replace `silent` with `live` at `path` for unpinned requests, followers, and listings while
	 * `live` has an available route announced at the path itself: a judge of `silent` saw it show no
	 * progress while `live` advanced. A request pinned to `silent` still resolves it. Demoting `live`
	 * in turn lifts its own demotion, as does either's last route at the path itself leaving, or
	 * `silent` announcing a newer epoch there; readers leaving do not. Mirrors the Rust
	 * `OriginState::demote`.
	 */
	demote(path: Path.Valid, silent: Identity.Valid, live: Identity.Valid): void {
		// A verdict binds the two identities' routes at the path itself; one that left since proves nothing.
		if (!this.#exact(path, silent, false) || !this.#exact(path, live, false)) return;
		let epoch = 0n;
		for (const row of this.filed.get(path)?.copies(silent) ?? []) {
			if (specificity(row) === row.depth && (row.route.epoch ?? 0n) > epoch) epoch = row.route.epoch ?? 0n;
		}
		const kept = (this.demoted.get(path) ?? []).filter((d) => d.silent !== live && d.silent !== silent);
		kept.push({ silent, live, epoch });
		this.demoted.set(path, kept);
		for (const pending of this.#listings) pending.add(path);
		this.refresh(path);
		this.routes.mutate(() => {});
	}

	/**
	 * Forget the demotions naming `identity` at `path`, once no route of it announced there itself
	 * remains: a demoted identity that announces again ranks as any other, and one demoted for an
	 * identity that left serves again, unless that one was demoted in turn, when it gives way to its
	 * own replacement instead: an identity proven silent stays out while the chain still ends in one
	 * proven live. A verdict binds the two identities' routes at the path itself, so a route anywhere
	 * else changes none. Mirrors the Rust `RouteTable::undemote`.
	 */
	#undemote(path: Path.Valid, identity: Identity.Valid): void {
		const demotions = this.demoted.get(path);
		if (!demotions?.some((d) => d.silent === identity || d.live === identity)) return;
		if (this.#exact(path, identity, false)) return;
		const onward = demotions.find((d) => d.silent === identity)?.live;
		const kept: Demotion[] = [];
		for (const d of demotions) {
			if (d.silent === identity) continue;
			if (d.live !== identity) kept.push(d);
			else if (onward !== undefined && onward !== d.silent) kept.push({ ...d, live: onward });
		}
		if (kept.length > 0) this.demoted.set(path, kept);
		else this.demoted.delete(path);
	}

	/**
	 * Forget the verdicts that proved `identity` silent at `path`, when a route of it announced at
	 * that path itself announces an `epoch` past the one it was proven silent at: its publisher
	 * restarted, so it is heard afresh. Verdicts naming it live, and those for an alternate route at
	 * the same epoch, stand; a claim covering the path from above, whose epochs are its own, never
	 * gets here. Mirrors the Rust `RouteTable::reheard`.
	 */
	#reheard(path: Path.Valid, identity: Identity.Valid, epoch: bigint): void {
		const demotions = this.demoted.get(path);
		const stale = (d: Demotion) => d.silent === identity && d.epoch < epoch;
		if (!demotions?.some(stale)) return;
		const kept = demotions.filter((d) => !stale(d));
		if (kept.length > 0) this.demoted.set(path, kept);
		else this.demoted.delete(path);
	}

	// Originated advertisements sessions should forward: exact-path announces plus
	// originated dynamics. Ref is the local front or the route entry, so a
	// republish diffs as retract-then-announce and a re-price as another active.
	// Undefined once the origin closes, which ends the sessions publishing it.
	originated = new Signal<RouteTable | undefined>(new RouteTable());

	// Every open prefix route's server, advertised or not, so the origin's close ends each
	// handler loop even for a route that is hidden or withdrawn.
	servers = new Set<ServeState>();

	// Broadcasts materialized from a served route, keyed by exact path. Shared by every
	// request for the path so repeats reuse one accept; dropped (and closed) when the
	// providing route goes away or the last request releases it.
	materialized = new Map<
		Path.Valid,
		{
			entry: ServeState;
			front: broadcast.Consumer;
			identity?: Identity.Valid;
			epoch?: bigint;
			source: Source;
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
	watchers = new Map<Path.Valid, Watcher>();

	/** Let go of one use of `watched`, the watcher of `path`. */
	unwatch(path: Path.Valid, watched: Watcher): void {
		if (--watched.users === 0 && this.watchers.get(path) === watched) this.watchers.delete(path);
	}
	/** Whether each logical front's read payload tracks keep a standby; see {@link ProducerOptions.standby}. */
	standby = false;
	/**
	 * The requests standbys hold open through a route other than the one a path resolves to, by
	 * path and route, counted: neither {@link forget} nor {@link closeUnheld} lets them go.
	 */
	standbyHolds = new Map<Path.Valid, Map<ServeState, number>>();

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

	// Both holds delay listings and proof of absence. Only a session delivering its
	// initial set can change the ranking of routes already available.
	snapshots = new Signal(new Map<Path.Valid, { session: number; offline: number }>());

	addSnapshot(prefix: Path.Valid, kind: "session" | "offline"): Dispose {
		const holds = this.snapshots.mutate((counts) => {
			const entry = counts.get(prefix) ?? { session: 0, offline: 0 };
			entry[kind]++;
			counts.set(prefix, entry);
			return entry;
		});
		return () => {
			this.snapshots.mutate((counts) => {
				holds[kind]--;
				if (!holds.session && !holds.offline) counts.delete(prefix);
			});
			this.settle(prefix);
		};
	}

	// A request still gathering routes cannot join a slot yet: a pin or follower sharing
	// that path can already be using a route that will lose when discovery settles.
	readonly waiting = new Map<Path.Valid, Set<() => void>>();

	waitForSources(path: Path.Valid, start: () => void): () => boolean {
		let pending = this.waiting.get(path);
		if (!pending) {
			pending = new Set();
			this.waiting.set(path, pending);
		}
		pending.add(start);
		return () => {
			if (!pending.delete(start)) return false;
			if (!pending.size && this.waiting.get(path) === pending) this.waiting.delete(path);
			return true;
		};
	}

	// The prefixes whose pending requests and followers may have lost their last reason to wait.
	#unsettled = new Set<Path.Valid>();

	/**
	 * Recheck pending requests and followers under the absolute `prefix` once the current task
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
				const waiting = this.waiting.get(next.path);
				if (waiting && this.sourcesSynced(next.path)) {
					this.waiting.delete(next.path);
					for (const start of waiting) start();
				}
				const slot = requests.get(next.path);
				if (slot && slot.handles.size > 0 && !slot.route.peek()) this.reroute(next.path, slot);
				if (slot) for (const absent of [...slot.absent]) absent();
				// A pinned slot waits detached.
				for (const other of [...(this.detached.get(next.path) ?? [])]) {
					for (const absent of [...other.absent]) absent();
				}
			}
		}
		this.#unsettled.clear();
	}

	/** Whether discovery can prove absence, including across reconnects. */
	synced(path: Path.Valid): boolean {
		const { total, discovery } = this.sessions.peek();
		if (!total || discovery !== total) return false;
		const snapshots = this.snapshots.peek();
		for (const prefix of coveringPrefixes(path)) if (snapshots.has(prefix)) return false;
		return true;
	}

	/** Route selection needs only the initial sets in flight, even with no sessions attached. */
	sourcesSynced(path: Path.Valid): boolean {
		const snapshots = this.snapshots.peek();
		for (const prefix of coveringPrefixes(path)) if (snapshots.get(prefix)?.session) return false;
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
		// Shutdown settles every request itself, including those released by closing servers.
		if (this.closed.peek() !== undefined) return;
		this.watchers.get(path)?.version.update((n) => n + 1);
		const slot = this.requests.peek().get(path);
		const detached = [...(this.detached.get(path) ?? [])];
		if (slot) this.reroute(path, slot);
		for (const other of detached) this.reroute(path, other);
		this.forget(path);
	}

	/** Release unanswered requests no wire waiter or local route still needs. */
	forget(path: Path.Valid): void {
		const pending = this.pending.get(path);
		if (!pending) return;
		const wanted = this.requests.peek().has(path) ? this.best(path) : undefined;
		const held = new Set<ServeState>();
		for (const slot of this.detached.get(path) ?? []) {
			if (slot.handles.size > 0 && slot.failover) held.add(slot.failover);
		}
		for (const server of pending) {
			if (server === wanted || server.demanding.has(path) || held.has(server)) continue;
			if (this.standbyHolds.get(path)?.has(server)) continue;
			const request = server.pending.get(path);
			if (request) server.forget(path, request);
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
		// A pending request may have lost its route just as another session attached.
		// Reconsider it at settlement, unless a pin or follower needs the route now.
		if (
			!current?.front &&
			slot.handles.size === slot.blind &&
			slot.pinned.size === 0 &&
			!this.sourcesSynced(path)
		) {
			const best = this.best(path);
			const answering = best instanceof ServeState ? current?.pending === best : slot.answer !== undefined;
			if (!answering || best instanceof broadcast.Consumer) {
				slot.route.set(undefined);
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
		source: Source | undefined,
	): void {
		// A slot it follows records a pending takeover in `failover`, so one the slot was taken
		// out of the table with is stale.
		const current = slot.route.peek();
		if (current?.pending) slot.route.set({ ...current, pending: undefined });
		if (identity === undefined) {
			if (source && this.serves(path, source, identity, true)) return;
			this.drop(path, slot, unroutable());
			return;
		}
		const entry = this.best(path, identity);
		if (entry instanceof broadcast.Consumer) {
			const local = entry;
			slot.failover = undefined;
			if (source === local) return;
			this.retain(path, slot, undefined);
			const epoch = this.filed.get(path)?.get(local)?.route.epoch;
			slot.route.set({ front: local, identity, epoch, source: local, local: true });
			return;
		}
		if (!entry) {
			slot.failover = undefined;
			if (source) this.drop(path, slot, unroutable());
			else slot.route.set(undefined);
			return;
		}
		if (entry === source && current?.front !== undefined && current.front.closed.peek() === undefined) {
			// Already on the cheapest, still answering: a takeover still pending speaks for nobody.
			slot.failover = undefined;
			return;
		}
		// An application's claim refuses a path this origin publishes, rather than ask its
		// handler for another job or hand out an answer it held from before: see
		// {@link ServeState.publishes}.
		if (entry.publishes(path)) {
			slot.failover = undefined;
			for (const closed of slot.handles) refusedRequests.add(closed);
			this.drop(path, slot, unroutable());
			return;
		}
		const served = entry.served.get(path);
		if (!served || served.closed.peek() !== undefined) {
			// Held by the slot, so the pending request outlives a forget.
			slot.failover = entry;
			entry.enqueue(path);
			if (!source) slot.route.set({ identity });
			// Its answer closed: readers park on the identity until the route answers again.
			else if (current?.front?.closed.peek() !== undefined) {
				slot.route.set({ identity, epoch: current?.epoch, source });
			}
			return;
		}
		slot.failover = undefined;
		this.retain(path, slot, served);
		const { epoch, claimed } = entry.route;
		slot.route.set({ front: served, identity, epoch, source: entry, claim: claimed });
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
		const entries = (): ServeState[] => {
			const ranked: { entry: ServeState; depth: number; route: WireRoute }[] = [];
			let depth = 0;
			for (const prefix of coveringPrefixes(path)) {
				for (const row of this.filed.get(prefix)?.copies(identity) ?? []) {
					const { key: entry, route } = row;
					if (!(entry instanceof ServeState) || (route.epoch ?? 0n) !== (epoch ?? 0n)) continue;
					if (!admitted(row, path)) continue;
					ranked.push({ entry, depth, route });
				}
				depth++;
			}
			ranked.sort(
				(a, b) => a.depth - b.depth || compareRoutes(a.route, b.route) || arrival(b.entry) - arrival(a.entry),
			);
			// A claim filed at nested exact paths is one route, however many of its filings admit the path.
			return [...new Set(ranked.map(({ entry }) => entry))];
		};
		const routes = new Signal<readonly object[]>(entries());
		const update = () => {
			const next = entries();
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
					if (
						ref instanceof ServeState &&
						ref.route.identity === identity &&
						(ref.route.epoch ?? 0n) === (epoch ?? 0n) &&
						this.serves(path, ref, identity, true)
					)
						return this.#requestThrough(path, ref, signal);
					return Promise.resolve(undefined);
				},
			},
			close: () => {
				if (closed) return;
				closed = true;
				unsubscribe();
				this.unwatch(path, watched);
			},
		};
	}

	/** The judge of each identity at each path, shared by the logical fronts serving it, counted. */
	readonly #judges = new Map<Path.Valid, Map<Identity.Valid, { judge: Judge; users: number; close: Dispose }>>();

	/**
	 * The judge of `identity` at `path`, for a logical front serving it to weigh its read payload
	 * tracks with, until the returned `close`: one per path and identity, so every front serving
	 * it shares the verdict. It watches the routes of the other identities there in turn while
	 * `identity` wins the path; see `rival.ts`. Mirrors the Rust front driver's rival.
	 */
	rivals(path: Path.Valid, identity: Identity.Valid): { judge: Judge; close: Dispose } {
		let judges = this.#judges.get(path);
		if (!judges) {
			judges = new Map();
			this.#judges.set(path, judges);
		}
		let held = judges.get(identity);
		if (!held) {
			let watch = this.watchers.get(path);
			if (!watch) {
				watch = { users: 0, version: new Signal(0) };
				this.watchers.set(path, watch);
			}
			watch.users++;
			const watched = watch;
			const judge = new Judge({
				changed: watched.version,
				holds: (rival) => this.holdsRival(path, identity, rival),
				route: (id) => this.rival(path, identity, id),
				identities: () => this.rivalIdentities(path, identity),
				request: ({ route }, signal) => {
					if (signal.aborted) return Promise.resolve(undefined);
					if (route instanceof ServeState) return this.#requestThrough(path, route, signal);
					return Promise.resolve(route instanceof broadcast.Consumer ? route : undefined);
				},
				demote: (rival) => {
					if (this.holdsRival(path, identity, rival)) this.demote(path, identity, rival.identity);
				},
			});
			const created = { judge, users: 0, close: () => {} };
			created.close = () => {
				judge.close();
				this.unwatch(path, watched);
			};
			held = created;
			judges.set(identity, held);
		}
		held.users++;
		const used = held;
		let closed = false;
		return {
			judge: used.judge,
			close: () => {
				if (closed) return;
				closed = true;
				if (--used.users > 0) return;
				if (judges.get(identity) === used) judges.delete(identity);
				if (judges.size === 0 && this.#judges.get(path) === judges) this.#judges.delete(path);
				used.close();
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
		entry: ServeState,
		signal: AbortSignal,
	): Promise<broadcast.Consumer | undefined> {
		if (signal.aborted) return undefined;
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
			const served = entry.served.get(path);
			if (served) this.closeUnheld(path, served);
		};
		if (signal.aborted) release();
		else signal.addEventListener("abort", release, { once: true });
		let wake = () => {};
		const woken = () => wake();
		signal.addEventListener("abort", woken, { once: true });
		try {
			return await this.#awaitServed(path, entry, signal, (resolve) => {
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
		for (const entry of this.standbyHolds.get(path)?.keys() ?? []) if (entry.served.get(path) === front) return;
		for (const slot of this.detached.get(path) ?? []) if (slot.retired === front) return;
		front.close();
	}

	/**
	 * Whether the identity `source` served under `identity` still serves `path`. Under an
	 * identity any route of it does, unless `exact` asks for `source` itself; without one only
	 * `source` does, since nothing says another serves the same bytes.
	 */
	serves(path: Path.Valid, source: Source, identity: Identity.Valid | undefined, exact: boolean): boolean {
		for (const prefix of coveringPrefixes(path)) {
			const ranking = this.filed.get(prefix);
			if (!ranking) continue;
			if (exact || identity === undefined) {
				// `source` here always resolved through a filing this path admits, or comes from
				// `alternates`, which lists only such: every filing of one source carries its handle's
				// one limit, so this admission check never fails. It stays as a guard.
				const row = ranking.get(source);
				if (row && row.route.identity === identity && (!row.exact || prefix === path) && admitted(row, path))
					return true;
			} else {
				let hidden = false;
				for (const row of ranking.of(identity, path)) {
					if ((!row.exact || prefix === path) && admitted(row, path)) return true;
					hidden ||= row.only !== undefined;
				}
				// A copy from an exact handle can stand in the identity's place without serving the
				// path, ahead of a lower copy of the identity that does: look past it.
				if (hidden)
					for (const row of ranking.copies(identity))
						if ((!row.exact || prefix === path) && admitted(row, path)) return true;
			}
		}
		return false;
	}

	/** The publisher identity a request for `path` resolves through, when one serves it. */
	identity(path: Path.Valid): Served | undefined {
		const ref = this.best(path);
		if (!ref) return undefined;
		const route = ref instanceof ServeState ? ref.route : this.filed.get(path)?.get(ref)?.route;
		return route && { ref, route };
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
	restart(entry: ServeState): void {
		for (const path of entry.served.keys()) {
			const joined = this.requests.peek().get(path);
			const slots = [...(this.detached.get(path) ?? [])];
			if (joined) slots.push(joined);
			for (const slot of slots) {
				const current = slot.route.peek();
				if (
					!current?.front ||
					current.front.closed.peek() !== undefined ||
					current.source !== entry ||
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
	refuse(path: Path.Valid, entry: ServeState, err: Error): void {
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
		if (this.best(path) !== entry) {
			if (!entry.publishes(path)) return;
			const refused = entry.route.identity;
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

	// A local broadcast and an originated dynamic at one path compete on cost, as they do for requests.
	#advertisements(path: Path.Valid): Advertised[] | undefined {
		const ranking = this.offered.get(path);
		if (!ranking) return undefined;
		const rows = [...ranking.values()].sort(
			(a, b) =>
				Number((a.route.above ?? 0n) - (b.route.above ?? 0n)) ||
				compareRoutes(a.route, b.route) ||
				Number(b.exact) - Number(a.exact) ||
				routeHops(a.route) - routeHops(b.route) ||
				b.arrival - a.arrival,
		);
		return rows.map(present);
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
	 * Whether a claim of `identity` serving `path` refuses a new request pinned to it, because
	 * this origin publishes the path under another identity (see {@link publishes}).
	 */
	refuses(path: Path.Valid, identity: Identity.Valid): boolean {
		const winner = this.best(path, identity);
		return winner instanceof ServeState && winner.publishes(path);
	}

	/**
	 * Whether an announced local broadcast of another identity than `identity` wins `path`, so a
	 * request reaching a claim of `identity` for it can only be pinned to that identity. Another
	 * epoch of `identity` continues its stream, so it does not count. Mirrors the Rust `publishes`.
	 */
	publishes(path: Path.Valid, identity: Identity.Valid | undefined): boolean {
		const local = this.local.get(path);
		return (
			local !== undefined &&
			this.filed.get(path)?.get(local)?.route.identity !== identity &&
			this.best(path) === local
		);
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
		const entry = this.best(path);
		if (entry instanceof broadcast.Consumer) {
			const local = entry;
			// Nothing reads a remote front the local broadcast replaced, so close its session subscription.
			this.releaseMaterialized(path);
			const advertised = this.filed.get(path)?.get(local)?.route;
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
		const identity = entry?.route.identity;
		const epoch = entry?.route.epoch;
		if (cached && cached.entry === entry && cached.identity === identity && cached.epoch === epoch) return cached;
		if (!entry) {
			this.releaseMaterialized(path);
			return slot.answer ? { front: slot.answer } : undefined;
		}

		const served = entry.served.get(path);
		if (served && served.closed.peek() === undefined) {
			const claim = entry.route.claimed;
			const resolution = { entry, front: served, identity, epoch, source: entry, claim };
			this.materialized.set(path, resolution);
			if (cached && cached.front !== served) this.closeUnheld(path, cached.front);
			return resolution;
		}

		entry.enqueue(path);
		// The same identity and epoch over another route: the old front serves until the new one
		// answers. An older epoch never stands in for a newer one.
		const kept = cached?.identity === identity && (cached?.epoch ?? 0n) === (epoch ?? 0n) ? cached : undefined;
		return {
			front: kept?.front,
			identity,
			epoch: kept?.epoch,
			source: kept?.source,
			claim: kept?.claim,
			pending: entry,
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

	/**
	 * Every change to the routes at or beneath `prefix`; see {@link Consumer.routes}.
	 *
	 * {@link Consumer} and {@link Producer} both have it. It is optional only so implementations
	 * of this interface written against 0.22.x still compile; it becomes required at the next
	 * breaking release.
	 */
	routes?(prefix?: Path.Valid, options?: Announce.Options): Announce.Routes;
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
	identity?: {
		/** The stable identity to serve. */
		id: Identity.Valid;
		/** The restart counter, higher than every epoch this identity announced before. */
		epoch: bigint;
	};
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
	 *
	 * On, while such a track is read, the origin also watches one other identity at its path, a
	 * rival, through a metadata-only subscription per such track, judging the identity once for
	 * every handle that reads it there. Once no track read from the identity an unpinned request for
	 * the path resolves to shows a new frame for the readers' current budget while the rival reports
	 * one, each such track's standby first sweeps its identity's other routes, watching each a full
	 * budget, so a healthy route behind stalled ones keeps the path. Only if none delivers, and the
	 * rival reports again, does the rival replace the silent identity at the path for unpinned
	 * requests, followers, and listings: followers move to it as to any replacement. That holds,
	 * readers or not, until the rival's last route at the path leaves or stops serving it, or the
	 * silent identity's last route there leaves or announces a newer epoch. When neither shows a new
	 * frame for a while, the next other identity takes its turn as the rival, each pass reaching every
	 * one at the path when it began (one arriving since waits for the next), the patience doubling
	 * after each pass until either shows a new frame again. Only a
	 * local broadcast or a route that carries the identity its publisher named (moq-lite-07) and was
	 * announced at the path itself is watched or judged: an older hop, even one a lite-07 relay
	 * forwards since, would fetch the payload a metadata probe skips, and a claim covering the path
	 * from above would start work on demand. Both quiet moves nothing, and a request pinned to the
	 * silent identity still resolves it. The verdict is this origin's alone: the claims it forwards to
	 * moq-lite-07 peers keep their order.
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
			// A peer's route no broadcast may be published at, or one that overflows the path bounds
			// once rooted, is skipped: `receive` would refuse it (see `publishPath`), and that throw
			// would end discovery for the whole session.
			accepts: (prefix) => {
				const path = Path.tryJoin(this.#scope.root, prefix);
				if (path === undefined || unpublishable(path) !== undefined) return false;
				// The wire still counts escaped `/`s, which `receive` checks when it encodes the path.
				return Path.check(path) === undefined && this.#scope.overlaps(path);
			},
			attach: (discovery) => this.#attach(discovery),
			snapshot: (prefix, kind = "session") => {
				if (this.#borrowed?.closed) return () => {};
				// A narrowed handle holds only the subtrees it lists, not other handles' siblings.
				this.#scope.prefix(prefix);
				const holds = this.#scope
					.listed(prefix)
					.toArray()
					.map((member) => this.#state.addSnapshot(member.text as Path.Valid, kind));
				return this.#hold(() => {
					for (const release of holds) release();
				});
			},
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
	 * path beneath it, as is a moq-lite-07 claim shown beneath the prefix it was made at, each such
	 * filing serving only its own path. A plain listing for a reader limited to a deeper exact
	 * path, such as `room/a/b` beneath a peer's claim on `room`, then shows nothing, though its
	 * request is served; a covering listing shows the claim.
	 *
	 * The limit stays local: a peer of any version is told each filing as a claim on the prefix it
	 * is filed at, and on moq-lite-07 how far beneath the claim's own prefix it lies. A request it
	 * sends beneath an exact path is refused here, or answered by another route covering it.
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
		const announced = () => this.#state.local.get(path) === front;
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
			info: () => (announced() ? info : undefined),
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
		this.#state.local.set(path, front);
		this.#state.file(path, front, route, true, { only: this.#state.created.get(path)?.only });
		this.#state.refreshBeneath(path);
	}

	#retractExact(path: Path.Valid, front: broadcast.Consumer): void {
		if (this.#state.local.get(path) !== front) return;
		this.#state.local.delete(path);
		this.#state.file(path, front, undefined, true);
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
		const server = new ServeState(this.#scope.root, prefix, route, this.#state.pending);
		server.onChange = (path) => this.#state.refresh(path);
		server.onReject = (path, err) => this.#state.refuse(path, server, err);
		if (publishes) {
			server.publishes = (path) => this.#state.publishes(path, server.route.identity);
			server.onDemand = true;
		}
		// With exact paths, a claim made here, or a peer's shown beneath the prefix it was made at,
		// is filed at every exact path it covers, as Rust's `filed_exact` spreads it.
		const spreads = (route: WireRoute) => originated || (route.above ?? 0n) > 0n;
		let filed = this.#scope.filed(prefix, spreads(route));
		if (filed.length === 0) throw new Error("prefix is outside the origin scope");
		// A claim from a handle limited to exact paths carries the limit. Made here, or shown beneath
		// the prefix it was made at, each filing serves only its own path (Rust's
		// `serves_only_its_prefix`), as the current route's Above says.
		const exact = this.#scope.exact && this.#scope;
		const file = () => {
			for (const [at, below] of filed) {
				const route = server.route;
				const lowered = below === 0n ? route : { ...route, above: (route.above ?? 0n) + below };
				const alone = exact && (originated || (lowered.above ?? 0n) > 0n) ? at : undefined;
				this.#state.file(at, server, lowered, originated, exact ? { only: exact, alone } : undefined);
			}
		};
		// A peer's claim whose Above crosses zero spreads over the exact paths beneath, or stops
		// spreading: the filings it leaves are withdrawn before the rest are filed again.
		const refile = (next: WireRoute) => {
			if (!exact || spreads(next) === spreads(server.route)) return;
			const refiled = this.#scope.filed(prefix, spreads(next));
			const kept = new Set(refiled.map(([at]) => at));
			for (const [at] of filed) {
				if (kept.has(at) || !inserted) continue;
				this.#state.file(at, server, undefined, originated);
				this.#state.refreshPrefix(at);
			}
			filed = refiled;
		};
		const refresh = () => {
			for (const [at] of filed) this.#state.refreshPrefix(at);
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
		const own = filed.some(([, below]) => below === 0n);
		server.cost = () =>
			own && inserted && this.#state.closed.peek() === undefined ? server.route.cost : undefined;
		const insert = () => {
			open();
			if (inserted) return;
			if (own && server.undercuts(server.route.cost)) throw unroutable();
			// Stamp once before ranking the same claim at each of its filings.
			receive(server);
			file();
			inserted = true;
			refresh();
		};
		// Take the entries out of the table, then end (or renew) the server before the requests
		// beneath them reroute, so none of them resolves through an answer it already gave.
		const remove = (reset: () => void) => {
			if (inserted) {
				inserted = false;
				for (const [at] of filed) this.#state.file(at, server, undefined, originated);
			}
			reset();
			refresh();
		};
		// A received route torn down by any path (its handle, or the scoped handle it came through)
		// was lost with its session; only its announcer ending it on the wire withdraws it.
		let lost = !originated;
		const release = this.#hold(() => {
			if (!ended) server.lost = lost;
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
			const previous = server.route;
			const restart = previous.identity !== next.identity;
			if (inserted && restart) this.#state.restart(server);
			refile(next);
			server.route = next;
			if (!inserted) return;
			if (restart || (previous.epoch ?? 0n) !== (next.epoch ?? 0n)) receive(server);
			// Reset can reroute synchronously. Publish every filing before releasing old answers.
			file();
			if (restart) server.reset();
			refresh();
		};

		const publisher = publishes ? this : undefined;
		return makeClaim(
			{
				identity: () => server.route.identity as Identity.Valid,
				announce: insert,
				withdraw: () => {
					if (ended || !inserted) return;
					remove(() => server.reset());
				},
				announced: () => inserted && this.#state.closed.peek() === undefined,
				change: (changed) => {
					const next = WireRoute.normalize({ ...server.route, ...changed });
					if (own && next.cost !== server.route.cost && server.undercuts(next.cost)) throw unroutable();
					update(next);
				},
				close: release,
				end: () => {
					lost = false;
					release();
				},
				info: () => (inserted && this.#state.closed.peek() === undefined ? server.route : undefined),
				update: (next) => {
					// A route naming no identity keeps the one it serves.
					const named = WireRoute.normalize(next);
					update(
						named.identity === undefined
							? { ...named, identity: server.route.identity, epoch: server.route.epoch }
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
		return Signal.race(this.#state.requests, this.#state.routes, this.#state.sessions);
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

	/** Every change to the routes at or beneath `prefix`; see {@link Consumer.routes}. */
	routes(prefix?: Path.Valid, options?: Announce.Options): Announce.Routes {
		return this.#reader.routes(prefix, options);
	}

	/** Coalesced route changes at or beneath `prefix`; see {@link Consumer.wireRoutes}. @internal */
	wireRoutes(prefix?: Path.Valid, options?: Announce.Options): announce.WireRoutes {
		return this.#reader.wireRoutes(prefix, options);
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
		for (const waiting of this.#state.waiting.values()) {
			for (const start of waiting) start();
		}
		this.#state.waiting.clear();
		for (const watch of this.#state.watchers.values()) watch.version.update((n) => n + 1);
		// Cleared before the broadcasts close, so each route's synchronous retraction finds
		// nothing left to rebuild rather than rebuilding the table once per route.
		const created = this.#state.created;
		this.#state.created = new Map();
		this.#state.clearRoutes();
		for (const entry of created.values()) retire(entry);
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
	synced: Getter<boolean>,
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

	/** Whether this follower has processed its sources' initial announcements and resolved any matching claim. */
	readonly synced: Getter<boolean>;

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
		synced: Getter<boolean>,
		closed: GetPromise<Error | null>,
		dispose: Dispose,
	) {
		this.path = path;
		this.active = active;
		this.synced = synced;
		this.closed = closed;
		this.#dispose = dispose;
	}

	static {
		makeFollowing = (path, active, synced, closed, dispose) => new Following(path, active, synced, closed, dispose);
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
		return this.#state.best(path) !== undefined;
	}

	/**
	 * Resolve one publisher identity serving `path`, pinned to `identity` when given.
	 *
	 * Unless pinned, each lookup waits for covering sessions' initial announcements so
	 * local and peer routes rank together. A cold path can cost a round trip even locally.
	 * The request owns discovery of its path until closed and retries route churn while
	 * pending. It fails `Unroutable` once at least one session is attached and every
	 * session's discovery has synced without a route for it, and can use a session without
	 * discovery instead. While reconnecting, available routes still work and missing paths wait.
	 * Once resolved it keeps that identity, ending when the identity stops serving.
	 * Use {@link follow} to move on to the next one. Await
	 * `request.broadcast()` for the broadcast, or the error ending it first.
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
	 * Unless pinned, the first identity waits for covering sessions' initial announcements.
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
		const untrack = this.#state.track(absolute);
		let previous = this.#state.identity(absolute);
		const active = new Signal<broadcast.Consumer | undefined>(undefined);
		const closed = new Once<Error | null>();
		let current: Requesting | undefined;
		// Watch without joining a slot until the first route can be ranked. An empty
		// origin may acquire a session after the follower opens.
		let discover: Dispose | undefined;
		let cancel: Dispose | undefined;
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
			untrack();
			cancel?.();
			discover?.();
			this.#state.unwatch(absolute, watched);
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
			subscriptions.push(next.active.subscribe((value) => active.set(value)));
			subscriptions.push(next.closed.subscribe((error) => ended(error, next)));
			ended(next.closed.peek(), next);
		};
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
			if (!current && identity === undefined && next && !this.#state.sourcesSynced(absolute)) {
				cancel ??= this.#state.waitForSources(absolute, changed);
				return;
			}
			cancel?.();
			cancel = undefined;
			if (!current && !next && identity === undefined) return;
			const had = previous !== undefined;
			const same = previous && next && sameIdentity(previous, next);
			previous = next;
			if (!current || (next ? !same || current.closed.peek() !== undefined : had)) {
				replace(this.#resolve(path, identity, true));
				discover?.();
				discover = undefined;
			}
		};
		try {
			discover = this.#state.watch([absolute]);
			unwatch = watched.version.subscribe(changed);
			changed();
		} catch (error) {
			finish(error instanceof Error ? error : new Error(String(error)));
			throw error;
		}

		const synced = new Derived(
			[this.#state.snapshots, this.#state.sessions, closed, active, watched.version],
			(snapshots, sessions, end, value) => {
				if (end !== undefined) return true;
				if (sessions.discovery !== sessions.total) return false;
				for (const prefix of coveringPrefixes(absolute)) if (snapshots.has(prefix)) return false;
				// Discovery can finish while an announced handler is preparing its answer.
				if (value) return true;
				if (identity === undefined) return !this.#state.identity(absolute);
				return !(this.#state.best(absolute, identity) instanceof ServeState);
			},
		);
		return makeFollowing(path, active, synced, closed, () => finish(null));
	}

	// One resolution of `path`. A follower's (`announced`) takes only an announced front and
	// never reports absence: {@link follow} retries it on the next identity instead.
	#resolve(path: Path.Valid, identity: Identity.Valid | undefined, announced: boolean): Requesting {
		const relative = path;
		path = this.#scope.path(path);
		nameable(path);
		const closed = new Once<Error | null>();
		if (this.#state.closed.peek() !== undefined) {
			closed.set(this.#state.closed.peek() ?? null);
			return makeRequesting(relative, new Signal<broadcast.Consumer | undefined>(undefined), closed, () => {});
		}

		// Opening interest can synchronously start a covering snapshot.
		const untrack = this.#state.track(path);
		const stop = this.#state.watch([path]);
		const unwatch = () => {
			stop();
			untrack();
		};
		const join = () => this.#join({ relative, path, identity, announced, closed, unwatch });
		if (announced || identity !== undefined || this.#state.sourcesSynced(path)) return join();

		const active = new Signal<broadcast.Consumer | undefined>(undefined);
		let release = () => {
			if (!cancel()) return;
			unwatch();
			closed.set(this.#state.closed.peek() ?? null);
		};
		const start = () => {
			if (this.#state.closed.peek() !== undefined) return release();
			cancel();
			const request = join();
			active.set(request.active.peek());
			const stop = request.active.subscribe((front) => active.set(front));
			release = () => {
				stop();
				request.close();
				active.set(undefined);
			};
		};
		const cancel = this.#state.waitForSources(path, start);
		return makeRequesting(relative, active, closed, () => release());
	}

	#join({
		relative,
		path,
		identity,
		announced,
		closed,
		unwatch,
	}: {
		relative: Path.Valid;
		path: Path.Valid;
		identity: Identity.Valid | undefined;
		announced: boolean;
		closed: Once<Error | null>;
		unwatch: Dispose;
	}): Requesting {
		const requests = this.#state.requests.peek();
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
		const joined = slot !== undefined;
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
		slot.handles.add(closed);
		// Counted, not subscribed: serving sessions decide blindness from the live discovery state.
		if (!announced) slot.blind += 1;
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
		// Stops following the routes the logical front's standbys watch, and its rival.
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
				// The other identity at the path, for a front serving the one the path resolves to: a
				// verdict moves the requests that resolve the path, not those naming another identity.
				const rivals =
					front &&
					(carried || resolution?.claim) &&
					this.#state.standby &&
					pin === undefined &&
					resolution?.identity !== undefined
						? this.#state.rivals(path, resolution.identity)
						: undefined;
				closeAlternates = () => {
					alternates?.close();
					rivals?.close();
				};
				alternatesEpoch = alternates?.epoch ?? (() => {});
				logical =
					front && (carried || resolution?.claim)
						? new Front(superseded, alternates?.alternates, rivals?.judge)
						: undefined;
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
					hooks.stampIdentity(handle, resolution?.identity, resolution?.epoch);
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
		else if (joined && !route.peek()) this.#state.reroute(path, taken);
		if (!announced) absent();
		return makeRequesting(relative, active, closed, release);
	}

	/**
	 * The paths announced at or beneath `prefix`, relative to the root, within this handle's
	 * scope. Each path first appears as `present` unless withdrawn before the reader sees it.
	 * Another identity taking a path over keeps it present;
	 * {@link follow} it to see the broadcast change. A local broadcast appears once it announces,
	 * exactly as a peer sees it. Only routes at or beneath the prefix are listed, unless
	 * `options.covering` also asks for every route whose subtree overlaps it, a broadcast
	 * included. The stream ends when the origin closes or the consumer is closed. Hidden routes
	 * are left out unless `options.hidden` opts in (see {@link Announce.Options}). While open, it
	 * watches the prefix: a `consume` session asks its peer for announcements there. Throws
	 * {@link Path.InvalidPrefix} for a prefix holding a `*`.
	 */
	announced(prefix: Path.Valid = Path.empty(), options?: Announce.Options): Announce.Consumer {
		return announce.list(this.wireRoutes(prefix, options));
	}

	/**
	 * Every change to the routes at or beneath `prefix`, coalesced per prefix, for code that
	 * ranks, forwards, or reports routes: a route changing in place is an `update`, such as one
	 * starting or stopping to drain (see {@link RouteInfo.draining}), and another identity serving
	 * a prefix a `restart`. The prefix, options and the watch are as for {@link announced}.
	 */
	routes(prefix: Path.Valid = Path.empty(), options?: Announce.Options): Announce.Routes {
		return announce.routes(this.wireRoutes(prefix, options));
	}

	/**
	 * {@link routes} with each route as the origin and sessions carry it.
	 *
	 * @internal
	 */
	wireRoutes(prefix: Path.Valid = Path.empty(), options?: Announce.Options): announce.WireRoutes {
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
		// Where the members strictly beneath `path` start in `sorted`: those that start `path/`.
		const lowerBound = (path: Path.Valid) => {
			if (path === Path.empty()) return 0;
			const below = `${path}/`;
			let lo = 0;
			let hi = sorted.length;
			while (lo < hi) {
				const mid = (lo + hi) >>> 1;
				if (sorted[mid] < below) lo = mid + 1;
				else hi = mid;
			}
			return lo;
		};
		const under = (path: Path.Valid, head: Path.Valid | undefined) =>
			head !== undefined && (path === Path.empty() || head.startsWith(`${path}/`));
		const beneath = (path: Path.Valid) => {
			if (path === Path.empty() || named.has(path)) return sorted.length > 0;
			return under(path, sorted[lowerBound(path)]);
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
		// A covering listing folds every ancestor into the same root row. A beneath-only
		// listing sees at most the root filing itself, even on a change above it.
		const coveringRoot = root !== Path.empty() && reach !== "beneath" && heads.length > 0;
		const close = coveringRoot ? this.#state.track(root) : () => {};
		// Where an absolute path presents: beneath the root by its relative path, at or above it as
		// the empty path, and anywhere else not at all.
		const key = (path: Path.Valid): Path.Valid | undefined => {
			const relative = Path.stripPrefix(root, path);
			if (relative !== null) return relative;
			return Path.hasPrefix(path, root) ? Path.empty() : undefined;
		};
		// One limited to exact paths shows only while it serves a path at or beneath `from` that
		// this scope may ask for, as the rows a peer is told keep it.
		const sharing = (from: Path.Valid, { only, alone }: Filing) => scope.shares(from, only, alone);
		// A row above the listed members serves the listing only through them: from each one
		// beneath it, an exact listing asking for that member itself.
		// A member is never beneath another, so a named path has none beneath it. Otherwise the members
		// beneath it are the sorted run starting `path/`, looked up rather than scanned per row.
		const above = (path: Path.Valid, filing: Filing) => {
			const { only, alone } = filing;
			if (!only) return true;
			if (named.has(path)) return sharing(path, filing);
			let index = lowerBound(path);
			if (!under(path, sorted[index])) return sharing(path, filing);
			for (; under(path, sorted[index]); index++) {
				const head = sorted[index];
				if ((reach !== "above" || only.admits(head)) && scope.shares(head, only, alone)) return true;
			}
			return false;
		};
		// The root's row stands for a request at the root where the root is itself a listed member,
		// which this scope may then ask for: only one that serves the root, as a request there
		// resolves. Otherwise it serves the listing only through its members, as a row above them.
		// With no member, nothing is seen at all.
		const rooted = (filing: Filing) => {
			if (!filing.only) return true;
			return named.has(root)
				? (reach === "above" ? filing.only.admits(root) : true) && sharing(root, filing)
				: above(root, filing);
		};
		const at = (path: Path.Valid): Presented | undefined => {
			if (key(path) === Path.empty()) path = root;
			if (!seen(path)) return undefined;
			const covers = path === root && coveringRoot;
			const keep = path === root ? rooted : (filing: Filing) => above(path, filing);
			const front = covers ? this.#state.front(root) : this.#state.filed.get(path);
			if (!front) return undefined;
			const prefixes = covers ? undefined : [path];
			const row = this.#state.demoting<Filing & { readonly key: Source }>(
				path,
				(skip) => {
					const first = front.best(skip);
					// A limited copy may hide another filing this reader can see.
					return first && (!keep(first) || front.limited)
						? bestAmong(path, this.#state.filed, (f) => !skip?.has(f.route.identity) && keep(f), prefixes)
						: first;
				},
				(id) => bestAmong(path, this.#state.filed, keep, prefixes, { id }),
			);
			return row && present(row);
		};
		return {
			key,
			close,
			at,
			all: () => {
				const next = new Map<Path.Valid, Presented>();
				for (const path of this.#state.order()) {
					const relative = key(path);
					if (relative === undefined || next.has(relative) || !seen(path)) continue;
					const row = at(path);
					if (row) next.set(relative, row);
				}
				return next;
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
						producer.append({
							prefix: path,
							kind: "restart",
							route: snap.route,
							old: prev.route,
							lost: prev.lost?.() ?? false,
						});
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

				await Signal.race(this.#state.routes, this.#state.snapshots, producer.closed);

				if (producer.closed.peek() !== undefined) return;
			}
		} catch {
			// The reader closed between the check and an append; nothing left to do.
		} finally {
			unlisten();
			view.close();
		}
		producer.close();
	}

	/**
	 * The announced local broadcast at `path`, when it beats the originated routes there.
	 * Resolves through the originated rankings: a peer never sees received routes.
	 */
	#local(path: Path.Valid, identity?: Identity.Valid): broadcast.Consumer | undefined {
		if (!this.#state.local.has(path)) return undefined;
		const best = this.#state.best(path, identity, this.#state.offered);
		return best instanceof broadcast.Consumer ? best : undefined;
	}

	/**
	 * Resolve `path` for serving: an announced local broadcast, or wait for an originated
	 * dynamic to accept it. Fails with {@link OriginState.miss} when nothing here can serve the path.
	 */
	async #demand(path: Path.Valid, identity?: Identity.Valid, signal?: AbortSignal): Promise<broadcast.Consumer> {
		signal?.throwIfAborted();
		// Nothing can be published at such a path, so a peer's request for one is refused here
		// rather than handed to a claim whose answer would throw.
		if (unpublishable(path) !== undefined) throw unroutable();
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
				const server = this.#state.best(path, identity, this.#state.offered);
				if (server instanceof broadcast.Consumer) return server;
				if (!server) throw this.#state.miss(path, identity);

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
						if (identity !== undefined && server.route.identity !== identity) throw unroutable();
						const winner = this.#state.best(path, identity, this.#state.offered);
						const closed = server.closed.peek();
						if (closed !== undefined && !winner) throw closed ?? unroutable();
						// Released by an identity change, which also dropped this pass's count: ask again.
						if (server.resets !== resets) break;
						const served = server.served.get(path);
						const live = served?.closed.peek() === undefined ? served : undefined;
						const rejected = server.rejected.get(path);
						if (!live && !rejected && !server.pending.has(path)) {
							// A job released this request without answering it. An unpinned peer must
							// subscribe again once the job's own announcement reaches it.
							if (identity !== undefined && winner instanceof broadcast.Consumer) return winner;
							throw unroutable();
						}
						// Even an answer or refusal delivered this turn belongs to the old winner.
						if (winner !== server) break;
						if (live) return live;
						if (rejected) throw rejected;
						await race([Signal.race(server.settled, server.closed, this.#state.routes), cancelled]);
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
