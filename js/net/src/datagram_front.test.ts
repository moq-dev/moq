import { afterEach, expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Producer as BroadcastProducer } from "./broadcast.ts";
import { useManualClock } from "./clock.test-util.ts";
import type * as datagram from "./datagram.ts";
import { defined } from "./defined.test-util.ts";
import { Dropped, NotFound, SessionCode, SessionError, StreamCode, StreamError } from "./error.ts";
import { hooks } from "./internal.ts";
import { Front } from "./resume.ts";
import { Timescale, Timestamp } from "./time.ts";
import { wireOf } from "./wire.ts";

// These mirror `rs/moq-net/src/model/datagram/front/test.rs`.

const NAME = "audio";
const useClock = useManualClock();

const cleanups: (() => void)[] = [];
afterEach(() => {
	for (const cleanup of cleanups.splice(0).reverse()) cleanup();
});

/** How the origin serves a broadcast: over a received route of a carried identity by default. */
interface Kind {
	local?: boolean;
	claim?: boolean;
	carried?: boolean;
}

/** A broadcast a front may serve from. */
class Upstream {
	readonly broadcast = new BroadcastProducer();
	readonly handle = this.broadcast.consume();
	#requests = 0;

	constructor() {
		cleanups.push(() => {
			this.handle.close();
			this.broadcast.close();
		});
	}

	/** One already serving the track. */
	static serving(info: Partial<datagram.Info> = {}) {
		const upstream = new Upstream();
		return { upstream, track: defined(upstream.broadcast.createDatagrams(NAME, info)) };
	}

	/** Collect the requests for datagram tracks from now on. */
	requests(): datagram.Request[] {
		const requests: datagram.Request[] = [];
		void (async () => {
			for (;;) {
				const request = await wireOf(this.broadcast).requestedDatagrams();
				if (!request) return;
				this.#requests++;
				requests.push(request);
			}
		})();
		return requests;
	}

	get requested(): number {
		return this.#requests;
	}
}

let superseded = false;

function frontOf(upstream?: Upstream, kind: Kind = {}): Front {
	superseded = false;
	const front = new Front(() => superseded);
	cleanups.push(() => front.conclude());
	if (upstream) serve(front, upstream, kind);
	return front;
}

function serve(front: Front, { handle }: Upstream, { local = false, claim = false, carried = true }: Kind = {}): void {
	front.serve(handle, local, claim, handle, carried);
}

function join(front: Front): datagram.Consumer {
	const reader = front.consumer.datagrams(NAME);
	cleanups.push(() => reader.close());
	return reader;
}

function observe(front: Front): datagram.Consumer | undefined {
	const reader = wireOf(front.consumer).liveDatagrams(NAME);
	if (reader) cleanups.push(() => reader.close());
	return reader;
}

const stamp = (key: number) => Timestamp.unscaled(BigInt(key));

function write(track: datagram.Producer, key: number): void {
	track.write({ timestamp: stamp(key), payload: new Uint8Array([key & 0xff]) });
}

/** Let every queued continuation run. */
async function settle(): Promise<void> {
	for (let i = 0; i < 24; i++) await Promise.resolve();
}

type Outcome = number | "ended" | Error | "pending";

/** A read left open across steps, as a waiting consumer's is. */
class Reading {
	#pending?: Promise<void>;
	#outcome?: Outcome;
	readonly consumer: datagram.Consumer;

	constructor(consumer: datagram.Consumer) {
		this.consumer = consumer;
	}

	/** Whether the open read already took what {@link next} will return. */
	get taken(): boolean {
		return this.#outcome !== undefined;
	}

	/** What the read yields once everything queued ran, leaving it open while it yields nothing. */
	async next(): Promise<Outcome> {
		this.#pending ??= this.consumer.recv().then(
			(next) => {
				this.#outcome = next ? next.timestamp.value : "ended";
			},
			(err) => {
				this.#outcome = err as Error;
			},
		);
		await settle();
		const outcome = this.#outcome;
		if (outcome === undefined) return "pending";
		this.#outcome = undefined;
		this.#pending = undefined;
		return outcome;
	}
}

function codeOf(outcome: unknown): StreamCode | undefined {
	return outcome instanceof StreamError ? outcome.code : undefined;
}

const unroutable = () => new StreamError(StreamCode.Unroutable);

test("a reader follows each replacement, in the order the serving route delivers", async () => {
	const [a, b, c] = [Upstream.serving(), Upstream.serving(), Upstream.serving()];
	const front = frontOf(a.upstream);
	const [reader, idle] = [new Reading(join(front)), new Reading(join(front))];
	write(a.track, 1);
	expect(await reader.next()).toBe(1);
	write(a.track, 2);

	// The old source loses its last reader at once, though neither was reading.
	serve(front, b.upstream);
	expect([a.track.priority.peek(), b.track.priority.peek()]).toEqual([undefined, 0]);
	write(b.track, 30);
	write(a.track, 3);
	write(b.track, 20);
	expect(await reader.next()).toBe(30);
	expect(await reader.next()).toBe(20);
	expect(await reader.next()).toBe("pending");

	serve(front, c.upstream);
	expect([b.track.priority.peek(), c.track.priority.peek()]).toEqual([undefined, 0]);
	write(c.track, 40);
	expect(await reader.next()).toBe(40);
	expect(await idle.next()).toBe(40);
	expect(await idle.next()).toBe("pending");

	reader.consumer.close();
	idle.consumer.close();
	expect(c.track.priority.peek()).toBeUndefined();
	expect(await reader.next()).toBe("ended");
});

test("one request reaches a replacement still answering, at its readers' highest priority", async () => {
	const a = Upstream.serving();
	const b = new Upstream();
	const requests = b.requests();
	const front = frontOf(a.upstream);
	const [low, high] = [new Reading(join(front)), new Reading(join(front))];
	high.consumer.setPriority(9);
	write(a.track, 1);
	expect(await low.next()).toBe(1);

	serve(front, b);
	expect(a.track.priority.peek()).toBeUndefined();
	expect(await low.next()).toBe("pending");
	expect(requests).toHaveLength(1);
	const [request] = requests;
	expect(request.priority.peek()).toBe(9);
	low.consumer.setPriority(12);
	expect(request.priority.peek()).toBe(12);
	low.consumer.close();
	const late = new Reading(join(front));
	expect(request.priority.peek()).toBe(9);

	const track = request.accept({});
	write(track, 5);
	expect(await high.next()).toBe(5);
	expect(await late.next()).toBe(5);
	expect(b.requested).toBe(1);

	// With everyone gone, a request still waiting is withdrawn.
	const c = new Upstream();
	const withdrawn = c.requests();
	serve(front, c);
	await settle();
	high.consumer.close();
	late.consumer.close();
	expect(withdrawn).toHaveLength(1);
	expect(withdrawn[0].closed.peek()).toBeInstanceOf(StreamError);
});

test("readers wait while no route serves", async () => {
	const front = frontOf();
	const early = new Reading(join(front));
	expect(await early.next()).toBe("pending");
	const info = early.consumer.info();
	const a = Upstream.serving({ priority: 3 });
	serve(front, a.upstream);
	write(a.track, 1);
	expect(await early.next()).toBe(1);
	expect((await info).priority).toBe(3);

	front.park();
	expect(a.track.priority.peek()).toBeUndefined();
	expect(await early.next()).toBe("pending");
	const late = new Reading(join(front));
	expect((await late.consumer.info()).priority).toBe(3);
	expect(await late.next()).toBe("pending");
	const b = Upstream.serving({ priority: 3 });
	serve(front, b.upstream);
	write(b.track, 2);
	expect(await early.next()).toBe(2);
	expect(await late.next()).toBe(2);

	front.park();
	front.conclude();
	for (const reader of [early, late]) expect(codeOf(await reader.next())).toBe(StreamCode.Unroutable);
	expect(() => front.consumer.datagrams(NAME)).toThrow(StreamError);
	expect(observe(front)).toBeUndefined();
});

test("a concluded front is read to the end of its last source", async () => {
	const a = Upstream.serving();
	const front = frontOf(a.upstream);
	const reader = new Reading(join(front));
	front.consumer.close();
	front.conclude();
	a.upstream.handle.close();
	a.upstream.broadcast.close();
	write(a.track, 1);
	a.track.finish();
	expect(await reader.next()).toBe(1);
	expect(await reader.next()).toBe("ended");

	const b = Upstream.serving();
	const other = frontOf(b.upstream);
	const failing = new Reading(join(other));
	other.conclude();
	hooks.abortDatagrams(b.track, new StreamError(StreamCode.GoingAway));
	expect(codeOf(await failing.next())).toBe(StreamCode.GoingAway);
});

for (const seen of [true, false]) {
	test(`a track finished as its route leaves ends cleanly (seen first: ${seen})`, async () => {
		const a = Upstream.serving();
		const front = frontOf(a.upstream);
		const reader = new Reading(join(front));
		expect(await reader.next()).toBe("pending");
		front.moved();
		a.track.finish();
		a.upstream.broadcast.close();
		if (seen) {
			expect(await reader.next()).toBe("pending");
			front.moved();
		}
		front.conclude();
		expect(await reader.next()).toBe("ended");
	});
}

for (const [field, other] of [
	["priority", { timescale: Timescale.MILLI, priority: 1 }],
	["timescale", {}],
] as const) {
	for (const answered of [true, false]) {
		test(`a replacement with another ${field} is refused (answered first: ${answered})`, async () => {
			const a = Upstream.serving({ timescale: Timescale.MILLI });
			const front = frontOf(a.upstream);
			const [reader, idle] = [new Reading(join(front)), new Reading(join(front))];
			expect(await reader.next()).toBe("pending");
			const b = new Upstream();
			const requests = b.requests();
			let track: datagram.Producer;
			if (answered) {
				track = defined(b.broadcast.createDatagrams(NAME, other));
				serve(front, b);
			} else {
				serve(front, b);
				await settle();
				track = requests[0].accept(other);
				await settle();
			}
			expect(track.priority.peek()).toBeUndefined();
			for (const { consumer } of [reader, idle]) {
				await expect(consumer.recv()).rejects.toThrow("changed its properties");
			}
			expect(await reader.next()).toBeInstanceOf(Error);
			// A lookup after it is of a new track.
			expect(await join(front).info()).toEqual({ timescale: null, priority: 0, ...other });
		});
	}
}

test("priorities and positions survive a switch", async () => {
	const [a, b] = [Upstream.serving(), Upstream.serving()];
	const front = frontOf(a.upstream);
	const first = new Reading(join(front));
	first.consumer.setPriority(5);
	write(a.track, 1);
	const copy = new Reading(first.consumer.clone());
	expect([await first.next(), await copy.next()]).toEqual([1, 1]);
	expect(copy.consumer.priority).toBe(5);
	copy.consumer.setPriority(-3);

	serve(front, b.upstream);
	expect(b.track.priority.peek()).toBe(5);
	write(b.track, 2);
	const behind = new Reading(first.consumer.clone());
	first.consumer.close();
	expect(b.track.priority.peek()).toBe(5);
	behind.consumer.setPriority(-9);
	expect(b.track.priority.peek()).toBe(-3);
	expect([await copy.next(), await behind.next()]).toEqual([2, 2]);
	expect(await behind.next()).toBe("pending");
	copy.consumer.close();
	behind.consumer.close();
	expect(b.track.priority.peek()).toBeUndefined();
	expect(() => behind.consumer.clone()).toThrow("closed");
});

test("an observer adds no demand, and joins a track as its source makes it", async () => {
	const front = frontOf();
	expect(observe(front)).toBeUndefined();
	const a = Upstream.serving();
	serve(front, a.upstream);
	const observer = new Reading(defined(observe(front)));
	expect(a.track.priority.peek()).toBeUndefined();
	write(a.track, 1);
	expect(await observer.next()).toBe(1);

	const b = new Upstream();
	const requests = b.requests();
	serve(front, b);
	expect(await observer.next()).toBe("pending");
	expect(requests).toHaveLength(0);
	const track = defined(b.broadcast.createDatagrams(NAME));
	expect(await observer.next()).toBe("pending");
	expect(track.priority.peek()).toBeUndefined();
	write(track, 2);
	expect(await observer.next()).toBe(2);

	// Its priority makes it a reader, which asks for the track.
	const c = new Upstream();
	const asked = c.requests();
	await settle();
	serve(front, c);
	observer.consumer.setPriority(4);
	await settle();
	expect(asked).toHaveLength(1);
	expect(asked[0].priority.peek()).toBe(4);
	observer.consumer.close();

	// One already being read is observed with it, even between routes.
	const reader = join(front);
	front.park();
	expect(hooks.datagramSameTrack(defined(observe(front)), reader)).toBe(true);
	// A name nobody reads has nothing to observe.
	expect(wireOf(front.consumer).liveDatagrams("other")).toBeUndefined();
});

// The waiting read follows whichever source serves, though none of them has the track yet.
for (const from of ["parked", "lost", "without the track"]) {
	test(`a waiting observer ${from} joins the next source's track`, async () => {
		const a = Upstream.serving();
		const front = frontOf(a.upstream);
		const observer = new Reading(defined(observe(front)));
		expect(await observer.next()).toBe("pending");
		if (from === "parked") front.park();
		else if (from === "lost") hooks.abortDatagrams(a.track, new StreamError(StreamCode.SessionClosed));
		else serve(front, new Upstream());
		expect(await observer.next()).toBe("pending");
		const b = new Upstream();
		serve(front, b);
		expect(await observer.next()).toBe("pending");
		const track = defined(b.broadcast.createDatagrams(NAME));
		await settle();
		write(track, 1);
		expect(await observer.next()).toBe(1);
	});
}

for (const early of [true, false]) {
	test(`a nested observer follows a track added before or after it waits (early: ${early})`, async () => {
		const a = Upstream.serving();
		const outer = frontOf(a.upstream);
		const observer = new Reading(defined(observe(outer)));
		const inner = frontOf();
		outer.serve(inner.consumer);
		expect(wireOf(outer.consumer).liveDatagrams("other")).toBeUndefined();
		const b = new Upstream();
		serve(inner, b);
		if (!early) expect(await observer.next()).toBe("pending");
		const track = defined(b.broadcast.createDatagrams(NAME));
		await settle();
		expect(await observer.next()).toBe("pending");
		expect(track.priority.peek()).toBeUndefined();
		write(track, 2);
		expect(await observer.next()).toBe(2);
	});
}

test("a read overlapping a switch drops the detached source's result", async () => {
	const [a, b] = [Upstream.serving(), Upstream.serving()];
	const front = frontOf(a.upstream);
	const reader = join(front);
	write(a.track, 1);
	const next = reader.recv();
	serve(front, b.upstream);
	write(b.track, 2);
	expect((await next)?.timestamp.value).toBe(2);
});

test("a hold is adopted across a switch", async () => {
	const [a, b] = [Upstream.serving(), Upstream.serving()];
	const front = frontOf(a.upstream);
	const asked = join(front);
	const held = hooks.observeDatagramConsumer(asked);
	expect(hooks.datagramSameTrack(held, asked)).toBe(true);
	asked.close();
	serve(front, b.upstream);
	write(b.track, 1);
	const fresh = join(front);
	expect(hooks.datagramSameTrack(held, fresh)).toBe(true);
	const adopted = new Reading(held.clone());
	adopted.consumer.setPriority(2);
	expect(b.track.priority.peek()).toBe(2);
	expect(await adopted.next()).toBe(1);

	expect(hooks.datagramSameTrack(held, join(frontOf(b.upstream)))).toBe(false);
	expect(hooks.datagramSameTrack(held, b.track.consume())).toBe(false);
	held.close();
	adopted.consumer.close();
});

// What a track's end means, by the source it came from.
const received: Kind = {};
const local: Kind = { local: true };
const minted: Kind = { claim: true, carried: false };
for (const [kind, leaving, end, after] of [
	[received, false, null, "ends"],
	[received, true, null, "waits"],
	[local, true, null, "waits"],
	[received, false, unroutable(), "waits"],
	[minted, false, unroutable(), "waits"],
	[local, false, unroutable(), "ends"],
	[local, true, unroutable(), "waits"],
	[received, false, new StreamError(StreamCode.GoingAway), "waits"],
	[received, false, new StreamError(StreamCode.SessionClosed), "waits"],
	[minted, false, new SessionError(SessionCode.Cancel), "waits"],
	[received, false, new StreamError(StreamCode.Internal), "asks again"],
	[minted, false, new StreamError(StreamCode.Internal), "ends"],
	[local, false, new StreamError(StreamCode.Cancel), "ends"],
	[local, false, new Dropped("gone"), "ends"],
	[received, false, new NotFound(NAME), "ends"],
	[received, true, new NotFound(NAME), "waits"],
	[received, true, new StreamError(StreamCode.Unauthorized), "ends"],
	[received, false, new StreamError(StreamCode.Unauthorized), "ends"],
	[received, false, new StreamError(StreamCode.MalformedTrack), "ends"],
] as const) {
	const from = `${kind.local ? "a local" : kind.claim ? "a claim's" : "a received"}${leaving ? " leaving" : ""}`;
	test(`${from} track ending as ${end ?? "finished"} ${after}`, async () => {
		const a = new Upstream();
		const requests = a.requests();
		const front = frontOf(a, kind);
		const reader = new Reading(join(front));
		expect(await reader.next()).toBe("pending");
		const track = requests[0].accept({});
		expect(await reader.next()).toBe("pending");
		if (end === null) track.finish();
		else hooks.abortDatagrams(track, end);
		if (leaving) a.broadcast.close();
		const got = await reader.next();
		if (after === "ends") {
			expect(got).toBe(end ?? "ended");
			return;
		}
		expect(got).toBe("pending");
		expect(requests).toHaveLength(after === "asks again" ? 2 : 1);
		if (after === "asks again") {
			// Only once for each source.
			hooks.abortDatagrams(requests[1].accept({}), end as Error);
			expect(await reader.next()).toBe(end as Error);
			return;
		}
		const b = Upstream.serving();
		serve(front, b.upstream);
		write(b.track, 1);
		expect(await reader.next()).toBe(1);
	});
}

// A publisher dropping its track resets the stream and has nothing to serve the retry.
test("a retry finding nothing reports the failure it followed", async () => {
	const a = new Upstream();
	const requests = a.requests();
	const front = frontOf(a);
	const reader = new Reading(join(front));
	expect(await reader.next()).toBe("pending");
	const failure = new StreamError(StreamCode.Internal);
	hooks.abortDatagrams(requests[0].accept({}), failure);
	expect(await reader.next()).toBe("pending");
	requests[1].reject(new NotFound(NAME));
	expect(await reader.next()).toBe(failure);
});

for (const [lost, delivered] of [
	[false, false],
	[false, true],
	[true, true],
	[true, false],
]) {
	test(`a lost track is asked again on news (claim lost: ${lost}, delivered: ${delivered})`, async () => {
		const a = new Upstream();
		const requests = a.requests();
		const front = frontOf(a, { claim: true, carried: false });
		const reader = new Reading(join(front));
		expect(await reader.next()).toBe("pending");
		let request = defined(requests.pop());
		if (delivered) {
			const track = request.accept({});
			expect(await reader.next()).toBe("pending");
			hooks.abortDatagrams(track, unroutable());
			expect(await reader.next()).toBe("pending");
			front.moved();
			await settle();
			request = defined(requests.pop());
		}
		request.reject(unroutable());
		expect(await reader.next()).toBe("pending");
		expect(requests).toHaveLength(0);
		superseded = lost;
		front.moved();
		await settle();
		if (lost && !delivered) {
			expect(codeOf(await reader.next())).toBe(StreamCode.Unroutable);
			expect(requests).toHaveLength(0);
			return;
		}
		request = defined(requests.pop());
		superseded = false;
		front.moved();
		request.reject(unroutable());
		expect(await reader.next()).toBe("pending");
		// The news came before the loss.
		defined(requests.pop()).reject(unroutable());
		expect(await reader.next()).toBe("pending");
		expect(requests).toHaveLength(0);
		front.conclude();
		expect(codeOf(await reader.next())).toBe(StreamCode.Unroutable);
	});
}

test("a front whose source has no such track answers as the source does", async () => {
	const front = frontOf(new Upstream(), local);
	await expect(front.consumer.datagrams(NAME).info()).rejects.toThrow(NotFound);
	await expect(front.consumer.datagrams(NAME).recv()).rejects.toThrow(NotFound);
	expect(observe(front)).toBeUndefined();
});

// Every reader shares the source's one buffer, held no longer than without a front.
test("an unchanged route reads as directly", async () => {
	const clock = useClock();
	const a = Upstream.serving();
	const front = frontOf(a.upstream);
	const direct = new Reading(a.track.consume());
	const readers = Array.from({ length: 64 }, () => new Reading(join(front)));
	for (let key = 0; key < 32; key++) {
		write(a.track, key);
		expect(await direct.next()).toBe(key);
		expect(await Promise.all(readers.map((reader) => reader.next()))).toEqual(readers.map(() => key));
	}

	write(a.track, 100);
	await clock.advance(Duration.millis(20));
	expect(await direct.next()).toBe(100);
	expect(await readers[0].next()).toBe(100);
	await clock.advance(Duration.millis(1));
	expect(await readers[1].next()).toBe("pending");
	direct.consumer.close();
});

test("a front serving from another front follows both", async () => {
	const [a, b, c] = [Upstream.serving(), Upstream.serving(), Upstream.serving()];
	const inner = frontOf(a.upstream);
	const outer = frontOf();
	outer.serve(inner.consumer);
	const reader = new Reading(join(outer));
	reader.consumer.setPriority(6);
	write(a.track, 1);
	const copy = new Reading(reader.consumer.clone());
	expect([await reader.next(), await copy.next()]).toEqual([1, 1]);

	serve(inner, b.upstream);
	expect([a.track.priority.peek(), b.track.priority.peek()]).toEqual([undefined, 6]);
	write(b.track, 2);
	expect(await reader.next()).toBe(2);

	serve(outer, c.upstream);
	expect([b.track.priority.peek(), c.track.priority.peek()]).toEqual([undefined, 6]);
	write(c.track, 3);
	expect(await reader.next()).toBe(3);
	copy.consumer.close();
});

test("closing a waiting reader ends its read with what it was closed with", async () => {
	const front = frontOf();
	const [clean, failed] = [new Reading(join(front)), new Reading(join(front))];
	expect([await clean.next(), await failed.next()]).toEqual(["pending", "pending"]);
	clean.consumer.close();
	failed.consumer.close(new Error("enough"));
	expect(await clean.next()).toBe("ended");
	expect(((await failed.next()) as Error).message).toBe("enough");
	const a = Upstream.serving();
	serve(front, a.upstream);
	expect(a.track.priority.peek()).toBeUndefined();
});

// Seeded sequences of everything a front, a source, and a reader may do, against the plain
// statement of what readers see: whatever is written to the serving source from when they join it,
// in order, and nothing else.
test("any sequence keeps one subscription", async () => {
	for (let seed = 1; seed <= 300; seed++) await new Sequence(seed).run(80);
});

interface Read {
	reading: Reading;
	/** Undefined for an observer. */
	priority: number | undefined;
	/** Written since it joined the serving source, and yet to be read. */
	owed: number[];
}

/** A source and its track as the test publishes it. */
interface Serving {
	upstream: Upstream;
	requests: datagram.Request[];
	asked?: datagram.Request;
	live?: datagram.Producer;
}

class Sequence {
	#seed: number;
	#front = frontOf();
	#reads: Read[] = [];
	#serving?: Serving;
	/** Every track no longer served, each of which must have been let go. */
	#retired: datagram.Producer[] = [];
	#key = 0;
	#concluded = false;
	#log: string[];

	constructor(seed: number) {
		this.#seed = Math.imul(seed, 0x9e3779b1) >>> 0;
		this.#log = [`seed ${seed}`];
	}

	#random(below: number): number {
		this.#seed ^= this.#seed << 13;
		this.#seed ^= this.#seed >>> 17;
		this.#seed ^= this.#seed << 5;
		this.#seed >>>= 0;
		return this.#seed % below;
	}

	#pick(): Read | undefined {
		return this.#reads[this.#random(Math.max(this.#reads.length, 1))];
	}

	#say(): string {
		return this.#log.join(" ");
	}

	async run(steps: number): Promise<void> {
		for (let i = 0; i < steps; i++) {
			await this.#step();
			await this.#check();
		}
		for (const read of this.#reads.splice(0)) read.reading.consumer.close();
		await this.#check();
		this.#front.conclude();
		for (const cleanup of cleanups.splice(0).reverse()) cleanup();
	}

	#retire(): void {
		if (this.#serving?.live) this.#retired.push(this.#serving.live);
		this.#serving = undefined;
		for (const read of this.#reads) read.owed = read.owed.slice(0, read.reading.taken ? 1 : 0);
	}

	async #step(): Promise<void> {
		const op = this.#random(16);
		this.#log.push(`${op}`);
		const serving = this.#serving;
		if (op <= 1 && !this.#concluded) {
			const upstream = new Upstream();
			const requests = upstream.requests();
			const live = this.#random(2) === 0 ? undefined : defined(upstream.broadcast.createDatagrams(NAME));
			serve(this.#front, upstream);
			this.#retire();
			this.#serving = { upstream, requests, live };
		} else if (op === 2 && !this.#concluded) {
			this.#front.park();
			this.#retire();
		} else if (op === 3) {
			await this.#drain();
			this.#front.moved();
		} else if (op === 4 && this.#random(8) === 0) {
			this.#front.conclude();
			this.#concluded = true;
			await this.#drain(StreamCode.Unroutable);
		} else if (op === 5 || op === 6) {
			if (this.#concluded) expect(() => this.#front.datagrams(NAME)).toThrow(StreamError);
			else this.#reads.push({ reading: new Reading(this.#front.datagrams(NAME)), priority: 0, owed: [] });
		} else if (op === 7) {
			const consumer = this.#front.liveDatagrams(NAME);
			if (consumer) this.#reads.push({ reading: new Reading(consumer), priority: undefined, owed: [] });
		} else if (op === 8) {
			const read = this.#pick();
			if (read) {
				// An open read already took what it settled with, which its copy is past.
				await this.#drain();
				if (this.#reads.includes(read)) {
					const reading = new Reading(read.reading.consumer.clone());
					this.#reads.push({ reading, priority: read.priority, owed: [...read.owed] });
				}
			}
		} else if (op === 9) {
			const priority = this.#random(20) - 10;
			const read = this.#pick();
			if (read) {
				read.reading.consumer.setPriority(priority);
				read.priority = priority;
			}
		} else if (op === 10) {
			const read = this.#pick();
			if (read) {
				read.reading.consumer.close();
				this.#reads.splice(this.#reads.indexOf(read), 1);
			}
		} else if (op >= 11 && op <= 13) {
			if (serving?.live) {
				this.#key++;
				write(serving.live, this.#key);
				for (const read of this.#reads) read.owed.push(this.#key);
			}
			for (const track of this.#retired) if (track.closed.peek() === undefined) write(track, 1_000_000);
		} else if (op === 14 && serving?.asked) {
			serving.live = serving.asked.accept({});
			serving.asked = undefined;
		} else if (op === 15) {
			const end = this.#random(4);
			await this.#drain();
			const live = serving?.live;
			if (serving && live) {
				serving.live = undefined;
				const code = (["ended", StreamCode.Internal, StreamCode.Unauthorized, StreamCode.Unroutable] as const)[
					end
				];
				if (code === "ended") live.finish();
				else hooks.abortDatagrams(live, new StreamError(code));
				await this.#drain(code);
			}
			// The news that brings back whoever the source lost.
			if (end === 3) this.#front.moved();
		}
		// Usually read, and otherwise left behind for a later step.
		if (this.#random(4) !== 0) await this.#drain();
	}

	/** Read everything owed, forgetting the readers that ended. */
	async #drain(terminal?: StreamCode | "ended"): Promise<void> {
		for (;;) {
			const reads = [...this.#reads];
			const outcomes = await Promise.all(reads.map((read) => read.reading.next()));
			let more = false;
			for (const [index, read] of reads.entries()) {
				const outcome = outcomes[index];
				if (outcome === "pending") {
					expect(read.owed, this.#say()).toEqual([]);
				} else if (typeof outcome === "number") {
					expect(outcome, this.#say()).toBe(read.owed.shift() as number);
					more = true;
				} else {
					expect(terminal, this.#say()).toBeDefined();
					expect(outcome === "ended" ? outcome : codeOf(outcome), this.#say()).toBe(terminal);
					this.#reads.splice(this.#reads.indexOf(read), 1);
				}
			}
			if (!more) return;
		}
	}

	async #check(): Promise<void> {
		await settle();
		for (const track of this.#retired) expect(track.priority.peek(), this.#say()).toBeUndefined();
		const serving = this.#serving;
		if (!serving) return;
		for (const request of serving.requests.splice(0)) {
			if (request.closed.peek() !== undefined) continue;
			// The one before it was withdrawn by its last reader.
			if (serving.asked) expect(serving.asked.closed.peek(), this.#say()).toBeDefined();
			expect(serving.live, this.#say()).toBeUndefined();
			serving.asked = request;
		}
		if (serving.asked?.closed.peek() !== undefined) serving.asked = undefined;
		const priorities = this.#reads.flatMap(({ priority }) => priority ?? []);
		const wanted = priorities.length === 0 ? undefined : Math.max(...priorities);
		const upstream = serving.live ?? serving.asked;
		if (upstream) expect(upstream.priority.peek(), this.#say()).toBe(wanted);
	}
}
