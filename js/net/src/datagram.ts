/**
 * Datagram tracks: live, unreliable payloads keyed by their timestamp.
 *
 * @module
 */
import { Clock, Duration, type Instant } from "@moq/clock";
import { type GetPromise, type Getter, Once, Signal } from "@moq/signals";
import { StreamCode, StreamError } from "./error.ts";
import { type DatagramEntry, type DatagramRoute, hooks } from "./internal.ts";
import { Queue } from "./queue.ts";
import { rescale } from "./rescale.ts";
import { Timescale, type Timestamp } from "./time.ts";
import { max } from "./util/key.ts";
import { checkName } from "./util/utf8.ts";

/**
 * A single unreliable payload, keyed by its timestamp as a group is by its start: the same key
 * always carries the same payload, and new content takes a fresh key.
 */
export interface Datagram {
	/**
	 * The datagram's key: its presentation timestamp in the track's timescale, or on a
	 * scale-less track a bare {@link Timestamp.unscaled} key.
	 */
	timestamp: Timestamp;
	/** The datagram payload. */
	payload: Uint8Array;
}

/** Publisher properties fixed for the lifetime of a datagram track. */
export interface Info {
	/**
	 * Timestamp units per second, or `null` for a scale-less (untimed) track, whose datagrams'
	 * timestamps are bare {@link Timestamp.unscaled} keys.
	 */
	timescale: Timescale | null;
	/** Publisher priority, higher first, breaking ties between subscriber priorities. */
	priority: number;
}

// One shared buffer holds what some consumer has yet to read, only across the hop from a
// writer to the session that flushes it to the transport: a burst up to Linux's default UDP
// send buffer, each datagram costing its payload plus ENTRY_COST so empty payloads are bounded
// too, for at most MAX_AGE, so a reader that stalled resumes live. A track measures that age on
// the clock it captured when created, so installing or closing a clock mid-track never compares
// instants from two. moq-net's model/datagram.rs holds the same bounds.
const MAX_BYTES = 212_992;
const ENTRY_COST = 64;
const MAX_AGE = Duration.millis(20);
const MAX_PAYLOAD = 65535;

function priority(value: number): number {
	if (!Number.isInteger(value) || value < -128 || value > 127) throw new RangeError(`invalid priority: ${value}`);
	return value;
}

/** A buffered datagram with the key it carried on a legacy hop, which a hop to the same kind of peer sends again. */
interface Stored {
	datagram: Datagram;
	/** A moq-lite 05/06 sequence or a moq-transport Group ID; `undefined` from a producer. */
	wire?: bigint;
	/** The consumers yet to read it: those live when it was written, plus clones since of one that had not. */
	unread: number;
	/** When it was written, which MAX_AGE counts from. */
	written: Instant;
}

function cost(stored: Stored): number {
	return stored.datagram.payload.byteLength + ENTRY_COST;
}

function expired(stored: Pick<Stored, "written">, at: Instant): boolean {
	return at.since(stored.written).gt(MAX_AGE);
}

class State {
	clock = Clock.current();
	info = new Signal<Info | undefined>(undefined);
	closed = new Once<Error | null>();
	changed = new Signal(0);
	priority = new Signal<number | undefined>(undefined);
	consumers = new Map<object, number | undefined>();
	buffer = new Queue<Stored>();
	bytes = 0;
	offset = 0n;

	release(): void {
		this.offset += BigInt(this.buffer.length);
		this.buffer = new Queue();
		this.bytes = 0;
	}

	/** Drop the oldest datagrams every consumer has read or that expired, then the oldest over the budget, though never the newest. */
	trim(at: Instant): void {
		for (;;) {
			const oldest = this.buffer.first;
			if (!oldest) return;
			const gone = oldest.unread === 0 || expired(oldest, at);
			if (!gone && (this.bytes <= MAX_BYTES || this.buffer.length === 1)) return;
			this.buffer.shift();
			this.bytes -= cost(oldest);
			this.offset++;
		}
	}

	/** Count a consumer at `cursor` in (`delta` 1) or out (-1) of the held datagrams it has yet to read. */
	countUnread(cursor: bigint, delta: 1 | -1): void {
		const start = cursor > this.offset ? Number(cursor - this.offset) : 0;
		for (let index = start; index < this.buffer.length; index++) (this.buffer.at(index) as Stored).unread += delta;
	}

	/** Told as the track ends, before it closes, with whether it finished. */
	onEnd: ((finished: boolean) => void)[] = [];

	end(error?: Error): void {
		if (this.closed.peek() !== undefined) return;
		for (const listener of this.onEnd.splice(0)) listener(error === undefined);
		this.closed.set(error ?? null);
		if (error || this.consumers.size === 0) this.release();
	}

	updatePriority(): void {
		let highest: number | undefined;
		for (const value of this.consumers.values())
			if (value !== undefined) highest = Math.max(highest ?? -128, value);
		this.priority.set(highest);
		if (this.consumers.size === 0) {
			if (this.info.peek() === undefined) this.end(new StreamError(StreamCode.Cancel));
			if (this.closed.peek() !== undefined) this.release();
		}
	}
}

async function info(state: State, local?: GetPromise<Error | null>): Promise<Info> {
	for (;;) {
		const value = state.info.peek();
		if (value) return value;
		const left = local?.peek();
		if (left !== undefined) throw left ?? new StreamError(StreamCode.Cancel);
		const closed = state.closed.peek();
		if (closed !== undefined) throw closed ?? new Error("datagram track closed before its info");
		await (local !== undefined
			? Signal.race(state.info, state.closed, local)
			: Signal.race(state.info, state.closed));
	}
}

let consume: (name: string, from: State | DatagramRoute, cursor?: bigint, priority?: number | null) => Consumer;
let accept: (producer: Producer, properties: Partial<Info>) => Producer;

// The properties a producer is built with while a request for it waits to be accepted. Not
// exported, so only this package builds a producer without its properties.
const PENDING: Partial<Info> = Object.freeze({});
let push: (state: State, datagram: Datagram, wire?: bigint) => void;

/** Writes a live datagram track, independently of any stream track of the same name. */
export class Producer {
	/** The track's name within its broadcast. */
	readonly name: string;
	#state = new State();
	#broadcastClosed?: GetPromise<null>;

	/** A track named `name` with these publisher properties; an omitted one takes its default. */
	constructor(name: string, properties: Partial<Info>) {
		checkName(name);
		this.name = name;
		if (properties !== PENDING) this.#accept(properties);
	}

	static {
		hooks.pendingDatagrams = (name) => new Producer(name, PENDING);
		hooks.bindDatagrams = (producer, broadcastClosed) => {
			producer.#broadcastClosed = broadcastClosed;
		};
		accept = (producer, properties) => producer.#accept(properties);
		push = (state, datagram, wire) => {
			const closed = state.closed.peek();
			if (closed !== undefined) throw closed ?? new Error("datagram track is closed");
			const properties = state.info.peek();
			if (!properties) throw new Error("datagram track has not been accepted");
			if (datagram.payload.byteLength > MAX_PAYLOAD) throw new Error("datagram payload too large");
			const timestamp = rescale(properties, datagram.timestamp);
			// Nobody to hold it for: a consumer joining later starts past it.
			if (state.consumers.size === 0) return;
			// A small view must not pin a peer's larger receive buffer.
			const payload = new Uint8Array(datagram.payload);
			const stored = {
				datagram: { timestamp, payload },
				wire,
				unread: state.consumers.size,
				written: state.clock.now(),
			};
			state.bytes += cost(stored);
			state.buffer.push(stored);
			state.trim(stored.written);
			state.changed.update((revision) => revision + 1);
		};
		hooks.writeDatagramWire = (producer, datagram, wire) => push(producer.#state, datagram, wire);
		hooks.observeDatagrams = (producer) => consume(producer.name, producer.#state, undefined, null);
		hooks.datagramInfo = (producer) => producer.#state.info.peek();
		hooks.onDatagramsEnd = (producer, listener) => producer.#state.onEnd.push(listener);
		hooks.closeUnusedDatagrams = (producer) => {
			if (producer.#state.consumers.size > 0) return false;
			producer.close();
			return true;
		};
		hooks.abortDatagrams = (producer, error) => producer.#state.end(error);
	}

	// Commit the immutable publisher properties, returning this producer.
	#accept(properties: Partial<Info>): this {
		try {
			const state = this.#state;
			if (state.closed.peek() !== undefined) throw state.closed.peek() ?? new Error("datagram track is closed");
			if (state.info.peek() !== undefined) throw new Error("datagram track is already accepted");
			const timescale = properties.timescale == null ? null : Timescale(properties.timescale);
			state.info.set(Object.freeze({ timescale, priority: priority(properties.priority ?? 0) }));
			return this;
		} catch (error) {
			// Waiting consumers learn why, as a refused request tells them.
			this.#state.end(error instanceof Error ? error : new Error(String(error)));
			throw error;
		}
	}

	/** The track's publisher properties, once accepted. */
	info(): Promise<Info> {
		return info(this.#state);
	}

	/** The highest subscriber priority, or undefined while nobody reads. */
	get priority(): Getter<number | undefined> {
		return this.#state.priority;
	}

	/** The track's terminal result: null for a finish, or its abort error. */
	get closed(): GetPromise<Error | null> {
		return this.#state.closed;
	}

	/** A new consumer, starting with the next datagram written. */
	consume(): Consumer {
		return consume(this.name, this.#state);
	}

	/**
	 * Write a datagram, keyed by its timestamp.
	 *
	 * The same timestamp must always carry the same payload, and new content takes a fresh one;
	 * the track doesn't check, and delivers a repeat or an older key, since datagrams are
	 * unordered. A timestamp that doesn't match the track's timescale throws a
	 * `TimestampMismatch`.
	 */
	write(datagram: Datagram): void {
		push(this.#state, datagram);
	}

	/** End cleanly; existing consumers first read their buffered datagrams. */
	finish(): void {
		this.#state.end();
	}

	/**
	 * Release this producer. Unless it finished, discard buffered datagrams and end reads
	 * with an `Unroutable` {@link StreamError} if the broadcast closed first, or `Cancel` otherwise.
	 */
	close(): void {
		const code = this.#broadcastClosed?.peek() === null ? StreamCode.Unroutable : StreamCode.Cancel;
		this.#state.end(new StreamError(code, { message: `datagram track ${this.name} closed without finish` }));
	}
}

/**
 * A datagram track requested on demand, waiting for its publisher's answer.
 * @internal Wire layers only.
 */
export class Request {
	#producer: Producer;
	#pending: Set<Request>;
	private constructor(producer: Producer, pending: Set<Request>) {
		this.#producer = producer;
		this.#pending = pending;
		pending.add(this);
	}
	static {
		hooks.datagramRequest = (producer, pending) => new Request(producer, pending);
	}
	/** The requested track's name. */
	get name(): string {
		return this.#producer.name;
	}
	/** The highest priority among its waiting consumers. */
	get priority(): Getter<number | undefined> {
		return this.#producer.priority;
	}
	/** Settles when the request or its accepted producer ends. */
	get closed(): GetPromise<Error | null> {
		return this.#producer.closed;
	}
	/** Accept the request and produce datagrams with these properties. */
	accept(properties: Partial<Info> = {}): Producer {
		this.#pending.delete(this);
		return accept(this.#producer, properties);
	}
	/** Refuse the request with the error its consumers receive. */
	reject(error: Error): void {
		this.#pending.delete(this);
		hooks.abortDatagrams(this.#producer, error);
	}
}

/**
 * Reads datagrams in arrival order, live from when this consumer was created.
 *
 * One from an origin follows the route serving its broadcast: when another takes over, it reads
 * live from that one instead, and it waits while none serves.
 */
export class Consumer {
	/** The track's name within its broadcast. */
	readonly name: string;
	// The track itself, or on an origin's front the route to whichever source serves it.
	#from: State | DatagramRoute;
	#cursor = 0n;
	#closed = new Once<Error | null>();
	#priority: Signal<number>;

	private constructor(name: string, from: State | DatagramRoute, cursor?: bigint, value: number | null = 0) {
		this.name = name;
		this.#from = from;
		this.#priority = new Signal(value ?? 0);
		if (!(from instanceof State)) return;
		this.#cursor = cursor ?? from.offset + BigInt(from.buffer.length);
		if (from.closed.peek() === undefined || cursor !== undefined) {
			from.countUnread(this.#cursor, 1);
			from.consumers.set(this, value ?? undefined);
			from.updatePriority();
		}
	}
	static {
		consume = (name, from, cursor, priority) => new Consumer(name, from, cursor, priority);
		hooks.routedDatagrams = (name, route) => consume(name, route);
		hooks.recvDatagramWire = (consumer) => consumer.#next();
		hooks.datagramExpired = (entry) => expired(entry, entry.clock.now());
		hooks.datagramPriority = (consumer) => consumer.#priority;
		hooks.datagramClosed = (consumer) => consumer.#closed;
		hooks.peekDatagrams = (consumer) => {
			const from = consumer.#from;
			return from instanceof State ? (from.info.peek() ?? from.closed.peek()) : from.peek();
		};
		hooks.datagramSameTrack = (a, b) => {
			const [x, y] = [a.#from, b.#from];
			return x instanceof State || y instanceof State ? x === y : x.same(y);
		};
		hooks.observeDatagramConsumer = (consumer) => consumer.#clone(true);
	}

	/** The track's publisher properties, once accepted. */
	async info(): Promise<Info> {
		const from = this.#from;
		if (from instanceof State) return info(from, this.#closed);
		for (;;) {
			const answer = from.peek();
			if (answer && !(answer instanceof Error)) return answer;
			const left = this.#closed.peek();
			if (left !== undefined) throw left ?? new StreamError(StreamCode.Cancel);
			if (answer !== undefined) throw answer ?? new Error("datagram track closed before its info");
			await from.answer(this.#closed);
		}
	}

	/** This consumer's subscriber priority. */
	get priority(): number {
		return this.#priority.peek();
	}

	/** Change this consumer's priority, higher first. */
	setPriority(value: number): void {
		this.#priority.set(priority(value));
		const from = this.#from;
		if (!(from instanceof State)) {
			if (this.#closed.peek() === undefined) from.setPriority(value);
			return;
		}
		if (!from.consumers.has(this)) return;
		from.consumers.set(this, value);
		from.updatePriority();
	}

	/** Another consumer at the same position and priority. */
	clone(): Consumer {
		const from = this.#from;
		const passive =
			from instanceof State
				? from.consumers.has(this) && from.consumers.get(this) === undefined
				: from.priority === undefined;
		return this.#clone(passive);
	}

	#clone(passive: boolean): Consumer {
		if (this.#closed.peek() !== undefined) throw new Error("datagram consumer is closed");
		const from = this.#from;
		const value = passive ? null : this.#priority.peek();
		return consume(this.name, from instanceof State ? from : from.copy(passive), this.#cursor, value);
	}

	/** Read the next datagram as a copy this consumer owns, skipping any dropped by the bounded shared buffer. */
	async recv(): Promise<Datagram | undefined> {
		return (await this.#next())?.datagram;
	}

	async #next(): Promise<DatagramEntry | undefined> {
		const state = this.#from;
		if (!(state instanceof State)) return state.next(this.#closed);
		for (;;) {
			const local = this.#closed.peek();
			if (local !== undefined) {
				if (local) throw local;
				return;
			}
			const closed = state.closed.peek();
			if (closed instanceof Error) throw closed;
			this.#cursor = max(this.#cursor, state.offset);
			// Skip what expired, counting out of each datagram passed, and read the first that has not.
			const at = state.clock.now();
			const counted = state.consumers.has(this);
			let stored: Stored | undefined;
			for (;;) {
				const next = state.buffer.at(Number(this.#cursor - state.offset));
				if (!next) break;
				this.#cursor++;
				if (counted) next.unread--;
				if (!expired(next, at)) {
					stored = next;
					break;
				}
			}
			if (counted) state.trim(at);
			if (stored) {
				// The buffered entry is shared by every reader and charged to the byte bound, so
				// each reader gets its own envelope and payload to change as it likes.
				const { timestamp, payload } = stored.datagram;
				return {
					datagram: { timestamp, payload: payload.slice() },
					wire: stored.wire,
					written: stored.written,
					clock: state.clock,
				};
			}
			if (closed !== undefined) return;
			await Signal.race(state.changed, state.closed, this.#closed);
		}
	}

	/** Release this consumer and wake its pending reads. */
	close(error?: Error): void {
		if (this.#closed.peek() !== undefined) return;
		this.#closed.set(error ?? null);
		const from = this.#from;
		if (!(from instanceof State)) {
			from.close();
			return;
		}
		if (from.consumers.delete(this)) {
			from.countUnread(this.#cursor, -1);
			from.trim(from.clock.now());
		}
		from.updatePriority();
	}
}
