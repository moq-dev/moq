/**
 * The idle window of cached groups, and the byte budget of a session's live edges. Mirrors the
 * Rust `cache` module without its pool capacity: no JS caller sets one, so only live edges are
 * ever shed for bytes.
 *
 * Every track of a broadcast caches into one {@link Pool} through its own {@link Track} account,
 * and every cached group records its last access through a {@link Charge}. A group nobody reads
 * or writes for the pool's window is reclaimed, except a live track's latest. Writes scan for
 * idle groups as they go, and the pool sweeps every track at half the window for the ones
 * nothing writes to. A live track's latest is spared, so a session bounds those of the tracks it
 * receives with one {@link Edges}.
 *
 * Package-internal: not exported from the entrypoint.
 *
 * @module
 */
import { Duration, type Instant, now, sleepUntil } from "@moq/clock";
import { Sorted } from "./util/sorted.ts";

/** How long a group nobody reads or writes stays cached by default, matching Rust `cache::DEFAULT_EXPIRY`. */
export const DEFAULT_EXPIRY = Duration.millis(30_000);

// The coarse clock behind access stamps, as Rust's: the expiry window rounds up to it.
const TICK = Duration.millis(100);

// Ticks between the idle scans frame writes run, so a low-bitrate track still ages out.
const EXPIRY_SCAN_TICKS = 10;

// Entries one write-driven idle scan examines, few enough that a write never walks a long queue.
const EXPIRY_SCAN = 4;

// Dead entries the scan order tolerates beyond twice the live ones before it is rebuilt.
const ORDER_SLACK = 64;

/** The initial policy for a {@link Pool}. */
export interface Config {
	/** How long a group nobody reads or writes stays cached; never reclaimed for idleness when omitted. */
	expiry?: Duration;
}

/** The idle window shared by the cached groups of every track caching into it. */
export class Pool {
	// The idle window in ticks.
	readonly #expiry?: number;
	// The first instant the pool read, and the latest tick since it, never moving back.
	#epoch?: Instant;
	#tick = 0;
	// The accounts holding something that may expire, which the idle sweep visits.
	#tracks = new Set<Track<Entry>>();
	#sweep?: AbortController;

	constructor(config: Config = {}) {
		if (config.expiry !== undefined) this.#expiry = Math.max(1, Math.ceil(config.expiry.divDuration(TICK)));
	}

	/** Ticks since the pool first read the clock. */
	now(): number {
		const at = now();
		this.#epoch ??= at;
		this.#tick = Math.max(this.#tick, Math.floor(at.since(this.#epoch).divDuration(TICK)));
		return this.#tick;
	}

	/** The idle window in ticks, or undefined when idle groups stay. */
	get expiryTicks(): number | undefined {
		return this.#expiry;
	}

	/** Visit `track` on each idle sweep, if the pool has an idle window, while it holds something that may expire. */
	register(track: Track<Entry>): void {
		if (this.#expiry === undefined) return;
		this.#tracks.add(track);
		this.#arm();
	}

	/** Stop visiting `track`, which holds nothing that may expire. The last one out stops the sweep. */
	unregister(track: Track<Entry>): void {
		this.#tracks.delete(track);
		if (this.#tracks.size > 0) return;
		this.#sweep?.abort();
		this.#sweep = undefined;
	}

	/** Expire the idle groups of every registered track. */
	sweep(): void {
		for (const track of [...this.#tracks]) track.sweep();
	}

	// Sweep again in half the idle window while any track holds something that may expire. Never a
	// reason to hold a Node or Bun process open.
	#arm(): void {
		if (this.#sweep !== undefined || this.#expiry === undefined || this.#tracks.size === 0) return;
		const sweep = new AbortController();
		this.#sweep = sweep;
		const at = now().saturatingAdd(TICK.mul(this.#expiry / 2));
		void sleepUntil(at, { signal: sweep.signal, ref: false }).then(
			() => {
				if (this.#sweep !== sweep) return;
				this.#sweep = undefined;
				this.sweep();
				this.#arm();
			},
			() => {},
		);
	}
}

/** Where a live edge pays in its session's order, the lowest first. */
interface Place {
	/** The track's rank, as delivery ranks its subscription. */
	rank: number;
	/** The session's count of edge moves when this edge last moved, so the oldest pays first. */
	seq: number;
}

/** One track's live edge as its session's {@link Edges} bill it. */
interface Edge extends Place {
	/** Bytes billed, 0 while the track has no live edge or its edge holds nothing. */
	bytes: number;
	/** Whether a reader took frames of the edge since a reclaim last shed those. */
	taken: boolean;
	/** Drop the frames readers took. */
	shedTaken(): void;
	/** Drop older frames until `excess` bytes went, keeping the newest of an open group. */
	shedOlder(excess: number): void;
	/** Drop every frame, giving the group up if one is still arriving. */
	shedAll(): void;
}

function byPlace(a: Place, b: Place): number {
	return a.rank - b.rank || a.seq - b.seq;
}

/**
 * What the live edges of one session's received tracks may hold in all, which idle expiry never
 * takes. A write that takes the session past its limit sheds, lowest rank and then oldest move
 * first, the frames readers took, then whole edges, of which the one being written keeps its
 * newest frame. A shed group stays its track's latest, headless: a reader short of what went is
 * evicted from it, or boards a flight. Mirrors the Rust `cache::Edges`, for tracks a handler
 * refills, as a received one always has.
 */
export class Edges {
	readonly #limit: number;
	#used = 0;
	#moves = 0;
	// Every edge billing bytes, in the order they pay, and those of them with taken frames.
	#order = new Sorted<Place, Edge>((edge) => edge, byPlace);
	#taken = new Sorted<Place, Edge>((edge) => edge, byPlace);

	/** A budget of `limit` bytes. */
	constructor(limit: number) {
		this.#limit = limit;
	}

	/** Bytes the session's live edges hold now. */
	get used(): number {
		return this.#used;
	}

	/** Bill `edge` for a new group of `bytes`, the session's newest edge. */
	move(edge: Edge, bytes: number): void {
		this.resize(edge, 0);
		edge.seq = this.#moves++;
		this.resize(edge, bytes);
	}

	/** Bill `edge` for `bytes` now. One holding nothing leaves the order until it grows again. */
	resize(edge: Edge, bytes: number): void {
		const before = edge.bytes;
		if (before === bytes) return;
		this.#used += bytes - before;
		edge.bytes = bytes;
		if (before === 0) this.#order.insert(edge);
		if (bytes > 0) return;
		this.#order.delete(edge);
		this.#untake(edge);
	}

	/** Move `edge` to `rank`, keeping its age. */
	rerank(edge: Edge, rank: number): void {
		if (edge.rank === rank) return;
		const { bytes, taken } = edge;
		if (bytes > 0) this.#order.delete(edge);
		if (taken) this.#taken.delete(edge);
		edge.rank = rank;
		if (bytes > 0) this.#order.insert(edge);
		if (taken) this.#taken.insert(edge);
	}

	/** A reader took a frame `edge` still holds. */
	take(edge: Edge): void {
		if (edge.taken || edge.bytes === 0) return;
		edge.taken = true;
		this.#taken.insert(edge);
	}

	#untake(edge: Edge): void {
		if (!edge.taken) return;
		this.#taken.delete(edge);
		edge.taken = false;
	}

	/** Shed the session back within its limit after a write to `writer`. */
	reclaim(writer: Edge): void {
		while (this.#used > this.#limit) {
			const edge = this.#taken.first();
			if (!edge) break;
			this.#untake(edge);
			edge.shedTaken();
		}
		let edge = this.#order.first();
		while (edge && this.#used > this.#limit) {
			if (edge === writer) edge.shedOlder(this.#used - this.#limit);
			else edge.shedAll();
			edge = this.#order.higher(edge);
		}
	}
}

/** A cached group as its track's account knows it. */
export interface Entry {
	/** Its last access. */
	readonly charge: Charge;
}

// A group's place in an account's scan order, emptied once the group leaves the cache.
interface Slot<E> {
	entry: E | undefined;
}

/** Which frames at the front of a live edge to drop: every one whole, unless bounded. */
export interface Shed {
	/** Stop once this many bytes went. */
	excess?: number;
	/** Drop only the frames below this index. */
	end?: number;
	/** Keep the newest frame of a group still open. */
	newest?: boolean;
}

/** How an account reaches the track whose groups it expires. */
export interface Owner<E extends Entry> {
	/** Whether `entry` is the live edge, which expiry never takes. */
	protects(entry: E): boolean;
	/** Take `entry` out of the cache and end it for idling. */
	evict(entry: E): void;
	/** Something was evicted: settle what the cache's contents decide. */
	settle(): void;
	/** Drop frames from the front of the live edge `entry`, leaving it cached. */
	shed(entry: E, options: Shed): void;
	/** Forget the runs of the drop set given up longer than the pool's idle window before tick `now`, returning whether any went. */
	expireDrops(now: number): boolean;
	/** Whether the track holds a drop run a reclaim may forget, which keeps its account in the idle sweep. */
	holdsDrops(): boolean;
}

/**
 * One track's account against a {@link Pool}: its cached groups, in the order the idle scan
 * visits them. Mirrors the expiry half of the Rust `cache::Track`.
 */
export class Track<E extends Entry> {
	/** The pool this track caches into. */
	readonly pool: Pool;
	#owner: Owner<E>;
	// The tick a frame write may next run an idle scan at.
	#nextExpiry = 0;
	// Every cached group with its slot in the scan order, oldest first. A group leaving the cache
	// empties its slot, so the order never pins its frames; a compaction drops empty slots. The
	// order starts at `#head`, since `Array.shift` moves every slot behind it in V8.
	#live = new Map<E, Slot<E>>();
	#order: Slot<E>[] = [];
	#head = 0;
	// Where the next bounded idle scan starts, rotating so fresh groups at the front do not
	// starve the ones behind them.
	#cursor = 0;
	// The live edge while it is protected, and its bill to the session the track is received on, if any.
	#latest?: E;
	readonly #edges?: Edges;
	readonly #edge: Edge;

	constructor(pool: Pool, owner: Owner<E>, edges?: Edges) {
		this.pool = pool;
		this.#owner = owner;
		this.#edges = edges;
		this.#edge = {
			rank: 0,
			seq: 0,
			bytes: 0,
			taken: false,
			shedTaken: () => this.#shed({ end: this.#latest?.charge.taken }),
			shedOlder: (excess) => this.#shed({ excess, newest: true }),
			shedAll: () => {
				this.#shed({});
				const entry = this.#latest;
				if (!entry || entry.charge.bytes === 0) return;
				// The frame still arriving cannot be shed, so the group goes with it.
				this.#owner.evict(entry);
				this.#owner.settle();
			},
		};
	}

	#shed(options: Shed): void {
		if (this.#latest) this.#owner.shed(this.#latest, options);
	}

	/** Rank the track's live edge among its session's: a higher one pays later. */
	rerank(rank: number): void {
		this.#edges?.rerank(this.#edge, rank);
	}

	/** Bill `charge`'s group for the bytes it holds now, if it is the live edge. */
	resized(charge: Charge): void {
		if (this.#latest?.charge === charge) this.#edges?.resize(this.#edge, charge.bytes);
	}

	/** A reader took frames of `charge`'s group. */
	took(charge: Charge): void {
		if (this.#latest?.charge === charge) this.#edges?.take(this.#edge);
	}

	/** Shed the session's live edges back within their budget, after a write to this track. */
	reclaim(): void {
		this.#edges?.reclaim(this.#edge);
	}

	// `entry` stopped being the live edge: idle expiry bounds it from here.
	#release(entry: E): void {
		if (this.#latest !== entry) return;
		this.#latest = undefined;
		this.#edges?.resize(this.#edge, 0);
	}

	/** Open the access record of a new group, stamped now. */
	charge(): Charge {
		return makeCharge(this as Track<Entry>);
	}

	/** The drop set changed: keep the account in the idle sweep while it holds a run to forget. */
	dropsChanged(): void {
		if (this.#owner.holdsDrops()) this.pool.register(this as Track<Entry>);
	}

	/** Whether the account caches any group. */
	get empty(): boolean {
		return this.#live.size === 0;
	}

	/** Cache `entry` at the back of the scan order, expirable now unless it is the live edge. */
	insert(entry: E): void {
		const slot = { entry };
		this.#live.set(entry, slot);
		this.#order.push(slot);
		if (!this.#owner.protects(entry)) {
			this.demote(entry);
			return;
		}
		this.#latest = entry;
		this.#edges?.move(this.#edge, entry.charge.bytes);
		if (entry.charge.taken > 0) this.took(entry.charge);
	}

	/** Make `entry` expirable once the live edge no longer protects it. */
	demote(entry: E): void {
		this.#release(entry);
		if (this.#live.has(entry)) this.pool.register(this as Track<Entry>);
	}

	/** Forget `entry`, which left the cache. */
	remove(entry: E): void {
		const slot = this.#live.get(entry);
		if (slot === undefined) return;
		this.#live.delete(entry);
		slot.entry = undefined;
		this.#release(entry);
		entry.charge.clear();
		if (this.#live.size === 0) {
			this.#order = [];
			this.#head = 0;
			if (!this.#owner.holdsDrops()) this.pool.unregister(this as Track<Entry>);
		}
	}

	/**
	 * Evict the groups idle past the pool's window, never the live edge: every one when `full`,
	 * or else a bounded scan from a rotating cursor. Returns whether it evicted a group.
	 */
	evictExpired(full: boolean): boolean {
		const expiry = this.pool.expiryTicks;
		const order = this.#order;
		const head = this.#head;
		const len = order.length - head;
		if (expiry === undefined) return false;
		const now = this.pool.now();
		const forgot = this.#owner.expireDrops(now);
		if (len === 0) return forgot;
		const start = full ? 0 : this.#cursor % len;
		const width = full ? len : Math.min(len, EXPIRY_SCAN);
		if (!full) this.#cursor = start + width;
		const expired: E[] = [];
		for (let step = 0; step < width; step++) {
			const entry = order[head + ((start + step) % len)].entry;
			if (entry === undefined || this.#owner.protects(entry)) continue;
			if (now - entry.charge.accessed > expiry) expired.push(entry);
		}
		for (const entry of expired) this.#owner.evict(entry);
		this.#compact();
		return expired.length > 0 || forgot;
	}

	// Skip the empty slots at the front of the order, and rebuild it once the slots before the
	// front and the empty ones behind it clearly outnumber the live ones.
	#compact(): void {
		const order = this.#order;
		while (this.#head < order.length && order[this.#head].entry === undefined) this.#head++;
		if (order.length > 2 * this.#live.size + ORDER_SLACK) {
			this.#order = order.slice(this.#head).filter((slot) => slot.entry !== undefined);
			this.#head = 0;
		}
	}

	/** Settle from a frame write: shed the session's live edges past their budget, and scan for idle groups once per second, so a track that only appends frames to open groups still ages. */
	settle(): void {
		this.reclaim();
		if (this.#expiryDue() && this.evictExpired(false)) this.#owner.settle();
	}

	/** Expire every idle group, from the pool's sweep. */
	sweep(): void {
		if (this.evictExpired(true)) this.#owner.settle();
		// A live edge alone never expires, so it needs no sweep to keep its track alive for.
		if (this.#owner.holdsDrops()) return;
		for (const entry of this.#live.keys()) if (!this.#owner.protects(entry)) return;
		this.pool.unregister(this as Track<Entry>);
	}

	// Claim the next write-driven idle scan once its time comes.
	#expiryDue(): boolean {
		const expiry = this.pool.expiryTicks;
		if (expiry === undefined) return false;
		const now = this.pool.now();
		if (now < this.#nextExpiry) return false;
		this.#nextExpiry = now + Math.min(expiry, EXPIRY_SCAN_TICKS);
		return true;
	}
}

let makeCharge: (track: Track<Entry>) => Charge;

/**
 * One cached group's last access, which its idle window runs from, and its route to its track's
 * idle scan. Cleared once the group leaves the cache, after which every operation is a no-op.
 */
export class Charge {
	#track?: Track<Entry>;
	#stamp: number;
	#bytes = 0;
	#taken = 0;

	private constructor(track: Track<Entry>) {
		this.#track = track;
		this.#stamp = track.pool.now();
	}

	static {
		makeCharge = (track) => new Charge(track);
	}

	/** The tick of the last access. */
	get accessed(): number {
		return this.#stamp;
	}

	/** Record an access, a read or a write, restarting the idle window. */
	touch(): void {
		const track = this.#track;
		if (track) this.#stamp = Math.max(this.#stamp, track.pool.now());
	}

	/** Bytes the group holds. */
	get bytes(): number {
		return this.#bytes;
	}

	/** The index below which some reader took every frame. */
	get taken(): number {
		return this.#taken;
	}

	/** Record that the group holds `bytes` now. */
	resize(bytes: number): void {
		this.#bytes = bytes;
		this.#track?.resized(this);
	}

	/** Record that a reader took every frame below `end`, an access too. */
	took(end: number): void {
		this.touch();
		this.#taken = Math.max(this.#taken, end);
		if (this.#taken > 0) this.#track?.took(this);
	}

	/** Shed the session past its live-edge budget and run the account's idle scan, after a frame write. */
	settle(): void {
		this.#track?.settle();
	}

	/** Detach from the account. Idempotent. */
	clear(): void {
		this.#track = undefined;
	}
}
