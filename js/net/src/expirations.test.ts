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
type Op = typeof op extends fc.Arbitrary<infer T> ? T : never;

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

test("a shared wait gives a group up exactly when judging it on every change does", async () => {
	await fc.assert(
		fc.asyncProperty(info, max, fc.array(turn, { minLength: 20, maxLength: 50 }), async (info, budget, turns) => {
			await agrees(info, budget, turns);
		}),
		{
			seed: 0x6578_7069,
			numRuns: 400,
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
