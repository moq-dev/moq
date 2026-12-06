/**
 * Resume checked against a model of one logical track, mirroring the Rust `model::resume_model`.
 *
 * Random sequences of route flips, route failures, give-ups, short closes, ranges, cache expiry,
 * and reader joins and leaves drive an origin's fronts on the manual clock. Every reader's groups,
 * frames, drops, and end are checked against what one plain cursor on the logical track would see:
 * every group its range and staleness budget allow, in its order, and once while its range holds it.
 * A second identity, priced below the first, wins the path while older readers stay on theirs until
 * it has no route left, then end with an error.
 *
 * `MOQ_RESUME_SEED` and `MOQ_RESUME_CASES` pick the cases; nightly sweeps a fresh seed.
 */

import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import fc from "fast-check";
import { Consumer as BroadcastConsumer, Producer as BroadcastProducer } from "./broadcast.ts";
import * as cache from "./cache.ts";
import { defined } from "./defined.test-util.ts";
import { NotFound, StreamCode, StreamError, TooFarBehind } from "./error.ts";
import type { Frame, Consumer as GroupConsumer, Producer as GroupProducer } from "./group.ts";
import { toHop, WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import { hooks } from "./internal.ts";
import { type Consumer as OriginConsumer, Producer as OriginProducer, type Requesting } from "./origin.ts";
import * as Path from "./path.ts";
import { withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import type * as track from "./track.ts";
import { overrideBroadcastWire, wireOf } from "./wire.ts";

/** Groups in the logical track; group `g` has `1 + g % 3` frames. */
const GROUPS = 12;
/** Routes per identity, cheaper the higher the slot. */
const SLOTS = 3;
/** The first identity, then one whose routes all undercut it. */
const IDENTITIES: readonly Identity.Valid[] = [Identity.parse("first"), Identity.parse("second")];
const READERS = 4;
const PATH = Path.from("room/alice");
/** A budget spanning about three groups. */
const SHORT = Duration.millis(3);

const enc = new TextEncoder();
const dec = new TextDecoder();

function frames(group: number): number {
	return 1 + (group % 3);
}

/** Frame `frame` of `group` as identity number `identity` publishes it: every route of one identity carries it. */
function payload(identity: number, group: number, frame: number): string {
	return `i${identity}:${group}.${frame}`;
}

/** How a route fails: its session closes on the far side. */
function routeFailure(): Error {
	return new StreamError(StreamCode.SessionClosed);
}

/** A verdict on content, not a route failing: another route may still deliver it. */
function giveUp(): Error {
	return new StreamError(StreamCode.DeliveryTimeout);
}

/**
 * The staleness budget of a reader with no range. Only a live join has one: a reader with a range
 * asks for history and reads all of it. `"hour"` takes every group from the oldest, as history;
 * `"short"` is a live join reaching back past every group, taking only those within {@link SHORT}.
 */
type Budget = "hour" | "short";

/** Whether `spec`'s reader with `range` reads a live join whose groups expire within a case. */
function expires(spec: Spec, range: Range): boolean {
	return spec.budget === "short" && range === undefined;
}
type Range = readonly [number, number] | undefined;

interface Spec {
	/** Sequence order through {@link track.Ordered} rather than arrival order. */
	ordered: boolean;
	budget: Budget;
	/** The subscription's one group range, or the default. */
	range: Range;
	/** Polls drops from the start, as a publisher forwarding them does. */
	drops: boolean;
}

type Op =
	/** The route announces itself to the origin. */
	| { kind: "up"; identity: number; slot: number }
	/** The route's session fails, failing its copy. */
	| { kind: "down"; identity: number; slot: number }
	/**
	 * The route's copy gets up to `frames` more frames of `group`, or of the lowest group it
	 * lacks, finishing the group once complete.
	 */
	| { kind: "write"; identity: number; slot: number; group?: number; frames: number }
	/** The route gives up `group` with a verdict on its content. */
	| { kind: "giveUp"; identity: number; slot: number; group: number }
	/**
	 * The route's copy closes `group`, or the lowest group it still writes, where it got to,
	 * without saying it is whole, as a relay whose upstream closed the group does; with `down`,
	 * the route then fails before any reader looks, so the front replaces the copy that closed it.
	 */
	| { kind: "close"; identity: number; slot: number; group?: number; down: boolean }
	/** The route's copy declares the track's end, once it holds the last group. */
	| { kind: "end"; identity: number; slot: number }
	| { kind: "advance"; ms: number }
	/** Long enough for idle cached groups to expire. */
	| { kind: "expire" }
	| { kind: "join"; reader: number; spec: Spec }
	| { kind: "leave"; reader: number }
	/** Replace the subscription's group range. */
	| { kind: "ranges"; reader: number; range: Range }
	/** Replace the reader's local group bounds. */
	| { kind: "bounds"; reader: number; range: Range }
	/** Poll the reader whether or not it was woken. */
	| { kind: "read"; reader: number };

interface Case {
	ops: Op[];
	/** Every live route declares the end once it has caught up. */
	finish: boolean;
	/**
	 * The routes are local publishers rather than received copies: only for a regression of a local
	 * track's own rules, which no JS track test covers.
	 */
	local?: boolean;
}

const range: fc.Arbitrary<Range> = fc.option(
	fc
		.tuple(fc.nat({ max: GROUPS - 1 }), fc.integer({ min: 1, max: GROUPS }))
		.map(([start, len]): Range => [start, Math.min(start + len, GROUPS)]),
	{ nil: undefined, freq: 2 },
);
const identity = fc.nat({ max: IDENTITIES.length - 1 });
const slot = fc.nat({ max: SLOTS - 1 });
const reader = fc.nat({ max: READERS - 1 });
const spec: fc.Arbitrary<Spec> = fc.record({
	ordered: fc.boolean(),
	budget: fc.oneof(
		{ arbitrary: fc.constant<Budget>("hour"), weight: 3 },
		{ arbitrary: fc.constant<Budget>("short"), weight: 1 },
	),
	range,
	drops: fc.boolean(),
});
const op: fc.Arbitrary<Op> = fc.oneof(
	{
		weight: 30,
		arbitrary: fc.record({
			kind: fc.constant("write" as const),
			identity,
			slot,
			group: fc.oneof(
				{ weight: 7, arbitrary: fc.constant(undefined) },
				{ weight: 3, arbitrary: fc.nat({ max: GROUPS - 1 }) },
			),
			frames: fc.integer({ min: 1, max: 3 }),
		}),
	},
	{ weight: 8, arbitrary: fc.record({ kind: fc.constant("up" as const), identity, slot }) },
	{ weight: 6, arbitrary: fc.record({ kind: fc.constant("down" as const), identity, slot }) },
	{
		weight: 4,
		arbitrary: fc.record({
			kind: fc.constant("giveUp" as const),
			identity,
			slot,
			group: fc.nat({ max: GROUPS - 2 }),
		}),
	},
	{
		weight: 4,
		arbitrary: fc.record({
			kind: fc.constant("close" as const),
			identity,
			slot,
			group: fc.oneof(
				{ weight: 7, arbitrary: fc.constant(undefined) },
				{ weight: 3, arbitrary: fc.nat({ max: GROUPS - 1 }) },
			),
			down: fc.boolean(),
		}),
	},
	{ weight: 2, arbitrary: fc.record({ kind: fc.constant("end" as const), identity, slot }) },
	{
		weight: 6,
		arbitrary: fc.record({ kind: fc.constant("advance" as const), ms: fc.integer({ min: 1, max: 200 }) }),
	},
	{ weight: 1, arbitrary: fc.constant({ kind: "expire" as const }) },
	{ weight: 10, arbitrary: fc.record({ kind: fc.constant("join" as const), reader, spec }) },
	{ weight: 3, arbitrary: fc.record({ kind: fc.constant("leave" as const), reader }) },
	{ weight: 3, arbitrary: fc.record({ kind: fc.constant("ranges" as const), reader, range }) },
	{ weight: 2, arbitrary: fc.record({ kind: fc.constant("bounds" as const), reader, range }) },
	{ weight: 8, arbitrary: fc.record({ kind: fc.constant("read" as const), reader }) },
);
const cases: fc.Arbitrary<Case> = fc.record({
	ops: fc.array(op, { minLength: 1, maxLength: 63, size: "max" }),
	finish: fc.boolean(),
});

/** One route's copy of the logical track, as its upstream publishes it. */
interface Copy {
	track: track.Producer;
	/** Answers the front's requests for the route until the route goes. */
	serving: { close(): void };
	broadcast: BroadcastProducer;
	/** Frames written per group, with the writer while the group is open, and whether it closed short. */
	groups: Map<number, { written: number; writer?: GroupProducer; closed?: boolean }>;
	givenUp: Set<number>;
}

/** Answers a fetch of `sequence` that `local`, the route's own cache, may serve. */
type Fill = (key: number, local: () => Promise<GroupConsumer>) => Promise<GroupConsumer>;

/** A route's broadcast, which fetches upstream what its cache lacks, the way a relay forwards a fetch. */
class Upstream extends BroadcastConsumer {
	#fill: Fill;

	constructor(fill: Fill, state?: never) {
		super(state);
		const local = wireOf(this).fetchGroup;
		if (!local) throw new Error("a produced broadcast always fetches");
		overrideBroadcastWire(this, {
			fetchGroup: (name, key, options) => fill(Number(key), () => local(name, key, options)),
		});
		this.#fill = fill;
	}

	/** Serve `broadcast`, fetching through `fill`. */
	static of(broadcast: BroadcastProducer, fill: Fill): Upstream {
		const base = broadcast.consume();
		const upstream = new Upstream(fill, (base as Upstream).shareState());
		base.close();
		return upstream;
	}

	override clone(): Upstream {
		return new Upstream(this.#fill, this.shareState());
	}
}

function complete(copy: Copy, group: number): boolean {
	return copy.groups.get(group)?.written === frames(group);
}

/** Whether the route's copy closed `group` short at `at` frames, or at all when `at` is omitted. */
function closed(copy: Copy, group: number, at?: number): boolean {
	const entry = copy.groups.get(group);
	return !!entry?.closed && (at === undefined || entry.written === at);
}

/** One publisher identity: its routes, and what any of them ever carried. */
class Publisher {
	routes: (Copy | undefined)[] = Array.from({ length: SLOTS }, () => undefined);
	/** Most frames of each group any route carried. */
	written = new Map<number, number>();
	/** Groups some route finished. */
	complete = new Set<number>();
	/** Groups some route gave up. */
	givenUp = new Set<number>();
	/** Each group some route closed short, as `group:frames`. */
	short = new Set<string>();
	/** Some route declared the track's end. */
	ended = false;
	/** The newest group when idle cached groups last expired: any route may have let go of those. */
	expired?: number;

	live(): Copy[] {
		return this.routes.filter((copy) => copy !== undefined);
	}

	/** The route the front serves: the cheapest live one. */
	serving(): Copy | undefined {
		return this.live().at(-1);
	}

	newest(): number | undefined {
		return this.written.size === 0 ? undefined : Math.max(...this.written.keys());
	}
}

/** A group a reader was handed, and how far it read it. */
interface Reading {
	group: GroupConsumer;
	frames: number;
	/** `null` once it ended cleanly, the error once it failed. */
	end?: Error | null;
}

interface Reader {
	identity: number;
	spec: Spec;
	request: Requesting;
	sub: track.Subscriber;
	ordered?: track.Ordered;
	/** Set by a notification since the last poll. */
	flag: boolean;
	unwatch?: () => void;
	/** Left the case: whatever its groups do from here is not checked. */
	gone: boolean;
	/** The subscription's group range. */
	ranges: Range;
	/** The local bounds `withRange` last set, which narrow the subscription's range. */
	local: Range;
	/** The groups reads honor: the subscription's range within the local bounds. */
	cursor: Range;
	/** Every group handed out, in order. */
	handed: number[];
	reading: Map<number, Reading>;
	/**
	 * Groups handed out that a range edit since left outside the ranges: ranges holding one again
	 * may hand it out again, as a new subscription would.
	 */
	released: Set<number>;
	/** The earlier readings of groups handed out again, each still checked to its end. */
	superseded: Reading[];
	/** Groups reported dropped. */
	dropped: Set<number>;
	/** Only groups past this one are owed: older ones were cached history at join, or may have expired. */
	floor?: number;
	/** Its identity lost its last route while it read. */
	doomed: boolean;
	/**
	 * It once read a live join whose groups expire within a case, so any group it was handed may have
	 * ended short, and only the last is owed.
	 */
	expires: boolean;
	/** `null` once the track ended cleanly, the error once it failed. */
	end?: Error | null;
	/**
	 * The track ended cleanly with only groups past the reader's cap left: where Rust ends the
	 * reader, JS leaves the route but keeps it open with those claimable for the cap to rise.
	 */
	parked: boolean;
	/** What every live route carried in full when the track ended cleanly. */
	carried: Set<number>;
	/**
	 * Where an ordered read that ran out of its bounded range passed every key below for good: a
	 * range edit reads on only above it, so below it the read owes what it owed then.
	 */
	passed?: number;
	/**
	 * The group holding the range's start time when an arrival read first placed the range, as the
	 * routes wrote groups then: what it owes starts there. See {@link Model.place}.
	 */
	holding?: number;
}

/**
 * Unlike Rust, which ends a reader capped below a finished track's end, JS keeps the groups past
 * the cap claimable, so the reader stays open for the cap to rise.
 */
function capped(reader: Reader): boolean {
	return (reader.cursor?.[1] ?? GROUPS) < GROUPS;
}

/** Whether `group` lies below the end the reader's ordered read passed for good. */
function passedBelow(reader: Reader, group: number): boolean {
	return reader.passed !== undefined && group < reader.passed;
}

function intersect(a: Range, b: Range): Range {
	if (!a || !b) return a ?? b;
	return [Math.max(a[0], b[0]), Math.min(a[1], b[1])];
}

function within(range: Range, group: number): boolean {
	return range === undefined || (range[0] <= group && group < range[1]);
}

/**
 * The subscription's group range as a plain reader of the route places it: from the group holding
 * its start time. Mirrors the Rust model's `Reader::owes`.
 */
function owedRange(reader: Reader): Range {
	const range = reader.ranges;
	if (range === undefined || reader.holding === undefined) return range;
	return [Math.min(reader.holding, range[0]), range[1]];
}

function covers(reader: Reader, group: number): boolean {
	return within(intersect(owedRange(reader), reader.local), group);
}

/**
 * Whether the reader may be handed `group`: inside its local bounds and before its range's end.
 * The range starts at the group containing its start time among those the copy that resolved it
 * held, which may be a lower one, so a group below the start may be read too, though only one at
 * or past where the range resolved (`resolved`). Mirrors the Rust model's `Reader::admits`.
 */
function admits(reader: Reader, group: number, resolved: number | undefined): boolean {
	const range = reader.ranges;
	const ranges =
		range === undefined || (group < range[1] && (group >= range[0] || resolved === undefined || resolved <= group));
	return ranges && within(reader.local, group);
}

/** Every group handed out with its reading, the earlier readings of one handed out again included. */
function readings(reader: Reader): [number, Reading][] {
	return [
		...reader.reading,
		...reader.superseded.map((reading): [number, Reading] => [Number(reading.group.start), reading]),
	];
}

/** Everything observed, to tell whether a poll found anything new. */
function observed(reader: Reader): string {
	let read = 0;
	for (const [, reading] of readings(reader)) read += reading.frames + (reading.end !== undefined ? 1 : 0);
	return JSON.stringify([reader.handed.length, read, reader.end !== undefined, reader.dropped.size]);
}

function groups(range: Range): track.Groups {
	return range ? { start: { included: BigInt(range[0]) }, end: { excluded: BigInt(range[1]) } } : {};
}

function subscription(budget: Budget, range: Range): track.Subscription {
	if (range) return { ranges: [{ start: BigInt(range[0]), end: BigInt(range[1]) - 1n }] };
	if (budget === "hour") return { ranges: [{}] };
	return withMax({ delay: { max: SHORT } });
}

function max(values: Iterable<number>): number | undefined {
	let most: number | undefined;
	for (const value of values) most = Math.max(most ?? value, value);
	return most;
}

function fail(reader: number, what: string): Error {
	return new Error(`reader ${reader}: ${what}`);
}

class Model {
	clock: Manual;
	origin = new OriginProducer();
	consumer: OriginConsumer;
	identities = Array.from({ length: IDENTITIES.length }, () => new Publisher());
	readers: (Reader | undefined)[] = Array.from({ length: READERS }, () => undefined);
	/** The first check a frame read failed, which ends the case once it settles. */
	failure?: Error;
	/** Bumped by every frame read, so settling sees progress no reader flag shows. */
	progress = 0;

	/** See {@link Case.local}. */
	local: boolean;

	constructor(clock: Manual, local = false) {
		this.clock = clock;
		this.local = local;
		this.consumer = this.origin.consume();
	}

	async apply(op: Op): Promise<void> {
		switch (op.kind) {
			case "up":
				this.up(op.identity, op.slot);
				break;
			case "down":
				this.down(op.identity, op.slot);
				break;
			case "write": {
				const copy = this.identities[op.identity].routes[op.slot];
				if (!copy) return;
				let group = op.group;
				if (group === undefined) {
					for (let candidate = 0; candidate < GROUPS; candidate++) {
						if (!complete(copy, candidate) && !closed(copy, candidate) && !copy.givenUp.has(candidate)) {
							group = candidate;
							break;
						}
					}
				}
				if (group !== undefined) this.write(op.identity, op.slot, group, op.frames);
				break;
			}
			case "giveUp": {
				const identity = this.identities[op.identity];
				const copy = identity.routes[op.slot];
				if (!copy || complete(copy, op.group) || copy.givenUp.has(op.group)) return;
				copy.givenUp.add(op.group);
				const entry = copy.groups.get(op.group);
				if (entry?.writer) {
					hooks.abortGroup(entry.writer, giveUp());
					entry.writer = undefined;
				} else if (!entry) {
					hooks.dropTrackGroups(copy.track, BigInt(op.group), BigInt(op.group + 1), { reason: "drop" });
				}
				identity.givenUp.add(op.group);
				break;
			}
			case "close": {
				const identity = this.identities[op.identity];
				const copy = identity.routes[op.slot];
				if (!copy) return;
				let group = op.group;
				if (group === undefined) {
					for (const [candidate, entry] of [...copy.groups.entries()].sort(([a], [b]) => a - b)) {
						if (entry.writer) {
							group = candidate;
							break;
						}
					}
				}
				const entry = group === undefined ? undefined : copy.groups.get(group);
				if (group !== undefined && entry?.writer) {
					entry.writer.finish();
					entry.writer = undefined;
					entry.closed = true;
					identity.short.add(`${group}:${entry.written}`);
				}
				if (op.down) this.down(op.identity, op.slot);
				break;
			}
			case "end":
				this.end(op.identity, op.slot);
				break;
			case "advance":
				await this.clock.advance(Duration.millis(op.ms));
				break;
			case "expire":
				await this.clock.advance(Duration.millis(60_000));
				for (const identity of this.identities) identity.expired = identity.newest();
				for (const reader of this.readers) {
					if (reader) reader.floor = this.identities[reader.identity].newest();
				}
				break;
			case "join":
				await this.join(op.reader, op.spec);
				break;
			case "leave":
				this.leave(op.reader);
				break;
			case "ranges": {
				const reader = this.readers[op.reader];
				if (!reader) return;
				// A live join places behind the newest group, so it holds none written before.
				const newest = this.identities[reader.identity].newest();
				const holds = (group: number): boolean => {
					if (op.range) return op.range[0] <= group && group < op.range[1];
					return reader.spec.budget === "hour" || newest === undefined || group >= newest;
				};
				for (const group of reader.reading.keys()) if (!holds(group)) reader.released.add(group);
				reader.ranges = op.range;
				reader.holding = undefined;
				reader.expires ||= expires(reader.spec, op.range);
				reader.cursor = intersect(op.range, reader.local);
				reader.sub.update(subscription(reader.spec.budget, op.range));
				// A read that ended at its range's end reads on once the range widens.
				if (reader.end === null && !this.identities[reader.identity].ended) {
					reader.end = undefined;
					reader.carried = new Set([...reader.carried].filter((group) => passedBelow(reader, group)));
				}
				this.poll(op.reader);
				break;
			}
			case "bounds": {
				const reader = this.readers[op.reader];
				if (!reader) return;
				reader.local = op.range;
				reader.cursor = intersect(reader.ranges, op.range);
				(reader.ordered ?? reader.sub).withRange(groups(op.range));
				this.poll(op.reader);
				break;
			}
			case "read":
				this.poll(op.reader);
				break;
		}
	}

	up(identity: number, slot: number): void {
		const publisher = this.identities[identity];
		if (publisher.routes[slot]) return;
		const route = WireRoute.normalize({
			identity: IDENTITIES[identity],
			hops: [toHop(BigInt(10 * (identity + 1) + slot))],
			// The second identity's routes all undercut the first's.
			cost: BigInt((IDENTITIES.length - identity) * SLOTS - slot),
		});
		const serving = wireOf(this.origin).receive(PATH, route);
		const broadcast = new BroadcastProducer();
		const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		if (!this.local) {
			// Nothing drives a Rust route's pool, so its cache never expires: idle groups stay here too.
			hooks.poolTrack(producer, new cache.Pool());
			// The route's live feed, received from its publisher over a wire that reports no range's
			// start, so its readers place starts against what it holds: the Rust model's `received()`.
			hooks.receiveTrack(producer);
			hooks.dropAnchors(producer);
		}
		void (async () => {
			for await (const request of serving.requested()) {
				request.serve(Upstream.of(broadcast, (key, local) => this.fill(identity, slot, key, local)));
			}
		})();
		publisher.routes[slot] = { track: producer, serving, broadcast, groups: new Map(), givenUp: new Set() };
	}

	/** The route's session fails, failing its copy. */
	down(identity: number, slot: number): void {
		const publisher = this.identities[identity];
		const copy = publisher.routes[slot];
		if (!copy) return;
		publisher.routes[slot] = undefined;
		copy.serving.close();
		for (const { writer } of copy.groups.values()) if (writer) hooks.abortGroup(writer, routeFailure());
		hooks.abortTrack(copy.track, routeFailure());
		copy.broadcast.close();
		if (publisher.live().length === 0) {
			for (const reader of this.readers) {
				if (reader?.identity === identity) reader.doomed = true;
			}
		}
	}

	write(identity: number, slot: number, group: number, more: number): void {
		const publisher = this.identities[identity];
		const copy = publisher.routes[slot];
		if (!copy || copy.givenUp.has(group) || complete(copy, group) || closed(copy, group)) return;
		let entry = copy.groups.get(group);
		if (!entry) {
			entry = { written: 0 };
			copy.groups.set(group, entry);
		}
		if (entry.written === 0 && !entry.writer) {
			try {
				entry.writer = hooks.createEmpty(copy.track, BigInt(group));
			} catch {
				return;
			}
		}
		const writer = entry.writer;
		if (!writer) return;
		// The cache reclaimed it while idle: this route never carries the rest.
		if (writer.closed.peek() !== undefined) {
			entry.writer = undefined;
			return;
		}
		const until = Math.min(entry.written + more, frames(group));
		while (entry.written < until) {
			const timestamp = Timestamp.fromMillis(group);
			writer.writeFrame({ payload: enc.encode(payload(identity, group, entry.written)), timestamp });
			entry.written++;
		}
		if (entry.written === frames(group)) {
			writer.finish();
			entry.writer = undefined;
			publisher.complete.add(group);
		}
		publisher.written.set(group, Math.max(publisher.written.get(group) ?? 0, entry.written));
	}

	/**
	 * Answer a fetch the route's cache missed from upstream, where the identity's publisher
	 * holds every frame any of its routes wrote. Later writes to the route continue the group.
	 */
	async fill(
		identity: number,
		slot: number,
		key: number,
		local: () => Promise<GroupConsumer>,
	): Promise<GroupConsumer> {
		this.progress++;
		const publisher = this.identities[identity];
		const copy = publisher.routes[slot];
		if (!copy) throw routeFailure();
		if (copy.givenUp.has(key)) throw giveUp();
		if (copy.groups.has(key)) return local();
		const written = publisher.written.get(key) ?? 0;
		if (key >= GROUPS || written === 0) throw new NotFound(`group ${key}`);
		const writer = hooks.createEmpty(copy.track, BigInt(key));
		copy.groups.set(key, { written: 0, writer });
		const group = writer.consume();
		this.write(identity, slot, key, written);
		return group;
	}

	end(identity: number, slot: number): void {
		const publisher = this.identities[identity];
		const copy = publisher.routes[slot];
		if (!copy?.groups.has(GROUPS - 1)) return;
		copy.track.finish();
		publisher.ended = true;
	}

	async join(index: number, spec: Spec): Promise<void> {
		if (this.readers[index]) return;
		// The newest identity with a route wins the path.
		let expected: number | undefined;
		for (let identity = IDENTITIES.length - 1; identity >= 0; identity--) {
			if (this.identities[identity].live().length > 0) {
				expected = identity;
				break;
			}
		}
		if (expected === undefined) return;
		const request = this.consumer.request(PATH);
		// Answered by the routes' serving loops, without time passing.
		for (let turn = 0; !request.active.peek(); turn++) {
			const closed = request.closed.peek();
			if (closed !== undefined || turn === 64) {
				request.close();
				throw fail(index, `request failed: ${closed ?? "never resolved"}`);
			}
			await this.clock.advance(Duration.ZERO);
		}
		const broadcast = request.active.peek();
		const identity = broadcast?.identity === undefined ? -1 : IDENTITIES.indexOf(broadcast.identity);
		if (!broadcast || identity === -1) {
			request.close();
			throw fail(index, "resolved no known identity");
		}
		if (identity !== expected) {
			request.close();
			throw fail(index, `joined identity ${identity}, not the newest ${expected}`);
		}
		const sub = broadcast.track("video").subscribe(subscription(spec.budget, spec.range));
		this.readers[index] = {
			identity,
			spec,
			request,
			sub,
			ordered: spec.ordered ? sub.ordered() : undefined,
			flag: false,
			gone: false,
			ranges: spec.range,
			local: undefined,
			cursor: spec.range,
			handed: [],
			reading: new Map(),
			released: new Set(),
			superseded: [],
			dropped: new Set(),
			floor: this.identities[identity].newest(),
			doomed: false,
			expires: expires(spec, spec.range),
			end: undefined,
			parked: false,
			carried: new Set(),
		};
		this.poll(index);
	}

	leave(index: number): void {
		const reader = this.readers[index];
		if (!reader) return;
		this.readers[index] = undefined;
		reader.gone = true;
		reader.unwatch?.();
		for (const [, reading] of readings(reader)) reading.group.close();
		reader.sub.close();
		reader.request.close();
	}

	/**
	 * The read ended cleanly, with the track or, for a bounded range, once that range is read and a
	 * local cap holds nothing back: a group landing below the end afterwards is not owed, since a
	 * reader stops at it.
	 */
	#endClean(index: number, reader: Reader): void {
		const identity = this.identities[reader.identity];
		if (!identity.ended && reader.ranges === undefined) {
			throw fail(index, "the track ended cleanly though no route declared an end");
		}
		// Where the range placed decides what it owes, so record it before the snapshot.
		this.#place(reader);
		// An ordered read passes what its floor keeps out, as `owed` judges a read that ended.
		const covered = (group: number) =>
			identity.ended
				? covers(reader, group)
				: within(owedRange(reader), group) &&
					(!reader.spec.ordered || reader.local === undefined || group >= reader.local[0]);
		// Below an end an ordered read passed, it still owes what it owed when it passed it.
		reader.carried = new Set([...reader.carried].filter((group) => passedBelow(reader, group)));
		for (let group = 0; group < GROUPS; group++) {
			if (passedBelow(reader, group)) continue;
			if (covered(group) && identity.live().every((copy) => complete(copy, group))) reader.carried.add(group);
		}
	}

	/** Read everything `index` has ready, checking each step against the model. */
	poll(index: number): void {
		const reader = this.readers[index];
		if (!reader) return;
		const identity = this.identities[reader.identity];
		reader.flag = false;
		reader.unwatch?.();

		while (reader.end === undefined) {
			const recv = reader.spec.ordered ? hooks.tryNextGroup(reader.sub) : hooks.tryRecvGroup(reader.sub, false);
			if (recv.kind === "idle" || recv.kind === "boundary") {
				if (!reader.parked && capped(reader) && reader.sub.closed.peek() === null) {
					this.#endClean(index, reader);
					reader.parked = true;
				}
				break;
			}
			if (recv.kind === "group") {
				const group = recv.group;
				const key = Number(group.start);
				if (reader.reading.has(key) && !reader.released.delete(key)) {
					throw fail(index, `group ${key} handed out twice: ${reader.handed}`);
				}
				const last = reader.handed.at(-1);
				if (reader.spec.ordered && last !== undefined && last >= key) {
					throw fail(index, `group ${key} out of order after ${reader.handed}`);
				}
				// Only an arrival cursor says where its range resolved.
				const start = reader.spec.ordered ? undefined : hooks.servingResolved(reader.sub)[0]?.start;
				const resolved = start === undefined ? undefined : Number(start);
				if (!admits(reader, key, resolved)) {
					throw fail(
						index,
						`group ${key} outside ranges ${reader.ranges} (resolved from ${resolved}) and bounds ${reader.local}`,
					);
				}
				if (!identity.written.has(key)) {
					throw fail(index, `group ${key} handed out before any route had it`);
				}
				reader.handed.push(key);
				const reading: Reading = { group, frames: 0 };
				const earlier = reader.reading.get(key);
				if (earlier) reader.superseded.push(earlier);
				reader.reading.set(key, reading);
				void this.#read(index, reader, reading);
			} else if (recv.kind === "done") {
				if (!reader.parked) this.#endClean(index, reader);
				reader.end = null;
				// An ordered read passes every key below its bounded range's end, or its cap when lower.
				const end = reader.ranges && Math.min(reader.ranges[1], reader.local?.[1] ?? GROUPS);
				if (reader.spec.ordered && end !== undefined) reader.passed = Math.max(reader.passed ?? end, end);
			} else if (recv.kind === "error") {
				if (!reader.doomed) throw fail(index, `the track failed while its identity had a route: ${recv.error}`);
				reader.end = recv.error;
			} else {
				throw fail(index, `an arrival read without dispositions reported drop ${recv.start}..${recv.end}`);
			}
		}

		if (reader.spec.drops && !reader.spec.ordered) {
			for (let drop = hooks.tryDrop(reader.sub); drop; drop = hooks.tryDrop(reader.sub)) {
				for (let group = drop.start; group < drop.end; group++) {
					if (reader.reading.has(Number(group))) {
						throw fail(
							index,
							`dropped ${drop.start}..${drop.end} (${drop.reason}) after handing out ${group}`,
						);
					}
				}
				for (let group = Number(drop.start); group < Math.min(Number(drop.end), GROUPS); group++)
					reader.dropped.add(group);
			}
		}

		reader.unwatch = hooks.groupChanged(reader.sub, () => {
			reader.flag = true;
		});
	}

	/** Read a group handed out to its end, checking each frame against the model. */
	async #read(index: number, reader: Reader, reading: Reading): Promise<void> {
		const key = Number(reading.group.start);
		for (;;) {
			let frame: Frame | undefined;
			try {
				frame = await reading.group.readFrame();
			} catch (err) {
				if (reader.gone) return;
				reading.end = err instanceof Error ? err : new Error(String(err));
				this.progress++;
				return;
			}
			if (reader.gone) return;
			this.progress++;
			if (!frame) {
				// Short of whole only where a route closed it, and, unless the budget gave up or the
				// group may have expired, only while a route that closed it lives: one whose route
				// failed reads on from the route replacing it, unless that route gave the group up, so
				// nothing continues it.
				const identity = this.identities[reader.identity];
				const whole = reading.frames === frames(key) && identity.complete.has(key);
				if (!whole && !identity.short.has(`${key}:${reading.frames}`)) {
					this.failure ??= fail(index, `group ${key} ended cleanly after ${reading.frames} frames`);
				} else if (
					!whole &&
					!reader.expires &&
					!reader.doomed &&
					(identity.expired === undefined || key > identity.expired) &&
					!identity.live().some((copy) => closed(copy, key, reading.frames)) &&
					!identity.serving()?.givenUp.has(key)
				) {
					this.failure ??= fail(
						index,
						`group ${key} ended after ${reading.frames} frames where a failed route closed it`,
					);
				}
				reading.end = null;
				return;
			}
			const expected = payload(reader.identity, key, reading.frames);
			const read = dec.decode(frame.payload);
			if (read !== expected || reading.frames >= frames(key)) {
				this.failure ??= fail(index, `group ${key} frame ${reading.frames} read ${read}, expected ${expected}`);
				return;
			}
			reading.frames++;
		}
	}

	/** Let the routes run without time passing, polling each reader woken. */
	async settle(): Promise<void> {
		let quiet = 0;
		for (let round = 0; round < 10_000; round++) {
			const progress = this.progress;
			await this.clock.advance(Duration.ZERO);
			if (this.failure) throw this.failure;
			let woken = this.progress !== progress;
			for (let index = 0; index < READERS; index++) {
				if (this.readers[index]?.flag) {
					woken = true;
					this.poll(index);
				}
			}
			quiet = woken ? 0 : quiet + 1;
			if (quiet === 2) {
				this.place();
				return;
			}
		}
		throw new Error("readers never settled: something keeps waking them");
	}

	/**
	 * Record, for each arrival reader whose range just placed, the group holding its start time:
	 * the newest group at or before it the identity wrote, when every live route holds it and none
	 * between was written or given up anywhere, so whichever route places the range starts it
	 * there. Otherwise its start time stands, owing only from there. Mirrors the Rust `Model::place`.
	 */
	place(): void {
		for (const reader of this.readers) {
			if (reader) this.#place(reader);
		}
	}

	#place(reader: Reader): void {
		if (reader.spec.ordered || reader.ranges === undefined || reader.holding !== undefined) return;
		if (hooks.servingResolved(reader.sub)[0] === undefined) return;
		const publisher = this.identities[reader.identity];
		const start = reader.ranges[0];
		let holding = start;
		for (let group = start; group >= 0; group--) {
			if (!publisher.written.has(group) && !publisher.givenUp.has(group)) continue;
			const held = publisher.live().every((copy) => copy.groups.has(group) && !copy.givenUp.has(group));
			if (held) holding = group;
			break;
		}
		reader.holding = holding;
	}

	/**
	 * Every live route catches up on every group and, for `finish`, declares the end; then each
	 * reader must have read what it is owed.
	 */
	async conclude(finish: boolean): Promise<void> {
		const before = this.readers.map((reader) => reader && max(reader.handed));
		for (let identity = 0; identity < IDENTITIES.length; identity++) {
			for (let slot = 0; slot < SLOTS; slot++) {
				for (let group = 0; group < GROUPS; group++)
					this.write(identity, slot, group, Number.POSITIVE_INFINITY);
				if (finish) this.end(identity, slot);
			}
		}
		await this.settle();

		const seen = this.readers.map((reader) => reader && observed(reader));
		for (let index = 0; index < READERS; index++) {
			const reader = this.readers[index];
			if (!reader) continue;
			this.poll(index);
			// A frame read still waiting with a frame or its end ready was never woken.
			for (const [key, reading] of readings(reader)) {
				if (reading.end !== undefined) continue;
				const ready = reading.group.done ? "its end" : reading.group.tryReadFrame() ? "a frame" : undefined;
				if (ready) throw fail(index, `group ${key} has ${ready} ready that never woke its read`);
			}
			if (observed(reader) !== seen[index]) {
				throw fail(
					index,
					`a poll found progress that never woke it: ${seen[index]} -> ${observed(reader)}, handed ${reader.handed}, dropped ${[...reader.dropped]}, end ${reader.end}`,
				);
			}
			this.owed(index, reader, before[index], finish);
		}
	}

	owed(index: number, reader: Reader, before: number | undefined, finish: boolean): void {
		const identity = this.identities[reader.identity];
		const ended = reader.end === null || reader.parked;
		if (reader.doomed) {
			if (reader.end instanceof Error || ((ended || capped(reader)) && identity.ended)) return;
			if (reader.end === null && reader.ranges !== undefined) return;
			throw fail(index, `outlived its identity's routes: ${reader.end}`);
		}
		// What every live route carries in full.
		const carried = (group: number) => identity.live().every((copy) => complete(copy, group));
		// A read that ended its range owed every group in it, whatever its cap, but an ordered one
		// passes what its floor keeps out once it reads past it.
		const readRange = reader.end === null && !identity.ended;
		const owes = (group: number) =>
			readRange
				? within(owedRange(reader), group) &&
					(!reader.spec.ordered || reader.local === undefined || group >= reader.local[0])
				: covers(reader, group);
		let owed: number[] = [];
		for (let group = 0; group < GROUPS; group++) {
			if (reader.floor !== undefined && group <= reader.floor) continue;
			if (owes(group) && carried(group)) owed.push(group);
		}
		if (reader.spec.ordered && before !== undefined) owed = owed.filter((group) => group > before);
		if (ended) owed = owed.filter((group) => reader.carried.has(group));
		else owed = owed.filter((group) => !passedBelow(reader, group) || reader.carried.has(group));
		if (reader.expires) owed = owed.filter((group) => group === GROUPS - 1);
		const missing = owed.filter((group) => !reader.reading.has(group));
		let problems = "";
		if (missing.length > 0) problems += `missing groups ${missing}; `;
		if (!reader.expires) {
			for (const [key, reading] of readings(reader)) {
				if (reading.end === null || !carried(key) || identity.givenUp.has(key)) continue;
				// Like a group under the floor, one older than an expiry may be gone from its own copy
				// or from the route it would continue from.
				const gone = reading.end instanceof TooFarBehind || reading.end instanceof NotFound;
				if (gone && identity.expired !== undefined && key <= identity.expired) continue;
				problems += `group ${key} stopped at frame ${reading.frames} (${reading.end}); `;
			}
		}
		const live = finish && identity.live().length > 0;
		const end = reader.end;
		const ends =
			(end === undefined && (!live || capped(reader))) ||
			(end === null && live) ||
			(end === null && !live && (identity.ended || reader.ranges !== undefined));
		if (!ends) problems += `track end ${end}; `;
		if (problems === "") return;
		throw fail(
			index,
			`${problems}handed out ${reader.handed}, dropped ${[...reader.dropped]}, floor ${reader.floor}, spec ${JSON.stringify(reader.spec)}`,
		);
	}

	/** Let go of everything, so nothing outlives the case. */
	async close(): Promise<void> {
		for (let index = 0; index < READERS; index++) this.leave(index);
		for (const identity of this.identities) {
			for (const copy of identity.live()) {
				copy.serving.close();
				hooks.abortTrack(copy.track, routeFailure());
				copy.broadcast.close();
			}
		}
		this.origin.close();
		await this.clock.advance(Duration.ZERO);
	}
}

async function run(c: Case): Promise<void> {
	const clock = new Manual();
	const installed = clock.install();
	const model = new Model(clock, c.local);
	try {
		model.up(0, 0);
		for (const op of c.ops) {
			await model.apply(op);
			await model.settle();
		}
		await model.conclude(c.finish);
	} finally {
		await model.close();
		installed.close();
	}
}

function setting(name: string, fallback: number, min: number): number {
	const raw = process.env[name];
	if (raw !== undefined && !/^\d+$/.test(raw)) throw new Error(`${name} must be an integer`);
	const value = Number(raw ?? fallback);
	if (!Number.isInteger(value) || value < min || value > 0x7fffffff) {
		throw new Error(`${name} must be an integer between ${min} and 2147483647`);
	}
	return value;
}

test(
	"readers match the logical track",
	async () => {
		const seed = setting("MOQ_RESUME_SEED", 0x6d6f71, 0);
		const numRuns = setting("MOQ_RESUME_CASES", 64, 1);
		await fc.assert(fc.asyncProperty(cases, run), { seed, numRuns });
	},
	{ timeout: 3_600_000 },
);

/** An Up or Down that leaves the serving route still delivers a group only a standby route has. */
test("unchanged routes keep groups owed", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const model = new Model(clock);
	try {
		model.up(0, 0);
		const ops: Op[] = [
			{ kind: "join", reader: 0, spec: { ordered: false, budget: "hour", range: undefined, drops: false } },
			{ kind: "write", identity: 0, slot: 0, group: 8, frames: 1 },
			{ kind: "up", identity: 0, slot: 0 },
			{ kind: "down", identity: 0, slot: 1 },
		];
		for (const op of ops) {
			await model.apply(op);
			await model.settle();
		}
		const reader = model.readers[0];
		expect(reader?.handed).toContain(8);
	} finally {
		await model.close();
		installed.close();
	}
});

/** Failures the sweep found, as it shrank them. */
test("regressions", async () => {
	const spec = (ordered: boolean, budget: Budget, range: Range, drops: boolean): Spec => ({
		ordered,
		budget,
		range,
		drops,
	});
	const regressions: Case[] = [
		// A range moved under the serving copy's resume point starts at the group holding its start
		// time, which only a backfill from below that point places. Mirrors the Rust case.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", [8, 12], false) },
				{ kind: "write", identity: 0, slot: 0, group: 8, frames: 3 },
				{ kind: "write", identity: 0, slot: 0, group: 6, frames: 1 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 6, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 8, frames: 3 },
				{ kind: "down", identity: 0, slot: 0 },
				{ kind: "ranges", reader: 0, range: [7, 12] },
			],
			finish: false,
		},
		// A copy resumed at group 0 is asked from there, its ranges clamped where the reader's window
		// placed them, as any other resume point: the group holding a time start reads on through it.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [2, 3], false) },
				{ kind: "write", identity: 1, slot: 1, group: undefined, frames: 1 },
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "down", identity: 1, slot: 1 },
			],
			finish: false,
		},
		// A group the serving route closes short as it fails reads on from the route that
		// replaces it, which holds the rest. Mirrors the Rust case.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 7, frames: 1 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "close", identity: 0, slot: 1, group: 7, down: true },
			],
			finish: false,
		},
		// Found by the Rust run. An ordered reader whose range a finished track already passed ends.
		{ ops: [{ kind: "join", reader: 0, spec: spec(true, "hour", [0, 1], false) }], finish: true },
		// An ordered reader ends once the rest of its range was given up.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 2 },
				{ kind: "join", reader: 0, spec: spec(true, "hour", [0, 8], false) },
				{ kind: "giveUp", identity: 1, slot: 2, group: 7 },
			],
			finish: true,
		},
		// Groups in range under the resume point that the local floor keeps out stay owed, so the
		// read does not end once the copies read everything above them. Mirrors the Rust case.
		{
			ops: [
				{ kind: "join", reader: 1, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 0, group: 6, frames: 1 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "ranges", reader: 1, range: [0, 8] },
				{ kind: "bounds", reader: 1, range: [3, 8] },
			],
			finish: false,
		},
		// Local bounds below the subscription's range leave no drops to report.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", [11, 12], true) },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "bounds", reader: 0, range: [0, 1] },
			],
			finish: false,
		},
		// A drop held for a replaced copy is reported once that copy only backs a read.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "short", undefined, true) },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "write", identity: 0, slot: 2, group: 6, frames: 1 },
			],
			finish: false,
		},
		// A group whose route failed continues on the next route once it lands there.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "join", reader: 1, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 1, group: 1, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: 2, frames: 1 },
				{ kind: "down", identity: 0, slot: 1 },
			],
			finish: false,
		},
		// A group the replaced route failed is still continued once its cache let go of it.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "write", identity: 0, slot: 2, group: 4, frames: 1 },
				{ kind: "down", identity: 0, slot: 2 },
				{ kind: "expire" },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// A group a route gave up and the next route carries is handed out after its drop.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "up", identity: 1, slot: 2 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, true) },
				{ kind: "giveUp", identity: 1, slot: 2, group: 0 },
				{ kind: "down", identity: 1, slot: 2 },
			],
			finish: false,
		},
		// A group read on from the serving copy outlives the replaced copy it was handed out from.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 0, group: 8, frames: 1 },
				{ kind: "giveUp", identity: 0, slot: 0, group: 8 },
				{ kind: "write", identity: 0, slot: 1, group: 0, frames: 1 },
			],
			finish: false,
		},
		// A widened cursor owes a group below where a route change resumed, landing late.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", [1, 2], false) },
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "bounds", reader: 0, range: undefined },
				{ kind: "write", identity: 0, slot: 0, group: 1, frames: 1 },
				{ kind: "down", identity: 0, slot: 0 },
			],
			finish: false,
		},
		// A read right after a fully read range is replaced by none follows live, not the old range's end.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [0, 1], false) },
				{ kind: "write", identity: 1, slot: 1, group: undefined, frames: 1 },
				{ kind: "ranges", reader: 0, range: undefined },
			],
			finish: false,
		},
		// A read right after the ranges narrow hands out no buffered group they left out.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "join", reader: 1, spec: spec(false, "hour", [0, 1], false) },
				{ kind: "write", identity: 0, slot: 1, group: 1, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 0, frames: 1 },
				{ kind: "down", identity: 0, slot: 1 },
				{ kind: "ranges", reader: 1, range: [1, 2] },
			],
			finish: false,
		},
		// A read right after the ranges widen below a group the copy passed waits for it.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "join", reader: 0, spec: spec(true, "hour", undefined, false) },
				{ kind: "ranges", reader: 0, range: [1, 2] },
				{ kind: "write", identity: 1, slot: 0, group: 0, frames: 1 },
				{ kind: "ranges", reader: 0, range: [0, 1] },
			],
			finish: false,
		},
		// A switch's backfill of a group the finished route never had lets the track end.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "up", identity: 1, slot: 2 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 1, slot: 1, group: 11, frames: 1 },
				{ kind: "write", identity: 1, slot: 2, group: 1, frames: 1 },
				{ kind: "down", identity: 1, slot: 2 },
				{ kind: "end", identity: 1, slot: 1 },
			],
			finish: false,
		},
		// The serving route ends while a replaced copy holds the read open for a group under its
		// bound: groups in range still in flight on the ended route land, and are read. Mirrors
		// the Rust case.
		{
			ops: [
				{ kind: "join", reader: 1, spec: spec(false, "hour", undefined, false) },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [6, 8], false) },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 11, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 2, frames: 1 },
				{ kind: "end", identity: 0, slot: 1 },
			],
			finish: false,
		},
		// The same for a reader without a range, once the serving copy's first group bounds the
		// replaced one below the groups still in flight.
		{
			ops: [
				{ kind: "join", reader: 1, spec: spec(false, "hour", undefined, false) },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 2, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 11, frames: 1 },
				{ kind: "end", identity: 0, slot: 1 },
			],
			finish: false,
		},
		// A copy places a time start against the groups it holds, which may put it below where the
		// reader's window did: the window decides, so the read hands out no group under it.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", [1, 3], false) },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 0, group: 1, frames: 2 },
				{ kind: "write", identity: 0, slot: 0, group: 0, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// After a failover, ranges replaced resolve from the newest copy to answer them, not from a
		// replaced one whose cache lacks the group they start at.
		{
			ops: [
				{ kind: "join", reader: 2, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "write", identity: 0, slot: 2, group: 2, frames: 1 },
				{ kind: "ranges", reader: 2, range: [2, 3] },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// Ranges replaced once the only route went down resolve on the closed copy, which places them
		// against the groups it holds, so the read hands out no buffered group they leave out.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "write", identity: 1, slot: 1, group: 3, frames: 1 },
				{ kind: "join", reader: 1, spec: spec(false, "hour", [1, 3], false) },
				{ kind: "write", identity: 1, slot: 1, group: 2, frames: 1 },
				{ kind: "down", identity: 1, slot: 1 },
				{ kind: "ranges", reader: 1, range: [1, 2] },
			],
			finish: false,
		},
		// After a failover, a range moved back resolves from the first copy to answer it, even a
		// replaced one under a failover cap, so the groups below that cap stay owed. Mirrors the
		// Rust case.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "join", reader: 2, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 1, group: 7, frames: 2 },
				{ kind: "up", identity: 0, slot: 0 },
				{ kind: "down", identity: 0, slot: 1 },
				{ kind: "ranges", reader: 2, range: [1, 8] },
			],
			finish: false,
		},
		// A group the window dropped from a copy with no resume point is asked of its route again
		// once the ranges widen to name it.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [3, 4], false) },
				{ kind: "up", identity: 1, slot: 2 },
				{ kind: "write", identity: 1, slot: 0, group: 3, frames: 1 },
				{ kind: "write", identity: 1, slot: 2, group: undefined, frames: 1 },
				{ kind: "down", identity: 1, slot: 0 },
				{ kind: "ranges", reader: 0, range: undefined },
			],
			finish: false,
		},
		// Ranges widened below the serving copy's resume point ask its route for the groups they
		// newly cover, as a route change does.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "join", reader: 3, spec: spec(false, "hour", [1, 3], false) },
				{ kind: "write", identity: 0, slot: 1, group: 1, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: undefined, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: undefined, frames: 1 },
				{ kind: "down", identity: 0, slot: 1 },
				{ kind: "ranges", reader: 3, range: undefined },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// An ordered reader reads a cached group its local floor kept out once the floor is lowered:
		// the read stays open while the floor keeps it out.
		{
			ops: [
				{ kind: "join", reader: 3, spec: spec(true, "hour", [0, 1], false) },
				{ kind: "bounds", reader: 3, range: [1, 2] },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "bounds", reader: 3, range: undefined },
				{ kind: "read", reader: 0 },
			],
			finish: false,
		},
		// A bounded read ends by the window its copies placed, so a group under the resume point that
		// the local floor keeps out stays owed.
		{
			ops: [
				{ kind: "join", reader: 2, spec: spec(false, "hour", [1, 4], false) },
				{ kind: "write", identity: 0, slot: 0, group: 2, frames: 1 },
				{ kind: "bounds", reader: 2, range: [2, 4] },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "join", reader: 0, spec: spec(false, "short", undefined, false) },
			],
			finish: false,
		},
		// A route's give-up is no arrival, so the gap below it does not age from then: a group landing
		// there later still reaches the backfill asked for it.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "giveUp", identity: 1, slot: 1, group: 2 },
				{ kind: "expire" },
				{ kind: "up", identity: 1, slot: 2 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 1, slot: 1, group: undefined, frames: 1 },
				{ kind: "write", identity: 1, slot: 2, group: 2, frames: 1 },
				{ kind: "down", identity: 1, slot: 2 },
				{ kind: "leave", reader: 1 },
			],
			finish: false,
		},
		// What a local track's subscribers ask for is no feed floor, so a drop it forgets under that is
		// still accounted and the read ends with the track.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [9, 12], false) },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "giveUp", identity: 0, slot: 1, group: 1 },
				{ kind: "expire" },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: true,
			local: true,
		},
		// A local floor holds a read open only for a group the cache holds under it, so a range whose
		// groups never arrived ends.
		{
			ops: [
				{ kind: "join", reader: 1, spec: spec(false, "hour", [1, 2], false) },
				{ kind: "bounds", reader: 1, range: [6, 12] },
				{ kind: "write", identity: 0, slot: 0, group: 11, frames: 3 },
				{ kind: "end", identity: 0, slot: 0 },
				{ kind: "ranges", reader: 1, range: undefined },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// A forgotten drop reaching a local track's first arrival stays accounted once a lower group
		// lands, so no replaced copy is waited on for it.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", [10, 12], false) },
				{ kind: "giveUp", identity: 0, slot: 0, group: 1 },
				{ kind: "expire" },
				{ kind: "write", identity: 0, slot: 0, group: 2, frames: 1 },
				{ kind: "up", identity: 0, slot: 1 },
			],
			finish: true,
			local: true,
		},
		// A replaced copy is waited on only for groups the reader's window names.
		{
			ops: [
				{ kind: "join", reader: 2, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 0, group: 9, frames: 1 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "down", identity: 0, slot: 0 },
				{ kind: "ranges", reader: 2, range: [1, 2] },
				{ kind: "write", identity: 0, slot: 0, group: 0, frames: 1 },
			],
			finish: false,
		},
		// A read that ends with the track owed the groups its cursor named then, as the Rust model
		// judges it.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [1, 3], false) },
				{ kind: "write", identity: 1, slot: 0, group: undefined, frames: 1 },
				{ kind: "write", identity: 1, slot: 1, group: 1, frames: 1 },
				{ kind: "write", identity: 1, slot: 0, group: 11, frames: 1 },
				{ kind: "down", identity: 1, slot: 1 },
				{ kind: "end", identity: 1, slot: 0 },
				{ kind: "ranges", reader: 0, range: undefined },
				{ kind: "advance", ms: 1 },
			],
			finish: false,
		},
		// A time start under the serving copy's resume point is placed where it names, not at the floor
		// that raised it, so the read waits on a group the local floor keeps out. Mirrors the Rust case.
		{
			ops: [
				{ kind: "join", reader: 2, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 0, group: 8, frames: 3 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "down", identity: 0, slot: 0 },
				{ kind: "bounds", reader: 2, range: [8, 9] },
				{ kind: "ranges", reader: 2, range: [7, 9] },
				{ kind: "read", reader: 0 },
			],
			finish: false,
		},
		// Ranges widened under the resume point of a copy whose failover cap cut their end short start
		// where they name and keep their own end. Mirrors the Rust case.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "join", reader: 1, spec: spec(false, "hour", [3, 7], false) },
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "write", identity: 1, slot: 1, group: 3, frames: 1 },
				{ kind: "write", identity: 1, slot: 1, group: 5, frames: 3 },
				{ kind: "down", identity: 1, slot: 1 },
				{ kind: "ranges", reader: 1, range: [1, 7] },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
			],
			finish: false,
		},
		// A group the local floor keeps out of where an earlier copy placed a range, below where the
		// serving copy places it: the read runs without a stall, and stays open for that group, which
		// every live route held when the range placed, so the oracle owes it. Mirrors the Rust case.
		{
			ops: [
				{ kind: "join", reader: 2, spec: spec(false, "hour", [8, 9], false) },
				{ kind: "bounds", reader: 2, range: [1, 9] },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "up", identity: 0, slot: 1 },
			],
			finish: false,
		},
		// An ordered read of a received route waits for a key below a group landing past its range,
		// since the feed may still land it, then ends with the range. Mirrors the Rust case.
		{
			ops: [
				{ kind: "join", reader: 3, spec: spec(true, "hour", [0, 1], false) },
				{ kind: "write", identity: 0, slot: 0, group: 1, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "ranges", reader: 3, range: [0, 1] },
				{ kind: "advance", ms: 1 },
			],
			finish: false,
		},
		// The same across a route switch, with the range widened past the range's end.
		{
			ops: [
				{ kind: "join", reader: 2, spec: spec(true, "hour", [0, 1], false) },
				{ kind: "write", identity: 0, slot: 0, group: 1, frames: 1 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "close", identity: 0, slot: 0, group: undefined, down: true },
				{ kind: "ranges", reader: 2, range: undefined },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
			],
			finish: false,
		},
		// The same once the route it waits on fails, with the group below landing on the next route.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "join", reader: 3, spec: spec(true, "hour", [0, 1], false) },
				{ kind: "write", identity: 0, slot: 2, group: 1, frames: 1 },
				{ kind: "down", identity: 0, slot: 2 },
				{ kind: "ranges", reader: 3, range: undefined },
				{ kind: "write", identity: 0, slot: 0, group: 0, frames: 1 },
			],
			finish: false,
		},
		// A group read past where the serving copy then closes it short cannot end cleanly there: no
		// route said it ends at the frames read. Mirrors the Rust case.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 0, group: 5, frames: 2 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 5, frames: 1 },
				{ kind: "down", identity: 0, slot: 0 },
				{ kind: "close", identity: 0, slot: 1, group: undefined, down: false },
			],
			finish: false,
		},
		// The same once the read moved onto a failed copy that holds fewer frames than it read: that
		// copy cannot continue the group, so the group fails instead of ending at its close.
		{
			ops: [
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: 3, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 2 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "close", identity: 0, slot: 1, group: undefined, down: true },
				{ kind: "down", identity: 0, slot: 0 },
				{ kind: "ranges", reader: 0, range: undefined },
			],
			finish: false,
		},
		// A short close from a route that failed stands once the route replacing it gave the group up,
		// so nothing continues it. Mirrors the Rust case.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "giveUp", identity: 0, slot: 1, group: 5 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "write", identity: 0, slot: 2, group: 5, frames: 1 },
				{ kind: "close", identity: 0, slot: 2, group: undefined, down: true },
			],
			finish: false,
		},
		// A received route places a time start at the newest group it holds at or before it, so the
		// group holding it is handed out before a switch, not placed later at the time's own key.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "ranges", reader: 0, range: [1, 2] },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "down", identity: 0, slot: 2 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// The same with the switch's route closing the group as it fails.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [1, 2], false) },
				{ kind: "write", identity: 1, slot: 0, group: undefined, frames: 1 },
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "close", identity: 1, slot: 1, group: 0, down: true },
				{ kind: "up", identity: 0, slot: 0 },
			],
			finish: false,
		},
		// A route's give-up outlives an expiry, as a Rust route's does, so an ordered read joining
		// after it is not held on the group given up.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "short", [2, 3], false) },
				{ kind: "giveUp", identity: 0, slot: 0, group: 1 },
				{ kind: "expire" },
				{ kind: "join", reader: 1, spec: spec(true, "hour", undefined, false) },
				{ kind: "advance", ms: 1 },
			],
			finish: false,
		},
		// An ordered read waiting below a group its route then closes short and fails takes that
		// group from the failed copy, still buffered for it, and reads on from the next route.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "join", reader: 0, spec: spec(true, "hour", [0, 5], false) },
				{ kind: "write", identity: 1, slot: 1, group: 4, frames: 1 },
				{ kind: "close", identity: 1, slot: 1, group: undefined, down: true },
			],
			finish: false,
		},
		// Once the track ended, a group still read that its route closes short and then fails
		// continues from the copy the front serves next, as the Rust front's reader does.
		{
			ops: [
				{ kind: "write", identity: 0, slot: 0, group: 11, frames: 1 },
				{ kind: "end", identity: 0, slot: 0 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "close", identity: 0, slot: 0, group: undefined, down: true },
				{ kind: "up", identity: 0, slot: 0 },
			],
			finish: false,
		},
		// The same once a route that closed the group short ends the track and then fails.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 2 },
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "write", identity: 1, slot: 2, group: 11, frames: 1 },
				{ kind: "join", reader: 0, spec: spec(true, "hour", [5, 12], false) },
				{ kind: "close", identity: 1, slot: 2, group: undefined, down: false },
				{ kind: "end", identity: 1, slot: 2 },
				{ kind: "down", identity: 1, slot: 2 },
			],
			finish: false,
		},
		// A serving copy whose floor lies above every group the reader's range now names was asked for
		// nothing, so its own resolution is empty: the copy replacing it, from a lower boundary, is
		// asked from where the reader placed the range instead. Mirrors the Rust case.
		{
			ops: [
				{ kind: "join", reader: 3, spec: spec(false, "hour", [0, 1], false) },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 0, group: 1, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: 8, frames: 1 },
				{ kind: "write", identity: 0, slot: 1, group: undefined, frames: 1 },
				{ kind: "ranges", reader: 3, range: [0, 6] },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "write", identity: 0, slot: 1, group: 2, frames: 1 },
				{ kind: "write", identity: 0, slot: 2, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// The same once a failover moves the boundary below a time start the replaced copy placed at a
		// lower group. Mirrors the Rust case.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 2 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [6, 7], false) },
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "write", identity: 1, slot: 2, group: 7, frames: 1 },
				{ kind: "down", identity: 1, slot: 2 },
				{ kind: "up", identity: 1, slot: 2 },
				{ kind: "write", identity: 1, slot: 0, group: 1, frames: 1 },
				{ kind: "write", identity: 1, slot: 2, group: 1, frames: 1 },
			],
			finish: false,
		},
		// A backfill passed a group outside the reader's range, which a widening then owes: the serving
		// route is asked for it, since the backfill will not hand it out again. Mirrors the Rust case.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", [3, 4], false) },
				{ kind: "write", identity: 0, slot: 0, group: 1, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: 4, frames: 1 },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 1, group: undefined, frames: 1 },
				{ kind: "down", identity: 0, slot: 0 },
				{ kind: "ranges", reader: 0, range: undefined },
			],
			finish: false,
		},
		// A received route places a time start at the newest group it holds at or before it, so the
		// group holding it is handed out before a switch, not placed later at the time's own key.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "ranges", reader: 0, range: [1, 2] },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "down", identity: 0, slot: 2 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// The same with the switch's route closing the group as it fails.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", [1, 2], false) },
				{ kind: "write", identity: 1, slot: 0, group: undefined, frames: 1 },
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "close", identity: 1, slot: 1, group: 0, down: true },
				{ kind: "up", identity: 0, slot: 0 },
			],
			finish: false,
		},
		// A route's give-up outlives an expiry, as a Rust route's does, so an ordered read joining
		// after it is not held on the group given up.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "short", [2, 3], false) },
				{ kind: "giveUp", identity: 0, slot: 0, group: 1 },
				{ kind: "expire" },
				{ kind: "join", reader: 1, spec: spec(true, "hour", undefined, false) },
				{ kind: "advance", ms: 1 },
			],
			finish: false,
		},
		// An ordered read waiting below a group its route then closes short and fails takes that
		// group from the failed copy, still buffered for it, and reads on from the next route.
		{
			ops: [
				{ kind: "up", identity: 1, slot: 1 },
				{ kind: "up", identity: 1, slot: 0 },
				{ kind: "join", reader: 0, spec: spec(true, "hour", [0, 5], false) },
				{ kind: "write", identity: 1, slot: 1, group: 4, frames: 1 },
				{ kind: "close", identity: 1, slot: 1, group: undefined, down: true },
			],
			finish: false,
		},
		// A group taken from its copy only after that copy's route failed is continued by a fetch from
		// the serving route, which closes it short and fails too: it reads on from the next route
		// instead of ending at that close.
		{
			ops: [
				{ kind: "join", reader: 1, spec: spec(true, "hour", undefined, false) },
				{ kind: "ranges", reader: 1, range: [3, 8] },
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 0, group: 7, frames: 1 },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "down", identity: 0, slot: 0 },
				{ kind: "close", identity: 0, slot: 2, group: undefined, down: true },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
			],
			finish: false,
		},
		// A group a history read holds stays owed once its ranges move off it. Mirrors the Rust case.
		{
			ops: [
				{ kind: "write", identity: 0, slot: 0, group: 2, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "join", reader: 3, spec: spec(false, "hour", undefined, false) },
				{ kind: "ranges", reader: 3, range: [2, 3] },
				{ kind: "up", identity: 0, slot: 0 },
			],
			finish: false,
		},
		// A copy that declared the track's end closes the last group short and fails, so its clean
		// end hides the failure: the group waits for the copy the front is splicing in, and reads
		// on from it instead of ending at that close.
		{
			ops: [
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "write", identity: 0, slot: 0, group: 11, frames: 1 },
				{ kind: "end", identity: 0, slot: 2 },
				{ kind: "close", identity: 0, slot: 2, group: undefined, down: true },
			],
			finish: false,
		},
		// Ranges moved off groups 0 and 2 forget them, so ranges holding them again may hand group 2
		// out a second time: only a range holding a group throughout keeps it once. Mirrors the Rust
		// case.
		{
			ops: [
				{ kind: "write", identity: 0, slot: 0, group: 2, frames: 1 },
				{ kind: "join", reader: 1, spec: spec(false, "hour", undefined, false) },
				{ kind: "up", identity: 0, slot: 2 },
				{ kind: "up", identity: 0, slot: 0 },
				{ kind: "write", identity: 0, slot: 0, group: undefined, frames: 1 },
				{ kind: "write", identity: 0, slot: 2, group: 4, frames: 1 },
				{ kind: "ranges", reader: 1, range: [4, 5] },
				{ kind: "ranges", reader: 1, range: undefined },
			],
			finish: false,
		},
		// The serving copy finished the track at its last group while that group was open, then
		// closed it short and failed: the reader's group reads on from the route replacing it.
		// Mirrors the Rust case.
		{
			ops: [
				{ kind: "up", identity: 0, slot: 1 },
				{ kind: "write", identity: 0, slot: 1, group: 11, frames: 1 },
				{ kind: "end", identity: 0, slot: 1 },
				{ kind: "join", reader: 0, spec: spec(false, "hour", undefined, false) },
				{ kind: "close", identity: 0, slot: 1, group: undefined, down: true },
				{ kind: "write", identity: 0, slot: 0, group: 0, frames: 1 },
			],
			finish: false,
		},
	];
	const failures: string[] = [];
	for (const [i, c] of regressions.entries()) {
		try {
			await run(c);
		} catch (err) {
			failures.push(`case ${i}: ${err}`);
		}
	}
	if (failures.length > 0) throw new Error(failures.join("\n"));
});
