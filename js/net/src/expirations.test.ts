import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import type { Dispose } from "@moq/signals";
import * as fc from "fast-check";
import { DEFAULT_EXPIRY } from "./cache.ts";
import { useManualClock } from "./clock.test-util.ts";
import type { Producer as GroupProducer } from "./group.ts";
import { type Expiry, hooks } from "./internal.ts";
import { withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import { type InfoInit, type Subscriber, Producer as TrackProducer } from "./track.ts";

const manual = useManualClock();
const payload = new Uint8Array(1);

// Groups start `STEP` milliseconds apart, so frames and ends fall between them.
const STEP = 10;
const SLOTS = 10;

const slot = fc.integer({ min: 0, max: SLOTS - 1 });
const offset = fc.integer({ min: 0, max: STEP - 1 });
const max = fc.constantFrom(0, 5, 15, 40, 100, null);
const op = fc.oneof(
	{ weight: 24, arbitrary: fc.record({ kind: fc.constant("land" as const), slot, framed: fc.boolean() }) },
	{ weight: 12, arbitrary: fc.record({ kind: fc.constant("write" as const), slot, offset }) },
	{ weight: 12, arbitrary: fc.record({ kind: fc.constant("end" as const), slot, offset: fc.option(offset) }) },
	{ weight: 3, arbitrary: fc.record({ kind: fc.constantFrom("abort" as const, "skip" as const), slot }) },
	{ weight: 24, arbitrary: fc.record({ kind: fc.constant("park" as const), slot, fetched: fc.boolean() }) },
	{ weight: 4, arbitrary: fc.record({ kind: fc.constant("unpark" as const), slot }) },
	{ weight: 3, arbitrary: fc.record({ kind: fc.constant("take" as const) }) },
	{ weight: 8, arbitrary: fc.record({ kind: fc.constant("advance" as const), by: fc.integer({ min: 1, max: 15 }) }) },
	{ weight: 1, arbitrary: fc.constant({ kind: "advance" as const, by: DEFAULT_EXPIRY.asMillis() + 1 }) },
	{ weight: 2, arbitrary: fc.record({ kind: fc.constant("update" as const), max, from: slot, to: fc.option(slot) }) },
	{ weight: 2, arbitrary: fc.record({ kind: fc.constant("cap" as const), slot }) },
	{ weight: 1, arbitrary: fc.record({ kind: fc.constant("close" as const) }) },
);
// Changes made in one turn, which a wait may hear of in any order.
const turn = fc.array(op, { minLength: 1, maxLength: 3 });
type Generated<A> = A extends fc.Arbitrary<infer T> ? T : never;
type Op = Generated<typeof op>;
type Budget = Generated<typeof max>;

// Parks waits on groups of one subscriber going stale, telling when each was given up.
class Waits {
	readonly given = new Set<string>();
	#subscriber: Subscriber;
	#wait: (expiry: Expiry, done: () => void) => Dispose;
	#parked = new Map<string, Dispose>();
	// Kept across waits, as a group keeps its own across reads.
	#expiries = new Map<string, Expiry>();

	constructor(subscriber: Subscriber, wait: (expiry: Expiry, done: () => void) => Dispose) {
		this.#subscriber = subscriber;
		this.#wait = wait;
	}

	park(key: bigint, fetched: boolean): void {
		const name = `${key}${fetched ? " fetched" : ""}`;
		if (this.#parked.has(name)) return;
		this.given.delete(name);
		const expiry = this.#expiries.get(name) ?? hooks.staleAt(this.#subscriber, key, fetched);
		this.#expiries.set(name, expiry);
		// As every reader does, judge before waiting.
		if (expiry.expired()) {
			this.given.add(name);
			return;
		}
		const dispose = this.#wait(expiry, () => {
			if (!expiry.expired()) return;
			this.given.add(name);
			this.#parked.delete(name);
			dispose();
		});
		this.#parked.set(name, dispose);
	}

	unpark(key: bigint): void {
		for (const name of [`${key}`, `${key} fetched`]) {
			this.#parked.get(name)?.();
			this.#parked.delete(name);
		}
	}

	close(): void {
		for (const dispose of this.#parked.values()) dispose();
	}
}

// A shared wait remembers what each fresh verdict rests on, so it must hear of whatever could
// shorten one. Compare it with judging every group from scratch on every change.
async function agrees(info: InfoInit, budget: number | null, turns: Op[][]): Promise<string[]> {
	const clock = manual();
	const producer = new TrackProducer("test", info);
	const groups = new Map<number, { group: GroupProducer; at: number }>();
	const timed = info.timescale !== null;
	const frame = (key: number, at: number) => ({
		payload,
		timestamp: timed ? Timestamp.fromMillis(at) : Timestamp.unscaled(key),
	});
	const subscription = () => withMax({ delay: { max: budget === null ? null : Duration.millis(budget) } });
	// Apart, since a verdict arms the wakeup every wait of its subscriber shares.
	const subscribers = [producer.subscribe(subscription()), producer.subscribe(subscription())];
	const shared = new Waits(subscribers[0], (expiry, done) => {
		if (!expiry.stale) throw new Error("a subscriber's expiry has no shared wait");
		return expiry.stale.subscribe(done);
	});
	const scratch = new Waits(subscribers[1], (expiry, done) => {
		const disposes = expiry.changed.map((changed) => changed.subscribe(done));
		return () => {
			for (const dispose of disposes) dispose();
		};
	});
	const apply = (step: Op): void => {
		switch (step.kind) {
			case "land": {
				if (groups.has(step.slot)) return;
				const at = step.slot * STEP;
				const group = hooks.createEmpty(producer, BigInt(at));
				groups.set(step.slot, { group, at });
				if (step.framed) group.writeFrame(frame(at, at));
				return;
			}
			case "write": {
				const held = groups.get(step.slot);
				if (held?.group.closed.peek() !== undefined || !held) return;
				held.at = Math.max(held.at, step.slot * STEP + step.offset);
				// The first frame starts the group at its key.
				if (hooks.groupLatest(held.group.consume()) === undefined) held.at = step.slot * STEP;
				held.group.writeFrame(frame(step.slot * STEP, held.at));
				return;
			}
			case "end": {
				const held = groups.get(step.slot);
				if (held?.group.closed.peek() !== undefined || !held) return;
				if (step.offset === null || !timed) held.group.finish();
				else held.group.finishAt(BigInt(Math.max(held.at, step.slot * STEP + step.offset)));
				return;
			}
			case "abort":
				groups.get(step.slot)?.group.abort();
				return;
			case "skip":
				groups.get(step.slot)?.group.skip();
				return;
			case "park":
				for (const waits of [shared, scratch]) waits.park(BigInt(step.slot * STEP), step.fetched);
				return;
			case "unpark":
				for (const waits of [shared, scratch]) waits.unpark(BigInt(step.slot * STEP));
				return;
			case "take":
				for (const subscriber of subscribers) subscriber.tryRecvGroup();
				return;
			case "update": {
				const start = BigInt(step.from * STEP);
				const end = step.to === null ? undefined : BigInt(Math.max(step.from, step.to) * STEP);
				const delay = { max: step.max === null ? null : Duration.millis(step.max) };
				for (const subscriber of subscribers)
					subscriber.update(withMax({ delay, ranges: [{ start, end }, {}] }));
				return;
			}
			case "cap":
				for (const subscriber of subscribers)
					subscriber.withRange({ end: { excluded: BigInt(step.slot * STEP) } });
				return;
			case "close":
				for (const subscriber of subscribers) subscriber.close();
				return;
		}
	};
	try {
		for (const steps of turns) {
			for (const step of steps) {
				if (step.kind === "advance") await clock.advance(Duration.millis(step.by));
				else apply(step);
			}
			await yieldNow();
			expect([...shared.given].sort()).toEqual([...scratch.given].sort());
		}
		return [...shared.given].sort();
	} finally {
		shared.close();
		scratch.close();
		for (const subscriber of subscribers) subscriber.close();
		producer.close();
	}
}

const info = fc.record({
	timescale: fc.constantFrom(Timescale.MILLI, Timescale.MILLI, Timescale.MILLI, null),
	maxAge: fc.constantFrom(null, Duration.millis(20), Duration.millis(60)),
});
type Info = Generated<typeof info>;

const land = (slot: number, framed = true): Op => ({ kind: "land", slot, framed });
const end = (slot: number, offset: number | null): Op => ({ kind: "end", slot, offset });
const park = (slot: number, fetched = false): Op => ({ kind: "park", slot, fetched });
const advance = (by: number): Op => ({ kind: "advance", by });
const update = (max: Budget, from: number, to: number | null): Op => ({ kind: "update", max, from, to });
const cap = (slot: number): Op => ({ kind: "cap", slot });
const expire = advance(DEFAULT_EXPIRY.asMillis() + 1);

const milli = (maxAge: number | null): Info => ({
	timescale: Timescale.MILLI,
	maxAge: maxAge === null ? null : Duration.millis(maxAge),
});
const unscaled: Info = { timescale: null, maxAge: null };

// Transitions random turns reach rarely, or only in a long run.
const examples: [Info, Budget, Op[][]][] = [
	// A feed played from end to end: every group is waited on, ended, and taken as the next ones land.
	[
		milli(60),
		15,
		[
			...Array.from({ length: SLOTS }, (_, slot): Op[][] => [
				[land(slot), park(slot), park(slot, true)],
				[advance(4), { kind: "write", slot, offset: 4 }],
				[{ kind: "take" }],
				[advance(6), end(slot, STEP - 1)],
			]).flat(),
			[expire],
			[{ kind: "close" }],
		],
	],
	// A wait parked again after a spell with nothing waiting, which missed what landed meanwhile.
	[
		milli(20),
		15,
		[
			[land(3), park(3, true)],
			[{ kind: "unpark", slot: 3 }, land(8, false)],
			[advance(12)],
			[park(3, true)],
			[advance(8)],
		],
	],
	// A deadline nearer than the one already armed.
	[milli(20), 15, [[park(7), land(8, false)], [park(3, true), park(8), advance(8), land(9, false)], [advance(13)]]],
	// Fetched and unfetched waits on one group, past the cache's own expiry.
	[unscaled, 40, [[park(6, true), park(2), park(2, true), land(4)], [expire]]],
	// A failed or skipped successor hands the wall clock back to one that arrived long before it.
	[unscaled, 100, [[land(7, false)], [expire], [land(3), park(2)], [{ kind: "abort", slot: 3 }]]],
	[milli(null), 15, [[land(6)], [advance(15)], [land(5), park(4)], [{ kind: "skip", slot: 5 }]]],
	// A cap lifted past a successor that arrived a full budget ago.
	[milli(null), 5, [[park(3), land(6), cap(1)], [advance(10)], [cap(7)]]],
	// Past its cap, only the max age judges a group: by media time, then by the wall clock.
	[milli(60), null, [[park(0), land(1), cap(6)], [land(9)]]],
	[milli(20), null, [[park(5), land(8, false)], [advance(5)], [cap(4)], [advance(15)]]],
	// The budget narrowed under a wait an earlier look found fresh, then widened under another. It judges
	// only what the updated range leaves out, which asks for history.
	[
		milli(null),
		null,
		[
			[land(5, false), park(0)],
			[land(6, false)],
			[advance(10)],
			[update(5, 8, 8)],
			[update(40, 8, 8), park(0)],
			[advance(15)],
			[advance(15)],
		],
	],
	// The live edge moving a full budget past a group, by its newest group's first frame alone.
	[milli(null), 40, [[park(0), land(1)], [land(8, false)], [{ kind: "write", slot: 8, offset: 0 }]]],
	// An end that bounds how far its own group could still reach.
	[
		milli(null),
		40,
		[
			[park(3), land(3), land(8)],
			[end(3, 7), land(2, false)],
		],
	],
	// A stamp between an empty successor and the newest group.
	[milli(null), 15, [[park(2), land(6), land(3, false)], [land(4)]]],
	// A wait still pending when its subscriber closes.
	[milli(null), 15, [[park(0), land(5, false)], [advance(10)], [{ kind: "close" }], [advance(5)]]],
];

test("a shared wait gives a group up exactly when judging it on every change does", async () => {
	await fc.assert(
		fc.asyncProperty(info, max, fc.array(turn, { minLength: 12, maxLength: 32 }), async (info, budget, turns) => {
			await agrees(info, budget, turns);
		}),
		{
			seed: 0x6578_7069,
			// The examples count as runs, and go first.
			numRuns: examples.length + 200,
			examples,
		},
	);
});

// The failure of a late successor hands the wall clock on to a group that arrived before it, whose
// deadline already passed, in the same turn another arrival has the wait look.
const failing: Op = { kind: "abort", slot: 2 };
const landing: Op = { kind: "land", slot: 8, framed: false };
const views: [string, InfoInit["maxAge"], number | null, Op[]][] = [
	["its budget", null, 15, []],
	["the max age past its cap", Duration.millis(15), null, [{ kind: "cap", slot: 1 }]],
];
for (const [view, maxAge, budget, capped] of views) {
	test.each([
		["before", [failing, landing]],
		["after", [landing, failing]],
	] as const)(`a wait within ${view} hears a successor fail %s another group lands`, async (_, turn) => {
		const given = await agrees({ timescale: Timescale.MILLI, maxAge }, budget, [
			[...capped, { kind: "land", slot: 0, framed: false }],
			[
				{ kind: "land", slot: 5, framed: false },
				{ kind: "park", slot: 0, fetched: false },
			],
			[{ kind: "advance", by: 10 }],
			[{ kind: "land", slot: 2, framed: false }],
			[{ kind: "advance", by: 10 }],
			[...turn],
		]);
		expect(given).toEqual(["0"]);
	});
}
