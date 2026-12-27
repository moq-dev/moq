/**
 * Broadcast role handles: a named collection of tracks produced by a publisher.
 *
 * @module
 */
import { type GetPromise, type Getter, Once, race, Signal } from "@moq/signals";
import type { Audience } from "./bandwidth.ts";
import * as cache from "./cache.ts";
import * as datagram from "./datagram.ts";
import { NotFound, StreamCode, StreamError } from "./error.ts";
import type { Consumer as GroupConsumer } from "./group.ts";
import { type Incarnation, incarnation } from "./hop.ts";
import type * as Identity from "./identity.ts";
import { holeError, hooks, type KeptRead } from "./internal.ts";
import { Listing, listTracks, makeLister, type Tracks } from "./listing.ts";
import * as Meta from "./meta.ts";
import * as Path from "./path.ts";
import type { Timescale } from "./time.ts";
import * as track from "./track.ts";
import { untilAborted } from "./util/abort.ts";
import { Distinct } from "./util/observed.ts";
import { checkName } from "./util/utf8.ts";
import {
	type Broadcast,
	type FetchOptions,
	type Produced,
	registerWire,
	trackMetaOf,
	trackOf,
	wireOf,
} from "./wire.ts";

export { type Kind, type Listed, Tracks, type TracksEvent } from "./listing.ts";

let stampProducer: (producer: Producer, path: Path.Valid) => void;

// The info lookups on an on-demand track.
class Lookups {
	// Whether a lookup opened the request, so the last lookup to end closes it unless subscribed.
	opened = false;
}

/** Reactive backing state shared by broadcast producers and consumers. */
class BroadcastState {
	requested = new Signal<track.Request[]>([]);
	datagramRequested = new Signal<datagram.Request[]>([]);
	datagramPending = new Set<datagram.Request>();
	datagrams = new Map<string, datagram.Producer>();
	datagramsAdded = new Signal(0);
	datagramServed = false;
	pending = new Set<track.Request>();
	closed = new Once<null>();
	// The tracks the broadcast lists, and the readers listing them.
	listing = new Listing(this.closed);
	// The tracks the application inserted. A finished one stays and keeps serving its cache, as a Rust
	// producer finished but held does. An unfinished one is terminal for its readers, while retained
	// history may remain for independent fetches until the cache releases it. removeTrack drops either.
	tracks = new Map<string, track.Producer>();
	// The on-demand producer for each name, shared by every subscription and info lookup until it closes.
	requests = new Map<string, track.Producer>();
	// The same for each name's metadata copy, kept apart so no payload reader is ever handed one.
	// Only filled while `meta` is set.
	metaRequests = new Map<string, track.Producer>();
	// Whether its request handler fills a metadata copy apart from the payload one; see
	// `hooks.serveMeta`. Otherwise a metadata reader takes the payload copy's headers.
	meta = false;
	lookups = new WeakMap<track.Producer, Lookups>();
	// The produced broadcast's tracks someone wants now, requests still queued included, since a
	// queued request leaves once nobody wants its track.
	wanted = new Signal<Set<track.Producer>>(new Set());
	// Wire owners serve for the broadcast's lifetime. Application handlers have their own lifetime.
	served = false;
	// Number of open application request handles.
	handlers = 0;
	// Live consumer handles sharing this state (see {@link Consumer.clone}).
	consumers = 0;
	// A wire layer's broadcast, which has no producer: it ends once no consumer holds it, as a
	// Rust session retires a source nothing holds. A produced broadcast ends only on its close.
	unheld = false;
	// Run synchronously once the broadcast closes, before `closed` notifies its observers.
	closers = new Set<() => void>();
	// The cache pool every track of the broadcast caches into, defaulting as Rust's
	// `broadcast::Info` does: no byte capacity, and the default idle window.
	pool = new cache.Pool({ expiry: cache.DEFAULT_EXPIRY });
	// What the live edges of its tracks may hold, shared across the session receiving it.
	edges?: cache.Edges;
}

// A new track of the broadcast, caching into its pool: its metadata copy when `meta`.
function createProducer(state: BroadcastState, name: string, meta = false): track.Producer {
	const producer = hooks.pendingTrack(name, state.closed);
	hooks.poolTrack(producer, state.pool, state.edges);
	if (!state.unheld) {
		hooks.homeTrack(producer, state.closed);
		hooks.onTrackWanted(producer, (wanted) => {
			state.wanted.mutate((tracks) => (wanted ? tracks.add(producer) : tracks.delete(producer)));
		});
	}
	if (meta) hooks.metaTrack(producer);
	return producer;
}

// Datagram tracks never enter the stream cache.
function liveDatagrams(state: BroadcastState, name: string, passive = false): datagram.Consumer | undefined {
	const producer = state.datagrams.get(name);
	if (!producer) return;
	if (producer.closed.peek() !== undefined) {
		state.datagrams.delete(name);
		return;
	}
	return passive ? hooks.observeDatagrams(producer) : producer.consume();
}

function addDatagrams(state: BroadcastState, name: string, producer: datagram.Producer): void {
	state.datagrams.set(name, producer);
	state.datagramsAdded.update((revision) => revision + 1);
}

// Create the datagram track `name`, listed until it ends unless `listed` is false: a session's
// datagram track riding a stream track's subscription serves a request, not the inventory.
function createDatagrams(
	state: BroadcastState,
	name: string,
	info: Partial<datagram.Info>,
	listed = true,
): datagram.Producer | undefined {
	if (state.closed.peek() !== undefined) throw new Error("broadcast is closed");
	// A request its readers closed waits for async cleanup; serve the name fresh instead.
	const queued = state.datagramRequested
		.peek()
		.find((request) => request.name === name && request.closed.peek() === undefined);
	let producer: datagram.Producer;
	if (queued) {
		state.datagramRequested.mutate((requests) => requests.splice(requests.indexOf(queued), 1));
		producer = queued.accept(info);
	} else {
		const existing = state.datagrams.get(name);
		if (existing?.closed.peek() === undefined && existing) return undefined;
		producer = new datagram.Producer(name, info);
		hooks.bindDatagrams(producer, state.closed);
		addDatagrams(state, name, producer);
		void producer.closed.then(() => {
			if (state.datagrams.get(name) === producer) state.datagrams.delete(name);
		});
	}
	if (listed) {
		const accepted = hooks.datagramInfo(producer);
		if (!accepted) throw new Error("datagram track has not been accepted");
		state.listing.listDatagrams(producer, accepted);
		hooks.onDatagramsEnd(producer, (finished) => state.listing.unlistOwn(producer, "datagrams", finished));
	}
	return producer;
}

function datagrams(state: BroadcastState, name: string): datagram.Consumer {
	if (state.closed.peek() !== undefined)
		throw new StreamError(StreamCode.Unroutable, { message: "broadcast is closed" });
	const existing = liveDatagrams(state, name);
	if (existing) return existing;
	const producer = hooks.pendingDatagrams(name);
	hooks.bindDatagrams(producer, state.closed);
	const consumer = producer.consume();
	if (!state.datagramServed) {
		hooks.abortDatagrams(producer, new NotFound(`datagram track ${name}`));
		return consumer;
	}
	const request = hooks.datagramRequest(producer, state.datagramPending);
	addDatagrams(state, name, producer);
	state.datagramRequested.mutate((requests) => requests.push(request));
	void producer.closed.then(() => {
		state.datagramPending.delete(request);
		if (state.datagrams.get(name) === producer) state.datagrams.delete(name);
		state.datagramRequested.mutate((requests) => {
			const index = requests.indexOf(request);
			if (index !== -1) requests.splice(index, 1);
		});
	});
	return consumer;
}

async function requestedDatagrams(state: BroadcastState): Promise<datagram.Request | undefined> {
	state.datagramServed = true;
	for (;;) {
		const requests = state.datagramRequested.peek();
		requests.sort((a, b) => (a.priority.peek() ?? -128) - (b.priority.peek() ?? -128));
		const request = requests.pop();
		if (request && request.closed.peek() === undefined) return request;
		if (request) continue;
		if (state.closed.peek() !== undefined) return;
		await Signal.race(state.datagramRequested, state.closed);
	}
}

function dequeueRequest(state: BroadcastState): track.Request | undefined {
	const requested = state.requested.peek();
	requested.sort((a, b) => a.priority - b.priority);
	return requested.pop();
}

// Wire owners serve until their broadcast closes. Application handles can close independently.
async function requested(state: BroadcastState, closed?: Signal<boolean>): Promise<track.Request | undefined> {
	if (!closed) state.served = true;
	while (!closed?.peek() && state.closed.peek() === undefined) {
		const request = dequeueRequest(state);
		if (request) {
			hooks.claimRequest(request, closed !== undefined);
			return request;
		}
		if (closed) await Signal.race(state.requested, state.closed, closed);
		else await Signal.race(state.requested, state.closed);
	}
	return undefined;
}

let makeRequests: (state: BroadcastState) => Requests;

/** A handle serving on-demand tracks on one broadcast. */
export class Requests {
	#state: BroadcastState;
	#closed = new Signal(false);

	private constructor(state: BroadcastState) {
		this.#state = state;
		state.handlers++;
	}

	static {
		makeRequests = (state) => new Requests(state);
	}

	/** Take the next track request, or undefined when this handle or the broadcast closes. */
	requestedTrack(): Promise<track.Request | undefined> {
		return requested(this.#state, this.#closed);
	}

	/** Stop pulling. The last handler refuses unclaimed requests. */
	close(): void {
		if (this.#closed.peek()) return;
		this.#closed.set(true);
		const state = this.#state;
		if (--state.handlers !== 0 || state.served) return;
		for (const request of state.requested.peek().splice(0)) hooks.dropRequest(request);
	}

	/** Close this request handler. */
	[Symbol.dispose](): void {
		this.close();
	}
}

// Close the broadcast and reject any requests still pending in the queue, so a
// subscriber blocked on the track's info() or group reads is unblocked rather
// than left waiting on a producer that will never be served.
//
// Once.set throws on a second settle, and the producer and each consumer handle close
// independently, so this has to be idempotent.
function closeState(state: BroadcastState) {
	if (state.closed.peek() !== undefined) return;
	state.closed.set(null);
	state.listing.close();
	for (const request of state.datagramPending) request.reject(new StreamError(StreamCode.Cancel));
	state.datagramRequested.set([]);
	for (const request of state.pending) {
		if (hooks.acceptedInfo(hooks.queuedRequestProducer(request))) hooks.dropRequest(request);
		else
			request.reject(
				new StreamError(StreamCode.Internal, {
					message: `track request ${request.name} dropped before acceptance`,
				}),
			);
	}
	state.requested.mutate((requests) => {
		requests.length = 0;
	});
	for (const fn of state.closers) fn();
	state.closers.clear();
}

// The producer already serving `name`, or its metadata copy when `meta`, evicting entries that can
// no longer serve it. The application inserts payload tracks alone, and one it finished serves on,
// as a Rust producer finished but held does. Any other released, kept for what it holds or its
// history, serves only a `read` it answers (see `hooks.trackAnswers`), which a new request for the
// name otherwise serves; without a `read`, any it keeps. Mirrors the Rust
// `BroadcastState::live_track` and `TrackWeak::answers`.
//
// An inserted track shares its payload copy with metadata readers, so only a name it does not answer
// for has a metadata copy. Mirrors the Rust `BroadcastState::key`.
function lookup(state: BroadcastState, name: string, meta = false, read?: KeptRead): track.Producer | undefined {
	const tables = [state.tracks, requestsOf(state, meta)];
	let kept: track.Producer | undefined;
	for (const table of tables) {
		const producer = table.get(name);
		if (!producer) continue;
		const released = hooks.trackReleased(producer).peek();
		if (released === undefined || (table === state.tracks && !(released instanceof Error))) return producer;
		const handled = state.served || state.handlers > 0;
		if (!hooks.trackAnswers(producer, undefined, handled)) table.delete(name);
		else if (!kept && hooks.trackAnswers(producer, read, handled)) {
			// Without a read, a live metadata copy says more than what the track kept.
			if (meta && read) return producer;
			kept = producer;
		}
	}
	return kept;
}

// The on-demand producers for payload copies, or for metadata copies when `meta`.
function requestsOf(state: BroadcastState, meta: boolean): Map<string, track.Producer> {
	return meta ? state.metaRequests : state.requests;
}

// The producer serving `name`, or a new one with a request queued for it.
//
// A broadcast has one logical track per name, mirroring the Rust `broadcast::Consumer::track`
// weak-dedup: a requested producer is cached in `state.requests` so every subscription and info
// lookup fans out from one request instead of opening another. Whoever serves it closes it once
// unused (the consuming wire tears the upstream down when its last subscriber leaves), which evicts
// the entry so a later subscribe requests the track again.
//
// A metadata reader (`meta`) gets a logical track of its own only where the handler fills one
// (`state.meta`) and no inserted track serves the name, and the payload one otherwise, whose headers
// it takes.
function logical(
	state: BroadcastState,
	name: string,
	meta: boolean,
	read?: KeptRead,
): { producer: track.Producer; requested: boolean } {
	if (state.closed.peek() !== undefined) {
		throw new StreamError(StreamCode.Unroutable, { message: "broadcast is closed" });
	}

	const copy = meta && state.meta;
	const existing = lookup(state, name, copy, read);
	if (existing) return { producer: existing, requested: false };

	const producer = createProducer(state, name, copy);
	if (!state.served && !state.handlers) {
		// Answer through the track rather than throwing, so a peer's subscribe is refused with
		// the code instead of an unhandled error.
		hooks.absentTrack(producer);
		return { producer, requested: false };
	}

	const lookups = new Lookups();
	state.lookups.set(producer, lookups);
	const requests = requestsOf(state, copy);
	requests.set(name, producer);
	// Released, it stays while it keeps anything to read (see `lookup`).
	hooks.onUnkept(producer, () => {
		if (requests.get(name) === producer) requests.delete(name);
	});

	// A subscriber may leave while the handler is busy answering a different name.
	// Withdraw only a request still in the queue. Once claimed, it belongs to that handler.
	const enqueue = (): boolean => {
		if (state.closed.peek() !== undefined || !(state.served || state.handlers)) return false;
		const request = hooks.makeRequest({
			name,
			producer,
			pending: state.pending,
			lookups,
			meta: copy,
			renew: enqueue,
		});
		hooks.onTrackIdle(producer, () => {
			const queue = state.requested.peek();
			const index = queue.indexOf(request);
			if (index === -1) return;
			queue.splice(index, 1);
			if (hooks.acceptedInfo(producer)) hooks.dropRequest(request);
			else {
				if (requests.get(name) === producer) requests.delete(name);
				request.reject(new StreamError(StreamCode.Cancel));
			}
		});
		state.requested.mutate((queue) => queue.push(request));
		return true;
	};
	enqueue();

	return { producer, requested: true };
}

function subscribe(
	state: BroadcastState,
	name: string,
	options: track.Subscription | undefined,
	meta: boolean,
	audience?: Audience,
	// Omitted ranges join live, as the subscription will; an explicit empty list reads nothing.
	read: KeptRead = {
		kind: "subscribe",
		ranges: options?.ranges ?? track.Subscription.default().ranges ?? [],
		placed: options?.placed,
	},
): track.Subscriber {
	const { producer } = logical(state, name, meta, read);
	return audience ? hooks.subscribeIn(producer, options, audience) : producer.subscribe(options);
}

// A lookup counts as the track's demand until `hold` aborts (without one, until the answer), before
// and after acceptance, as a Rust `Resolving` does while held. An unanswered request stays open for its handler; after
// acceptance, the last holder of a request a lookup opened releases it.
async function resolveTrackInfo(
	state: BroadcastState,
	name: string,
	hold?: AbortSignal,
	meta = false,
	read: KeptRead = { kind: "info" },
): Promise<track.Info | undefined> {
	hold?.throwIfAborted();
	const { producer, requested } = logical(state, name, meta, read);
	const lookups = state.lookups.get(producer);
	if (lookups && requested) lookups.opened = true;
	const unhold = hooks.holdTrack(producer);

	// A name its source has no track of is an answer, not a failure.
	const info = producer.info().catch((err: unknown) => {
		if (hooks.trackAbsent(producer)) return undefined;
		throw err;
	});
	let answered = false;
	let ended = false;
	const release = () => {
		if (lookups?.opened && !producer.demand().wanted.peek()) hooks.releaseTrack(producer);
	};
	info.then(
		() => {
			answered = true;
			if (ended) release();
		},
		() => {},
	);
	const end = () => {
		ended = true;
		unhold();
		if (answered) release();
	};

	if (!hold) {
		try {
			return await info;
		} finally {
			end();
		}
	}
	hold.addEventListener("abort", end, { once: true });
	return untilAborted(info, hold);
}

// The newest frame cached for `name`, without subscribing: undefined when nobody serves it yet.
function largest(state: BroadcastState, name: string, meta = false, timescale?: Timescale) {
	const producer = lookup(state, name, meta && state.meta);
	// One kept after its release serves nothing now, as the Rust `peek` hides it. An inserted track
	// released finished still serves, as a Rust producer finished but held does (see `lookup`).
	if (!producer) return undefined;
	const released = hooks.trackReleased(producer).peek();
	if (released !== undefined && (released !== null || state.tracks.get(name) !== producer)) return undefined;
	return hooks.cachedLargest(producer, timescale);
}

// Fetch one group as a one-range subscription: the cached group at once, or else one the track's
// {@link track.Requests} handler answers, asked at once whether the group was written yet or not,
// as the Rust `fetch_group` does. A group the producer writes meanwhile answers it too. With no
// handler open, a miss fails at once with `NotFound`. The default for a produced broadcast and a
// lite-05/06 session's, whose copies ask their misses upstream; other wire layers override it to
// fetch over the network, or to reject on a version that cannot fetch.
async function fetchGroup(
	state: BroadcastState,
	name: string,
	key: bigint,
	options: FetchOptions = {},
	meta = false,
): Promise<GroupConsumer> {
	options.signal?.throwIfAborted();
	// A cache-only read of a group nobody holds is a miss now, before a subscription asks upstream.
	if (options.cached) {
		const producer = lookup(state, name, meta && state.meta, { kind: "fetch", key });
		if (!producer || !hooks.producerHoldsGroup(producer, key)) throw new NotFound(`group ${key}`);
	}
	const range: track.Range = { start: key, end: key };
	if (options.priority !== undefined) range.priority = options.priority;
	const subscriber = subscribe(state, name, { ranges: [range], placed: new Map([[0, key]]) }, meta, undefined, {
		kind: "fetch",
		key,
	});
	hooks.asFetch(subscriber, options.recovering);
	try {
		// Judged in this turn when the track is known, so a cached group is taken before anything
		// else can change it. A track requested on demand judges its miss once its handler opens,
		// which may be before it is accepted.
		let asked = hooks.askFetch(subscriber, key, options.cached);
		while (asked === "pending") {
			const serving = hooks.fillServing(subscriber);
			const opened = serving ? [Signal.race(serving)] : [];
			await untilAborted(race([subscriber.info(), ...opened]), options.signal);
			asked = hooks.askFetch(subscriber, key, options.cached);
			// A refused track fails with its own error, not a miss.
			if (asked === false) await untilAborted(subscriber.info(), options.signal);
		}
		if (asked !== true) throw new NotFound(`group ${key}`);
		for (;;) {
			const recv = hooks.tryRecvGroup(subscriber, true);
			switch (recv.kind) {
				case "group":
					if (options.frameLimit !== undefined) hooks.capGroup(recv.group, options.frameLimit);
					// Close the subscription once the caller has read or released the group, not
					// now: an in-progress group must keep receiving frames for its lifetime
					// (mirrors Rust poll_fetch), and a failed group's unread frames stay in the
					// cache's reach, expirable, until the caller lets them go.
					// A wire publisher still needs the timeline for Max Age while its FIN drains,
					// even after the group reader has released its last frame.
					if (options.drain && !options.drain.aborted)
						options.drain.addEventListener("abort", () => subscriber.close(), { once: true });
					else void hooks.groupDone(recv.group).then(() => subscriber.close());
					return recv.group;
				case "drop":
					// A copy that failed for no verdict of its own (not stale, not skipped) says nothing of
					// the group, so a caller may ask again or elsewhere.
					if (recv.failed && recv.reason === "drop")
						throw new StreamError(StreamCode.Cancel, { message: `group ${key} copy failed` });
					// Rethrown with its own reason, so a stale verdict stays OLD.
					if (recv.refusal) {
						// A wire-backed fill can return a delivery failure through the same path.
						if (!state.unheld) (options as FetchFrom).refused?.(recv.refusal);
						throw recv.refusal;
					}
					throw holeError(recv);
				case "error":
					throw recv.error;
				case "done":
					throw new NotFound(`group ${key}`);
				case "idle":
				case "boundary":
					break;
			}
			await untilAborted(changed(subscriber), options.signal);
		}
	} catch (err) {
		subscriber.close();
		throw err;
	}
}

/**
 * What a route passes to {@link fetchGroup} beside its public options.
 *
 * @internal
 */
export interface FetchFrom {
	/** Report an application fill's explicit refusal to the route issuing this fetch. */
	refused?: (error: Error) => void;
}

// Settles once a read of `subscriber` may go differently.
function changed(subscriber: track.Subscriber): Promise<void> {
	return new Promise((resolve) => {
		const dispose = hooks.groupChanged(subscriber, () => {
			dispose();
			resolve();
		});
	});
}

// Remove and return the request queued for `name`, or for its metadata copy when `meta`, if no
// handler has taken it yet.
function takeQueued(state: BroadcastState, name: string, meta: boolean): track.Request | undefined {
	const queued = state.requested.peek().find((request) => request.name === name && request.meta === meta);
	if (!queued) return undefined;
	state.requested.mutate((requests) => {
		requests.splice(requests.indexOf(queued), 1);
	});
	hooks.claimRequest(queued, false);
	return queued;
}

// Whether the broadcast publishes `name` itself: an inserted track not released unfinished.
function publishes(state: BroadcastState, name: string): boolean {
	const inserted = state.tracks.get(name);
	return inserted !== undefined && !(hooks.trackReleased(inserted).peek() instanceof Error);
}

// What a metadata reader resolves names through where the handler fills metadata copies apart
// (`state.meta`): undefined elsewhere, where it reads the payload copies through `view` itself.
function metaView(state: BroadcastState, view: Produced): () => Broadcast | undefined {
	const meta: Produced = {
		...view,
		subscribe: (name, options, audience) => subscribe(state, name, options, true, audience),
		resolveTrackInfo: (name, hold, read) => resolveTrackInfo(state, name, hold, true, read),
		largest: (name) => largest(state, name, true),
		fetchGroup: (name, key, options) => fetchGroup(state, name, key, options, true),
	};
	return () => (state.meta ? meta : undefined);
}

// Serve `producer` as the broadcast's track for its name, listed with `info`.
function adopt(state: BroadcastState, producer: track.Producer, info: track.Info): void {
	state.tracks.set(producer.name, producer);
	hooks.homeTrack(producer, state.closed);
	state.listing.listTrack(producer, info);
	// Released, it leaves the listing, finished if it declared its end, as a dropped Rust producer
	// does: one unfinished once its history is no longer served.
	hooks.onTrackRelease(producer, (finished) => {
		if (finished) state.listing.unlistOwn(producer, "track", true);
		else hooks.onHistoryEnd(producer, () => state.listing.unlistOwn(producer, "track", false));
	});

	// Released unfinished, it stays while it keeps anything to read (see `lookup`): its history and
	// the groups its cache holds, whichever goes last.
	hooks.onUnkept(producer, () => {
		if (state.tracks.get(producer.name) === producer && hooks.trackReleased(producer).peek() instanceof Error)
			state.tracks.delete(producer.name);
	});
}

let consumerClosers: (consumer: Consumer) => BroadcastState["closers"];
let makeDemand: (state: BroadcastState, filter?: (name: string) => boolean) => Demand;

/**
 * A watch-only view of whether anyone reads a broadcast, from {@link Producer.demand}, or
 * {@link Producer.demandWhere} to count only some tracks. Mirrors the Rust `broadcast::Demand`.
 *
 * Lets a publisher gate work on its readers without holding every track's producer. Datagram
 * tracks don't count. It neither keeps the broadcast open nor counts as demand, and needs no
 * closing.
 */
export class Demand {
	/**
	 * Whether the broadcast is open and any track it counts is wanted ({@link track.Demand.wanted}),
	 * one still waiting for a {@link Requests} handler included. Watch it (`effect.get` /
	 * `.peek()`) to follow demand; it notifies only when the answer changes.
	 */
	readonly wanted: Getter<boolean>;

	/** Settles with `null` once the broadcast closes. */
	readonly closed: GetPromise<null>;

	private constructor(state: BroadcastState, filter?: (name: string) => boolean) {
		this.closed = state.closed;
		this.wanted = new Distinct([state.wanted, state.closed], (tracks, closed) => {
			if (closed !== undefined) return false;
			if (!filter) return tracks.size > 0;
			for (const { name } of tracks) if (filter(name)) return true;
			return false;
		});
	}

	static {
		makeDemand = (state, filter) => new Demand(state, filter);
	}
}

/**
 * The write side of a broadcast.
 *
 * @public
 */
export class Producer {
	#state = new BroadcastState();
	#path = Path.empty();

	constructor() {
		const view: Produced = {
			localDatagrams: !this.#state.unheld,
			distinguishesKinds: !this.#state.unheld,
			subscribe: (name, options, audience) => subscribe(this.#state, name, options, false, audience),
			resolveTrackInfo: (name, hold, read) => resolveTrackInfo(this.#state, name, hold, false, read),
			largest: (name, timescale) => largest(this.#state, name, false, timescale),
			cached: (name) => lookup(this.#state, name),
			fetchGroup: (name, key, options) => fetchGroup(this.#state, name, key, options),
			requested: () => requested(this.#state),
			datagrams: (name) => datagrams(this.#state, name),
			liveDatagrams: (name) => liveDatagrams(this.#state, name, true),
			datagramsAdded: this.#state.datagramsAdded,
			publishesTrack: (name) => publishes(this.#state, name),
			createDatagrams: (name, info, listed) => createDatagrams(this.#state, name, info, listed),
			requestedDatagrams: () => requestedDatagrams(this.#state),
			tracks: (owner) => listTracks(this.#state.listing, owner),
			lister: () => makeLister(this.#state.listing),
		};
		registerWire(this, { ...view, meta: metaView(this.#state, view) });
	}

	static {
		hooks.onClosed = (target, fn) => {
			const closers = target instanceof Producer ? target.#state.closers : consumerClosers(target);
			closers.add(fn);
			return () => closers.delete(fn);
		};
		stampProducer = (producer, path) => {
			producer.#path = path;
		};
	}

	/**
	 * Settles with `null` once the broadcast closes; a broadcast end carries no cause.
	 * Peek it synchronously (`undefined` while open), observe it reactively, or `await` it.
	 */
	get closed(): GetPromise<null> {
		return this.#state.closed;
	}

	/**
	 * Serve metadata subscriptions separately for the lifetime of this broadcast.
	 * Call before sharing it. Answer each metadata {@link track.Request} with the
	 * exact frame timestamps and plain sizes using {@link track.Producer.appendHeader}.
	 * Only names served through {@link requests} get one: a track made with
	 * {@link createTrack} shares its payload copy with metadata readers, as every track
	 * does without this call.
	 */
	serveMeta(): void {
		this.#state.meta = true;
	}

	/**
	 * Serve tracks on demand. Call before sharing this broadcast. Accept or reject every
	 * request, then close the handle when done. A payload request may be an info lookup
	 * alone. Wait for a subscription or fill before producing media.
	 */
	requests(): Requests {
		return makeRequests(this.#state);
	}

	/** Watch whether anyone reads the broadcast. See {@link Demand}. */
	demand(): Demand {
		return makeDemand(this.#state);
	}

	/**
	 * {@link demand} counting only the tracks whose name `filter` returns `true` for, whether
	 * published or still requested, so readers of a status track don't keep an idle pipeline
	 * running. `filter` must always answer the same for a name.
	 *
	 * ```ts
	 * const demand = broadcast.demandWhere((name) => !name.startsWith(".status"));
	 * ```
	 */
	demandWhere(filter: (name: string) => boolean): Demand {
		return makeDemand(this.#state, filter);
	}

	/** A read handle for this broadcast, named by the path the origin created it at. */
	consume(): Consumer {
		return makeConsumer({ state: this.#state, path: this.#path });
	}

	/**
	 * Create a track, insert it into the broadcast, and return its producer, or `undefined` while
	 * an open track or a live request holds the name.
	 *
	 * A payload request still queued for the name is answered with this track, so its subscribers read
	 * from the returned producer. A request a handler has already taken stays a duplicate.
	 * Metadata readers ({@link serveMeta}) whose request is still queued read from it too, while a
	 * metadata copy queued for renewal ends, so its readers look the track up again.
	 * An append on the track throws if it would reuse a key an earlier track of the name
	 * wrote in this broadcast, so a replacement writes its first group explicitly. Throws if the
	 * broadcast is closed, or if the name holds a lone surrogate, which UTF-8 cannot carry. An omitted
	 * `maxAge` in `info` is zero, the live edge only. Closing without {@link track.Producer.finish}
	 * drops the track terminally, so readers do not continue onto a replacement with the same name.
	 */
	createTrack(name: string, info: track.InfoInit = {}): track.Producer | undefined {
		if (this.#state.closed.peek() !== undefined) {
			throw new Error("broadcast is closed");
		}

		const state = this.#state;
		const queued = takeQueued(state, name, false);
		// One logical track per name: an open track or a live request already serves it.
		// A request a handler already pulled stays duplicate, as in Rust.
		const live = [state.tracks.get(name), state.requests.get(name)];
		if (!queued && live.some((existing) => existing && hooks.trackReleased(existing).peek() === undefined)) {
			return undefined;
		}

		const metadata = takeQueued(state, name, true);
		// Its readers hold groups of headers alone, which no payload may join.
		const renewal = metadata && hooks.acceptedInfo(hooks.queuedRequestProducer(metadata)) !== undefined;
		const waiting = renewal ? undefined : metadata;
		const request = queued ?? waiting;

		let resolved: track.Info;
		try {
			resolved = track.authoredInfo(info);
		} catch (err) {
			const error = err instanceof Error ? err : new Error(String(err));
			queued?.reject(error);
			metadata?.reject(error);
			throw err;
		}

		let producer: track.Producer;
		if (!request) {
			producer = createProducer(state, name).accept(resolved);
		} else if (hooks.requestConflicts(request, resolved)) {
			hooks.failRequest(
				request,
				new StreamError(StreamCode.MalformedTrack, { message: `track ${name} info changed on renewal` }),
			);
			producer = createProducer(state, name).accept(resolved);
		} else {
			if (request === waiting) hooks.payloadTrack(hooks.queuedRequestProducer(request));
			producer = request.accept(resolved);
			hooks.keepRequest(request);
		}
		if (request) requestsOf(state, request.meta).delete(name);
		adopt(state, producer, hooks.acceptedInfo(producer) ?? resolved);

		// Once the track is there, so whoever wakes finds it.
		if (metadata && metadata !== request) {
			if (waiting) hooks.handOver(hooks.queuedRequestProducer(waiting), producer);
			hooks.dropRequest(metadata);
			state.metaRequests.delete(name);
		}
		return producer;
	}

	/**
	 * Create a live datagram track in a namespace separate from stream tracks, or `undefined`
	 * while a live datagram track holds the name.
	 */
	createDatagrams(name: string, info: Partial<datagram.Info> = {}): datagram.Producer | undefined {
		return createDatagrams(this.#state, name, info);
	}

	/**
	 * Remove a statically inserted track, including a finished cached one, and stop listing it
	 * at once.
	 */
	removeTrack(name: string): void {
		const track = this.#state.tracks.get(name);
		if (!track) return;
		this.#state.tracks.delete(name);
		this.#state.listing.unlistOwn(track);
	}

	/** A lazy read handle for a track on this broadcast. */
	track(name: string): track.Consumer {
		return trackOf(name, this);
	}

	/**
	 * Take the broadcast offline for good: serve no new tracks. Idempotent.
	 *
	 * This ends no content: a broadcast has no finished state. To end it cleanly,
	 * {@link track.Producer.finish | finish} each track first, so its readers drain to its end; a
	 * track closed without an end aborts for its readers instead. Tracks already handed out carry
	 * on until their producers close them.
	 */
	close(): void {
		closeState(this.#state);
	}
}

// What a new consumer handle inherits: the shared broadcast plus the path naming it.
interface Shared {
	state: BroadcastState;
	path: Path.Valid;
	identity?: Identity.Valid;
	epoch?: bigint;
	unlisted?: boolean;
}

// Constructs a Consumer from within this module without exposing a public constructor
// that would leak the unexported BroadcastState. Assigned in the class's static block.
let makeConsumer: (shared: Shared) => Consumer;

/**
 * The read side of a broadcast.
 *
 * Created internally: obtain one from {@link Producer.consume} or an origin request.
 * The wire layers subclass it to resolve tracks over the network.
 *
 * @public
 */
export class Consumer {
	#state: BroadcastState;
	#path: Path.Valid;
	#identity?: Identity.Valid;
	#epoch?: bigint;
	// Served on request through a route claiming a shorter prefix, which names no broadcast to list.
	#unlisted: boolean;

	// Guards against a double close() on this handle over-decrementing the consumer count.
	#closed = false;

	protected constructor(shared?: never);
	protected constructor(shared?: Shared) {
		this.#path = shared?.path ?? Path.empty();
		this.#identity = shared?.identity;
		this.#epoch = shared?.epoch;
		this.#unlisted = shared?.unlisted ?? false;
		if (shared) {
			this.#state = shared.state;
		} else {
			// A standalone consumer is a wire layer's, which serves every track on demand.
			this.#state = new BroadcastState();
			this.#state.served = true;
			this.#state.datagramServed = true;
			this.#state.unheld = true;
		}
		this.#state.consumers++;
		const view: Produced = {
			localDatagrams: !this.#state.unheld,
			distinguishesKinds: !this.#state.unheld,
			subscribe: (name, options, audience) => subscribe(this.#state, name, options, false, audience),
			resolveTrackInfo: (name, hold, read) => resolveTrackInfo(this.#state, name, hold, false, read),
			largest: (name, timescale) => largest(this.#state, name, false, timescale),
			cached: (name) => lookup(this.#state, name),
			fetchGroup: (name, key, options) => fetchGroup(this.#state, name, key, options),
			requested: () => requested(this.#state),
			datagrams: (name) => datagrams(this.#state, name),
			liveDatagrams: (name) => liveDatagrams(this.#state, name, true),
			datagramsAdded: this.#state.datagramsAdded,
			publishesTrack: (name) => publishes(this.#state, name),
			createDatagrams: (name, info, listed) => createDatagrams(this.#state, name, info, listed),
			requestedDatagrams: () => requestedDatagrams(this.#state),
			tracks: (owner) => this.#tracks(owner),
			lister: () => makeLister(this.#state.listing),
		};
		registerWire(this, { ...view, meta: metaView(this.#state, view) });
	}

	static {
		makeConsumer = (shared) => new Consumer(shared as never);
		hooks.stampPath = (target, path) => {
			if (target instanceof Consumer) target.#path = path;
			else stampProducer(target, path);
		};
		hooks.stampIdentity = (target, identity, epoch) => {
			target.#epoch = epoch;
			target.#identity = identity;
		};
		hooks.stampUnlisted = (target) => {
			target.#unlisted = true;
		};
		hooks.unlisted = (target) => target.#unlisted;
		consumerClosers = (target) => target.#state.closers;
		hooks.endBroadcast = (target) => closeState(target.#state);
		hooks.serveMeta = (target) => {
			target.#state.meta = true;
		};
		hooks.billBroadcast = (target, edges) => {
			target.#state.edges = edges;
		};
		hooks.resolveHeld = (target, name, hold, read) => {
			const state = target.#state;
			if (state.closed.peek() !== undefined) return undefined;
			const producer = lookup(state, name);
			if (!producer || !hooks.acceptedInfo(producer)) return undefined;
			return resolveTrackInfo(state, name, hold, false, read);
		};
	}

	/**
	 * The path this handle names the broadcast by, which relative references in its catalog
	 * (hang's `broadcast` field) resolve against.
	 *
	 * An origin stamps each handle it hands out with the path it was requested at, relative to
	 * that origin handle's scope root, and a broadcast it created with the path it was created at.
	 * Empty for a standalone broadcast, which is then its own root: any `..` reference escapes.
	 */
	get path(): Path.Valid {
		return this.#path;
	}

	/**
	 * The identity of the route an origin resolved this handle through: the stream it reads.
	 *
	 * An origin stamps it with each request's result, so it names the stream actually serving
	 * this handle even when the request named none. `undefined` for a handle not handed out by
	 * an origin.
	 */
	get identity(): Identity.Valid | undefined {
		return this.#identity;
	}

	/** The route incarnation at resolution, unchanged by later switches. Standalone broadcasts return undefined. */
	get incarnation(): Incarnation | undefined {
		return this.#identity === undefined ? undefined : incarnation(this.#identity, this.#epoch);
	}

	/**
	 * Settles with `null` once the broadcast closes; a broadcast end carries no cause.
	 * Peek it synchronously (`undefined` while open), observe it reactively, or `await` it.
	 *
	 * Shared by every {@link clone}. A produced broadcast settles once its producer closes; a
	 * broadcast consumed from a session, once the session ends it or the last handle closes.
	 * The subscribing wire layer peeks it to evict a closed entry from its per-path consume cache.
	 */
	get closed(): GetPromise<null> {
		return this.#state.closed;
	}

	/**
	 * Return another handle to the same broadcast, reference-counted with this one.
	 *
	 * Both handles read the same tracks, carry the same {@link path}, and share one {@link closed}
	 * state. Used by the connection's per-path
	 * consume cache to share one subscription across callers. Subclasses that resolve info over
	 * the wire override this to preserve their type (see the wire layer's consumed broadcast).
	 */
	clone(): Consumer {
		return new Consumer(this.shareState());
	}

	/**
	 * This consumer's backing state and path, for a clone. Opaque (`never`) so the state type
	 * stays unexported; a subclass passes it straight back into its own `super(...)`.
	 *
	 * @internal
	 */
	protected shareState(): never {
		return {
			state: this.#state,
			path: this.#path,
			identity: this.#identity,
			epoch: this.#epoch,
			unlisted: this.#unlisted,
		} satisfies Shared as never;
	}

	/** Read a datagram track live from now, independently of any same-name stream track. */
	datagrams(name: string): datagram.Consumer {
		checkName(name);
		return wireOf(this).datagrams(name);
	}

	/** Get a lazy handle for a track on this broadcast. Repeat subscriptions dedupe onto one upstream subscription. */
	track(name: string): track.Consumer {
		return trackOf(name, this);
	}

	/**
	 * Get a lazy handle to a track's metadata: its groups and each frame's header, without the
	 * payload. See {@link Meta}.
	 */
	meta(name: string): Meta.Consumer {
		return Meta.consumerOf(trackMetaOf(name, this));
	}

	/**
	 * List the broadcast's tracks: each one with its info, then `synced`, then changes as they
	 * happen, until the broadcast ends.
	 *
	 * Lists the tracks its producer created (until they are released, abort, or are removed) and, for a
	 * broadcast consumed from a session, the tracks the peer lists. Through a session the
	 * peer's tracks arrive as they come and the listing syncs when the peer does; every
	 * listing of one broadcast shares one request to the peer. A track served only
	 * on request is never listed, and listing never requests one. Throws once the broadcast
	 * has closed.
	 */
	tracks(): Tracks {
		return this.#tracks();
	}

	#tracks(owner?: object): Tracks {
		if (this.#unlisted) throw new NotFound("a route claiming a prefix lists no tracks");
		return listTracks(this.#state.listing, owner);
	}

	/**
	 * Release this handle, like dropping a Rust handle. A produced broadcast stays open until
	 * its producer closes; one consumed from a session ends once no {@link clone} holds it.
	 */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		if (--this.#state.consumers > 0 || !this.#state.unheld) return;
		closeState(this.#state);
	}
}
