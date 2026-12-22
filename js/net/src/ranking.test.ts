import { expect, test } from "bun:test";
import * as fc from "fast-check";
import { type Cost, WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import { bestOfTier, coveringPrefixes, type Filed } from "./internal.ts";
import * as Path from "./path.ts";
import { type Filing, Front, Ranking } from "./ranking.ts";

const path = Path.from("a/b/c");
const prefixes = [...coveringPrefixes(path)];
const identities = [undefined, ...["x", "y"].map((name) => Identity.parse(name)), Identity.random()];

function claim(identity: Identity.Valid | undefined, arrival: number, cost = 0n): Filing {
	return { prefix: path, depth: 3, arrival, route: { ...WireRoute.default, claimed: true, identity, cost } };
}

test("one source can reprice, change identity and leave without a competing route", () => {
	const ranking = new Ranking<number>(path);
	const id = Identity.parse("a");
	expect(ranking.size).toBe(0);
	expect(ranking.best()).toBeUndefined();
	for (const filing of [claim(id, 1), claim(id, 1), claim(id, 1, 2n), claim(undefined, 2)]) {
		ranking.set(NaN, filing);
		ranking.delete(0);
		expect(ranking.size).toBe(1);
		expect(ranking.get(0)).toBeUndefined();
		expect(ranking.get(NaN)?.route).toBe(filing.route);
		expect(ranking.best()?.route).toBe(filing.route);
		expect([...ranking.of(filing.route.identity, path)].map((row) => row.route)).toEqual([filing.route]);
		expect([...ranking.copies(id)].map((row) => row.route)).toEqual(filing.route.identity ? [filing.route] : []);
	}
	ranking.delete(NaN);
	expect(ranking.size).toBe(0);
	expect(ranking.get(NaN)).toBeUndefined();
	expect(ranking.best()).toBeUndefined();
	expect([...ranking.of(undefined, path)]).toEqual([]);
});

test("a second claim competes with the latest price and withdrawal restores the survivor", () => {
	const a = Identity.parse("a");
	const b = Identity.parse("b");
	for (const cost of [0n, 1n, 2n]) {
		const ranking = new Ranking<bigint>(path);
		ranking.set(1n, claim(a, 1));
		ranking.set(1n, claim(a, 1, 1n));
		ranking.set(2n, claim(b, 2, cost));
		// A full tie at the filing goes to the newest.
		expect(ranking.best()?.key).toBe(cost <= 1n ? 2n : 1n);
		expect([...ranking.identities()]).toEqual([a, b]);
		ranking.delete(2n);
		expect(ranking.best()?.key).toBe(1n);
		ranking.set(2n, claim(a, 3));
		expect([...ranking.copies(a)].map((row) => row.key)).toEqual([2n, 1n]);
		ranking.delete(1n);
		expect(ranking.best()?.key).toBe(2n);
		ranking.delete(2n);
		expect([...ranking.values()]).toEqual([]);
		expect([...ranking.identities()]).toEqual([]);
	}
});

test("a second copy wins by epoch while the cheaper copy stays available", () => {
	const ranking = new Ranking<object>(path);
	const id = Identity.parse("a");
	const first = {};
	const next = {};
	const restarted = claim(id, 2, 1n);
	ranking.set(first, claim(id, 1));
	ranking.set(next, { ...restarted, route: { ...restarted.route, epoch: 1n } });
	expect(ranking.best()?.key).toBe(next);
	expect([...ranking.copies(id)].map((row) => row.arrival)).toEqual([2, 1]);
	ranking.delete(next);
	expect(ranking.best()?.key).toBe(first);
});

test("live filing and identity iterators see additions across withdrawals", () => {
	const ranking = new Ranking<number>(path);
	const id = Identity.parse("a");
	ranking.set(0, claim(undefined, 1));
	const values = ranking.values()[Symbol.iterator]();
	const names = ranking.identities()[Symbol.iterator]();
	expect(values.next().value.key).toBe(0);
	expect(names.next()).toEqual({ done: false, value: undefined });
	ranking.delete(-0);
	ranking.set(1, claim(id, 2));
	expect(values.next().value.key).toBe(1);
	expect(names.next().value).toBe(id);
});

// Mostly the common case, so full ties, and the tie-breaks behind them, come up often.
const rarely = (value: unknown) => fc.constantFrom(undefined, undefined, undefined, value);
const route = fc.record({
	identity: fc.constantFrom(...identities),
	epoch: fc.constantFrom(0n, 0n, 0n, 1n, 2n),
	hops: fc.constantFrom([], [], [1n], [0n]),
	cost: fc.constantFrom(0n, 0n, 1n).map((cost) => cost as Cost),
	draining: rarely(true),
	available: rarely(false),
	claimed: fc.boolean(),
	priority: rarely(1),
	above: fc.constantFrom(0n, 0n, 1n),
}) as fc.Arbitrary<WireRoute>;

type Op =
	| { kind: "add"; prefix: number; exact: boolean; route: WireRoute }
	| { kind: "reprice"; pick: number; route: WireRoute }
	| { kind: "restart"; pick: number }
	| { kind: "drain"; pick: number }
	| { kind: "end"; pick: number };

const op: fc.Arbitrary<Op> = fc.oneof(
	// Mostly above the path, where full ties fall to arrival either way round.
	fc.record({
		kind: fc.constant("add" as const),
		prefix: fc.constantFrom(0, 1, 2, 2, 3, 3, 3),
		exact: fc.boolean(),
		route,
	}),
	fc.record({ kind: fc.constant("reprice" as const), pick: fc.nat(), route }),
	fc.record({ kind: fc.constant("restart" as const), pick: fc.nat() }),
	fc.record({ kind: fc.constant("drain" as const), pick: fc.nat() }),
	fc.record({ kind: fc.constant("end" as const), pick: fc.nat() }),
);

// Today's full pick: every route held, newest first at each filing, through bestOfTier.
function oracle(held: Map<number, Filing>): number | undefined {
	const filed: Filed<number>[] = [];
	for (const prefix of prefixes) {
		const at = [...held]
			.filter(([, filing]) => filing.prefix === prefix)
			.sort(
				([, a], [, b]) =>
					(prefix === path ? Number(!!b.exact) - Number(!!a.exact) : 0) || b.arrival - a.arrival,
			);
		at.forEach(([key, filing], order) => {
			filed.push({ ...filing, order, candidate: key });
		});
	}
	return bestOfTier(path, filed, {
		serves: ({ candidate, prefix }) => !held.get(candidate)?.exact || prefix === path,
	})?.candidate;
}

test("picks what a full bestOfTier pick does, and keeps identities in filing order, through arrivals, re-prices, restarts, drains, and ends", async () => {
	await fc.assert(
		fc.property(fc.array(op, { minLength: 20, maxLength: 80 }), (ops) => {
			// Replay enumerates the live indexes after every edit. Leave the other ranking
			// unenumerated so its first competing key can arrive after any number of edits.
			const replay = new Ranking<number>(path);
			const ranking = new Ranking<number>(path);
			const filed = new Map(prefixes.map((at) => [at, new Ranking<number>(at)]));
			const front = new Front(path, filed);
			const held = new Map<number, Filing>();
			// The identities in the order a reader is replayed them: first filed, kept while held, and moved
			// last when the only route holding one arrives anew.
			const order: (Identity.Valid | undefined)[] = [];
			let next = 0;
			let arrival = 0;
			const file = (key: number, filing: Filing) => {
				held.set(key, filing);
				ranking.set(key, filing);
				replay.set(key, filing);
				filed.get(filing.prefix)?.set(key, filing);
				front.update(filing.route.identity);
			};
			// Without exact paths nothing is ever limited, so the exact-path fallbacks never run.
			const unlimited = () =>
				!ranking.limited && !front.limited && !front.hides && [...filed.values()].every((at) => !at.limited);
			for (const op of ops) {
				const keys = [...held.keys()];
				const key = keys[("pick" in op ? op.pick : 0) % Math.max(keys.length, 1)];
				const was = key === undefined ? undefined : held.get(key);
				switch (op.kind) {
					case "add": {
						const prefix = prefixes[op.prefix];
						if (!order.includes(op.route.identity)) order.push(op.route.identity);
						const exact = op.exact && ![...held.values()].some((row) => row.prefix === prefix && row.exact);
						file(next++, {
							prefix,
							depth: Path.parts(prefix).length,
							arrival: arrival++,
							exact,
							route: exact ? { ...op.route, hops: [], claimed: false, above: 0n } : op.route,
						});
						break;
					}
					case "reprice":
						if (was && key !== undefined)
							file(key, {
								...was,
								route: {
									...op.route,
									identity: was.route.identity,
									epoch: was.route.epoch,
									...(was.exact && { hops: [], claimed: false, above: 0n }),
								},
							});
						break;
					case "restart":
						if (was && key !== undefined) {
							// Arriving anew, its identity moves last unless another of its routes holds its place.
							const identity = was.route.identity;
							if (
								![...held].some(
									([other, filing]) => other !== key && filing.route.identity === identity,
								)
							) {
								order.splice(order.indexOf(identity), 1);
								order.push(identity);
							}
							file(key, {
								...was,
								arrival: arrival++,
								route: { ...was.route, epoch: (was.route.epoch ?? 0n) + 1n },
							});
						}
						break;
					case "drain":
						if (was && key !== undefined)
							file(key, { ...was, route: { ...was.route, draining: !was.route.draining } });
						break;
					case "end":
						if (key !== undefined) {
							held.delete(key);
							ranking.delete(key);
							replay.delete(key);
							const identity = was?.route.identity;
							if (was) filed.get(was.prefix)?.delete(key);
							front.update(identity);
							if (![...held.values()].some((filing) => filing.route.identity === identity))
								order.splice(order.indexOf(identity), 1);
						}
						break;
				}
				const winner = oracle(held);
				expect(ranking.best()?.key).toBe(winner);
				expect(front.best()?.key).toBe(winner);
				expect(ranking.size).toBe(held.size);
				expect(unlimited()).toBe(true);
				expect([...replay.identities()]).toEqual(order);
				expect([...replay.values()].map((row) => row.key)).toEqual([...held.keys()]);
				expect(ranking.best()).toEqual(replay.best());
				if (key !== undefined) expect(ranking.get(key)).toEqual(replay.get(key));
			}
		}),
		{ seed: 0x6d6f71, numRuns: 500 },
	);
});

test("a bounded front refills from every covering filing as winners leave", async () => {
	const filed = new Map(prefixes.map((at) => [at, new Ranking<number>(at)]));
	const held = new Map<number, Filing>();
	const front = new Front(path, filed);
	const check = () => {
		const expected = oracle(held);
		expect(front.best()?.key).toBe(expected);
		expect(front.size).toBeLessThanOrEqual(16);
		return expected;
	};
	check();
	for (let key = 0; key < 128; key++) {
		const prefix = prefixes[key % prefixes.length];
		const depth = Path.parts(prefix).length;
		const identity = Identity.parse(`pool-${key % 61}`);
		const filing = {
			prefix,
			depth,
			arrival: key,
			route: {
				...WireRoute.default,
				identity,
				above: BigInt(depth),
				epoch: BigInt(Math.floor(key / 61)),
				claimed: true,
				cost: BigInt(key % 7),
			},
		};
		held.set(key, filing);
		filed.get(prefix)?.set(key, filing);
		front.update(identity);
		check();
	}
	while (held.size) {
		const key = check();
		const winner = key === undefined ? undefined : held.get(key);
		if (key === undefined || !winner) throw new Error("missing winner");
		held.delete(key);
		filed.get(winner.prefix)?.delete(key);
		front.update(winner.route.identity);
	}
	check();
});

// Several copies of one identity, the first limited to exact paths: the ranking says so while that
// copy is first, and stops once it is not.
test("a ranking tells while an identity's first copy is limited to exact paths", async () => {
	const at = Path.from("room");
	const ranking = new Ranking<number>(at);
	const id = Identity.random();
	const only: NonNullable<Filing["only"]> = {
		admits: (path) => path === at,
		reaches: (prefix) => Path.hasPrefix(prefix, at),
		some: (prefix, test) => Path.hasPrefix(prefix, at) && test(at),
	};
	const filing = (arrival: number, cost: bigint, limited: boolean): Filing => ({
		prefix: at,
		depth: 1,
		arrival,
		route: WireRoute.normalize({ identity: id, cost: cost as Cost }),
		only: limited ? only : undefined,
	});
	ranking.set(0, filing(0, 5n, false));
	expect(ranking.limited).toBe(false);
	ranking.set(1, filing(1, 1n, true));
	expect(ranking.limited).toBe(true);
	ranking.set(1, filing(1, 9n, true));
	expect(ranking.limited).toBe(false);
	ranking.set(1, filing(1, 1n, true));
	ranking.delete(0);
	expect(ranking.limited).toBe(false);
});
