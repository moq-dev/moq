/**
 * Broadcast announcement streams: which broadcast paths are available under a scope.
 *
 * @module
 */
import { type Dispose, type GetPromise, type Getter, Once, Signal } from "@moq/signals";
import { type RouteInfo, routeInfo, type WireRoute } from "./hop.ts";
import type * as Path from "./path.js";
import type { Count } from "./util/count.ts";

/**
 * A route over a prefix, delivered inside an {@link Event}.
 *
 * An announcement is always a prefix, never a broadcast: a route claims that
 * {@link prefix} and every path beneath it can be served. By convention a publisher
 * announces each broadcast's exact path, so enumerating routes enumerates broadcasts;
 * resolve one with the origin's `request(path)`. List a narrower prefix, or filter the
 * announced paths locally, to follow a subset.
 *
 * @public
 */
export interface Announce {
	/**
	 * The prefix the route covers, relative to the origin (for a session, its URL path).
	 */
	prefix: Path.Valid;
	/** Hops and cost of the route; on a retraction, its last advertised values. */
	route: RouteInfo;
}

/**
 * An {@link Announce} as the origin and sessions carry it, with the route's internal metadata.
 *
 * @internal
 */
export type Routed = Omit<Announce, "route"> & { route: WireRoute };

/**
 * What an announcement listing yields: a path becoming present or absent.
 *
 * `present`: a route now covers the path, which was absent; it may arrive unavailable (see
 * {@link RouteInfo.available}). `absent`: no route covers the path any more, whether its origin
 * withdrew it or this side let go of it; carries its last advertised route.
 *
 * Another identity taking a path over keeps it present, and a change in availability is not
 * reported: follow it with the origin's `follow(path)` to see the broadcast change.
 *
 * @public
 */
export type Event = {
	/** Whether a route now covers the path (`present`) or no longer does (`absent`). */
	kind: "present" | "absent";
} & Announce;

/**
 * How the route covering a prefix changed, as {@link Routes} reports it.
 *
 * `start`: a route now covers the prefix. `update`: the route covering it changed in place: its
 * cost, its availability, whether it drains, or something it does not show, such as the path it
 * takes. `restart`: another identity now serves the
 * prefix, so drop what was resolved there and request afresh. `end`: its origin withdrew it, and
 * no route covers the prefix any more. `offline`: this side let go of it, and no route covers the
 * prefix any more; its origin may still serve it.
 *
 * @public
 */
export type RouteEvent = {
	/** How the route covering the prefix changed, as listed above. */
	kind: "start" | "update" | "restart" | "end" | "offline";
} & Announce;

/**
 * Coalesced changes to a route as the origin and sessions carry them, for code that forwards or
 * routes them.
 *
 * `start`: a route now covers the prefix. `update`: the route covering it changed hops, cost,
 * or availability, in place. `restart`: another identity now serves the prefix. `end`: the
 * origin withdrew it, and no route covers it any more. `offline`: this side let go of it,
 * and no route covers it any more.
 *
 * @internal
 */
export type WireRouteEvent = Routed &
	({ kind: "start" | "update" } | { kind: "restart"; old: WireRoute; lost: boolean } | { kind: "end" | "offline" });

/**
 * Options for an announcement stream.
 *
 * @public
 */
export interface Options {
	/**
	 * Also report hidden routes: those with a path segment starting with `.` below the
	 * listed prefix. Hidden routes are left out by default, so a platform can add
	 * `.`-named broadcasts (stats, internal routes) without them turning up in apps that
	 * list everything. Subscribing to a hidden path by name works either way.
	 */
	hidden?: boolean;

	/**
	 * Also report every route that could serve a path in scope, not just those at or beneath
	 * the listed prefix. A route is a prefix serving everything beneath it, so listing
	 * `room/lobby` still reports a route at `room`, which can serve it. A broadcast serves only
	 * its own path, yet is reported too, since it shadows broader routes beneath it, as in Rust. Code that routes or forwards needs these;
	 * listing broadcasts does not. Requests resolve through covering routes either way.
	 */
	covering?: boolean;

	/**
	 * Report only the routes that could serve the listed prefix itself, those at or above it,
	 * and none beneath it; synced once no session owes an initial set at or above it. Implies
	 * `covering`. For code asking whether a path is reachable, as a request resolves it, not
	 * what lies beneath it. Mirrors the private lookup listing in rs/moq-net.
	 *
	 * @internal
	 */
	lookup?: boolean;
}

/**
 * Options for a route stream, which forwarding code reads.
 *
 * @internal
 */
export interface RouteOptions extends Options {
	/**
	 * Report each origin node's claim at a path as its own route, rather than only the one the
	 * session ranks best, so the origin it feeds ranks every candidate as rs/moq-net's does. Only
	 * lite-07 carries more than one route per path on a stream.
	 */
	claims?: boolean;

	/**
	 * Holds one on this count while the stream is unsynced, from the turn it falls behind, and for
	 * good once it fails first: a failed request never delivered its initial set.
	 */
	announcing?: Count;
}

// An explicit withdrawal must still reach the reader before a fresh start.
type Pending = WireRouteEvent | (Routed & { kind: "reannounce"; gone: "end" | "offline"; old: WireRoute });

function coalesce(prev: Pending | undefined, event: WireRouteEvent): Pending | undefined {
	if (!prev) return event;
	const { prefix, route, kind } = event;
	if (kind === "end" || kind === "offline") {
		switch (prev.kind) {
			case "start":
				return undefined;
			case "restart":
				return { prefix, route: prev.old, kind: prev.lost ? "offline" : kind };
			case "reannounce":
				return { prefix, route: prev.old, kind: prev.old.identity === prev.route.identity ? kind : prev.gone };
			default:
				return event;
		}
	}

	switch (prev.kind) {
		case "end":
		case "offline":
			return { prefix, kind: "reannounce", old: prev.route, gone: prev.kind, route };
		case "restart":
			// Back to the stream the reader holds before it saw the takeover.
			if (route.identity !== undefined && route.identity === prev.old.identity && route.epoch === prev.old.epoch)
				return { prefix, kind: "update", route };
			return { ...prev, route };
		case "start":
		case "reannounce":
			return { ...prev, route };
		case "update":
			return event;
	}
}

/** Reactive backing state shared by announcement producers and consumers. */
class AnnounceState {
	queue = new Map<string, Pending>();
	// Keep a cursor across reads to avoid rescanning deleted entries.
	cursor = this.queue.entries();
	closed = new Once<Error | null>();
	synced = new Signal(false);
	// The queued events still to read before the stream counts as synced, or undefined
	// while the initial set is still arriving.
	owed: Set<string> | undefined;
	// What counts the stream while it is unsynced, and its hold there.
	announcing?: Count;
	unsynced?: Dispose;
	// A reader holds the last event it took before syncing until it asks for the next
	// one, so whatever it does with that event lands before synced flips.
	reading = false;
	// Open consumer handles; the stream is wanted while any is.
	consumers = 0;
	wanted = new Signal(false);

	// Readers wait only while the queue is empty. Share one wakeup until an append,
	// close or release makes them recheck, without a signal flush per event.
	waiting?: PromiseWithResolvers<void>;

	wake() {
		this.waiting?.resolve();
		this.waiting = undefined;
	}
}

// Synced once nothing is owed and the reader has come back for more.
function settle(state: AnnounceState) {
	if (state.owed?.size !== 0 || state.reading) return;
	state.synced.set(true);
	state.unsynced?.();
	state.unsynced = undefined;
}

// Once.set throws on a second settle, and both ends of a stream can close independently.
function closeState(state: AnnounceState, abort?: Error) {
	if (state.closed.peek() !== undefined) return;
	state.closed.set(abort ?? null);
	state.queue.clear();
	state.cursor = state.queue.entries();
	state.wake();
	// Nothing more is coming, so nothing waiting on the boundary should hang.
	state.owed = new Set();
	state.reading = false;
	state.synced.set(true);
	// A failed one keeps its hold for good, out of reach of a reader still draining.
	if (abort === undefined) state.unsynced?.();
	state.unsynced = undefined;
}

/**
 * The write side of a route stream.
 *
 * @internal
 */
export class Producer {
	#state = new AnnounceState();
	#claims: boolean;

	constructor(options?: RouteOptions) {
		this.#claims = options?.claims ?? false;
		this.#state.announcing = options?.announcing;
		this.#state.unsynced = options?.announcing?.hold();
	}

	/**
	 * Settles once the stream closes: `null` on a clean close, or the abort {@link Error}.
	 * Peek it synchronously (`undefined` while open), observe it reactively, or `await` it.
	 */
	get closed(): GetPromise<Error | null> {
		return this.#state.closed;
	}

	/** A read handle for this announcement stream. */
	consume(): WireRoutes {
		return makeWireRoutes(this.#state);
	}

	/**
	 * Whether any consumer still holds the stream: false before the first {@link consume} and
	 * once the last one {@link WireRoutes.close}s, which is how a reader cancels it.
	 */
	get wanted(): Getter<boolean> {
		return this.#state.wanted;
	}

	/** Writes an event to the queue. */
	append(event: WireRouteEvent) {
		if (this.#state.closed.peek() !== undefined) throw new Error("announcements are closed");
		const state = this.#state;
		// Lite-07 forwarders follow each identity independently at the same prefix.
		const { identity } = event.route;
		const key = this.#claims ? JSON.stringify([event.prefix, typeof identity, identity?.toString()]) : event.prefix;
		const queue = state.queue;
		const pending = coalesce(queue.get(key), event);
		if (pending) {
			// Lite-07 reports a new claim before withdrawing the old one. Don't let a
			// queued update pull that withdrawal ahead of the replacement.
			if (this.#claims && (pending.kind === "end" || pending.kind === "offline")) queue.delete(key);
			queue.set(key, pending);
			state.wake();
		} else {
			queue.delete(key);
			state.cursor = queue.entries();
			state.owed?.delete(key);
			settle(state);
		}
	}

	/**
	 * Marks the initial set as delivered: the stream syncs once the reader has taken
	 * everything queued so far. A no-op until {@link behind} once marked.
	 *
	 * @internal
	 */
	synced() {
		const state = this.#state;
		if (state.owed !== undefined) return;
		state.owed = new Set(state.queue.keys());
		settle(state);
	}

	/**
	 * Takes sync back until the next {@link synced}, as when another initial set starts.
	 *
	 * @internal
	 */
	behind() {
		const state = this.#state;
		if (state.closed.peek() !== undefined) return;
		state.owed = undefined;
		state.synced.set(false);
		state.unsynced ??= state.announcing?.hold();
	}

	/** Closes the writer. Idempotent. */
	close(abort?: Error) {
		closeState(this.#state, abort);
	}
}

// Constructs a WireRoutes from within this module without exposing a public constructor
// that would leak the unexported AnnounceState. Assigned in the class's static block.
let makeWireRoutes: (state: AnnounceState) => WireRoutes;

/**
 * The read side of a route stream: coalesced changes, for code that forwards or routes them.
 *
 * @internal
 */
export class WireRoutes {
	#state: AnnounceState;
	// Set once this handle closes, ending its own reads and guarding the consumer count.
	#released = false;

	private constructor(state: AnnounceState) {
		this.#state = state;
		state.consumers++;
		state.wanted.set(true);
	}

	/** Settles once the stream closes: `null` on a clean close, or the abort {@link Error}. */
	get closed(): GetPromise<Error | null> {
		return this.#state.closed;
	}

	static {
		makeWireRoutes = (state) => new WireRoutes(state);
	}

	/**
	 * Whether the stream has delivered its source's initial announcements and the reader has
	 * taken them, so a prefix not announced by now is absent rather than not yet heard of.
	 *
	 * Flips once the reader asks for the event after the last of them, and is true once
	 * closed. Through a session, the initial set is the peer's view when it answered: exact
	 * on versions that count it, best-effort on the rest. Reading an origin, it is every
	 * attached session's initial set, so a reconnect takes it back until the new one lands.
	 */
	get synced(): Getter<boolean> {
		return this.#state.synced;
	}

	/** The events as they arrive, until the stream closes. */
	async *[Symbol.asyncIterator](): AsyncGenerator<WireRouteEvent, void, undefined> {
		for (;;) {
			const event = await this.next();
			if (!event) return;
			yield event;
		}
	}

	/** Returns the next event, or undefined once the stream or this handle closes. */
	async next(): Promise<WireRouteEvent | undefined> {
		for (;;) {
			const event = this.poll();
			if (event || this.#released) return event;

			const closed = this.#state.closed.peek();
			if (closed instanceof Error) throw closed;
			if (closed !== undefined) return undefined;

			this.#state.waiting ??= Promise.withResolvers<void>();
			await this.#state.waiting.promise;
		}
	}

	/**
	 * The next event already queued, without waiting, or undefined when none is. Lets a reader
	 * apply a burst, such as every route of a session that started draining, in one turn.
	 */
	poll(): WireRouteEvent | undefined {
		const state = this.#state;
		state.reading = false;
		settle(state);
		if (this.#released) return undefined;
		const queue = state.queue;
		if (!queue.size) return undefined;
		const next = state.cursor.next();
		if (next.done) throw new Error("pending route missing from queue");
		const [key, announce] = next.value;
		if (!state.synced.peek()) state.reading = true;
		if (announce.kind === "reannounce") {
			const { prefix, old, gone, route } = announce;
			queue.set(key, { prefix, kind: "start", route });
			state.cursor = queue.entries();
			return { prefix, kind: gone, route: old };
		}
		queue.delete(key);
		state.owed?.delete(key);
		return announce;
	}

	/**
	 * Release this handle, like dropping a Rust handle: other consumers keep reading, and the
	 * producer sees the stream as no longer wanted once the last one closes.
	 * Idempotent.
	 */
	close() {
		if (this.#released) return;
		this.#released = true;
		this.#state.wake();
		if (--this.#state.consumers === 0) this.#state.wanted.set(false);
	}
}

// Constructs a listing over a route stream without a public constructor. Declared before the
// class, whose static block assigns it.
let makeConsumer: (routes: WireRoutes) => Consumer;

// Constructs a route reader over a route stream without a public constructor. Declared before
// the class, whose static block assigns it.
let makeRoutes: (routes: WireRoutes) => Routes;

/**
 * Every change to the route serving each prefix announced under a scope: a route starting,
 * changing in place, such as starting or stopping to drain, another identity taking it over,
 * and its end. Changes coalesce per prefix until read, so a reader sees where each prefix's
 * route stands, not every transition it passed through. For code that ranks, forwards, or reports routes; an application listing what
 * it can play wants {@link Consumer}.
 *
 * Created internally: obtain one from an origin's `routes(scope)`.
 *
 * @public
 */
export class Routes {
	#routes: WireRoutes;

	private constructor(routes: WireRoutes) {
		this.#routes = routes;
	}

	static {
		makeRoutes = (routes) => new Routes(routes);
	}

	/** Settles once the stream closes: `null` on a clean close, or the abort {@link Error}. */
	// fallow-ignore-next-line unused-class-member
	get closed(): GetPromise<Error | null> {
		return this.#routes.closed;
	}

	/**
	 * Whether the stream has delivered its source's initial routes and the reader has taken
	 * them, as for {@link Consumer.synced}.
	 */
	// fallow-ignore-next-line unused-class-member
	get synced(): Getter<boolean> {
		return this.#routes.synced;
	}

	/** The events as they arrive, until the stream closes. */
	async *[Symbol.asyncIterator](): AsyncGenerator<RouteEvent, void, undefined> {
		for (;;) {
			const event = await this.next();
			if (!event) return;
			yield event;
		}
	}

	/** Returns the next change to a route, or undefined once the stream or this handle closes. */
	async next(): Promise<RouteEvent | undefined> {
		const event = await this.#routes.next();
		if (!event) return undefined;
		// A takeover that came back to the identity the reader holds, at a later epoch, is the
		// same stream continuing, as the origin treats it: only another identity restarts.
		const kind = event.kind === "restart" && event.old.identity === event.route.identity ? "update" : event.kind;
		return { kind, prefix: event.prefix, route: routeInfo(event.route) };
	}

	/**
	 * Release this handle, like dropping a Rust handle: the source sees the stream as no longer
	 * wanted. Idempotent.
	 */
	close() {
		this.#routes.close();
	}
}

/**
 * The paths announced under a scope, each reported as it becomes present or absent.
 * Changes coalesce per path. A path withdrawn before its first read produces no event.
 *
 * Created internally: obtain one from an origin or the connection's `announced(scope)`.
 *
 * @public
 */
export class Consumer {
	#routes: WireRoutes;

	private constructor(routes: WireRoutes) {
		this.#routes = routes;
	}

	static {
		makeConsumer = (routes) => new Consumer(routes);
	}

	/** Settles once the stream closes: `null` on a clean close, or the abort {@link Error}. */
	get closed(): GetPromise<Error | null> {
		return this.#routes.closed;
	}

	/**
	 * Whether the listing has delivered its source's initial announcements and the reader has
	 * taken them, so a path not present by now is absent rather than not yet heard of.
	 *
	 * Flips once the reader asks for the event after the last of them, and is true once
	 * closed. Through a session, the initial set is the peer's view when it answered: exact
	 * on versions that count it, best-effort on the rest. Reading an origin, it is every
	 * attached session's initial set, so a reconnect takes it back until the new one lands.
	 */
	get synced(): Getter<boolean> {
		return this.#routes.synced;
	}

	/** The events as they arrive, until the listing closes. */
	async *[Symbol.asyncIterator](): AsyncGenerator<Event, void, undefined> {
		for (;;) {
			const event = await this.next();
			if (!event) return;
			yield event;
		}
	}

	/** Returns the next change to a path, or undefined once the listing or this handle closes. */
	async next(): Promise<Event | undefined> {
		for (;;) {
			const event = await this.#routes.next();
			if (!event) return undefined;
			const { kind, prefix } = event;
			if (kind === "update" || kind === "restart") continue;
			const route = routeInfo(event.route);
			return { kind: kind === "start" ? "present" : "absent", prefix, route };
		}
	}

	/**
	 * Release this handle, like dropping a Rust handle: the source sees the listing as no
	 * longer wanted. Idempotent.
	 */
	close() {
		this.#routes.close();
	}
}

/**
 * The listing over a route stream: only paths becoming present or absent.
 *
 * @internal
 */
export function list(routes: WireRoutes): Consumer {
	return makeConsumer(routes);
}

/**
 * The public reader over a route stream: every change, each route as {@link RouteInfo}.
 *
 * @internal
 */
export function routes(wire: WireRoutes): Routes {
	return makeRoutes(wire);
}
