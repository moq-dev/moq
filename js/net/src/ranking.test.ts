import { expect, test } from "bun:test";
import fc from "fast-check";
import type { Cost, WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import { bestOfTier, coveringPrefixes, type Filed } from "./internal.ts";
import * as Path from "./path.ts";
import { type Filing, Ranking } from "./ranking.ts";

const path = Path.from("a/b/c");
const prefixes = [...coveringPrefixes(path)];
const identities = [undefined, ...["x", "y"].map((name) => Identity.parse(name)), Identity.random()];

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
	| { kind: "add"; prefix: number; route: WireRoute }
	| { kind: "reprice"; pick: number; route: WireRoute }
	| { kind: "restart"; pick: number }
	| { kind: "drain"; pick: number }
	| { kind: "end"; pick: number };

const op: fc.Arbitrary<Op> = fc.oneof(
	// Mostly above the path, where full ties fall to arrival either way round.
	fc.record({ kind: fc.constant("add" as const), prefix: fc.constantFrom(0, 1, 2, 2, 3, 3, 3), route }),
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
			.sort(([, a], [, b]) => b.arrival - a.arrival);
		at.forEach(([key, filing], order) => {
			filed.push({ ...filing, order, candidate: key });
		});
	}
	return bestOfTier(path, filed)?.candidate;
}

test("picks what a full bestOfTier pick does, and keeps identities in filing order, through arrivals, re-prices, restarts, drains, and ends", () => {
	fc.assert(
		fc.property(fc.array(op, { minLength: 20, maxLength: 80 }), (ops) => {
			const ranking = new Ranking<number>(path);
			const held = new Map<number, Filing>();
			// The identities in the order a reader is replayed them: first filed, kept while held, and moved
			// last when the only route holding one arrives anew.
			const order: (Identity.Valid | undefined)[] = [];
			let next = 0;
			let arrival = 0;
			const file = (key: number, filing: Filing) => {
				held.set(key, filing);
				ranking.set(key, filing);
			};
			for (const op of ops) {
				const keys = [...held.keys()];
				const key = keys[("pick" in op ? op.pick : 0) % Math.max(keys.length, 1)];
				const was = key === undefined ? undefined : held.get(key);
				switch (op.kind) {
					case "add": {
						const prefix = prefixes[op.prefix];
						if (!order.includes(op.route.identity)) order.push(op.route.identity);
						file(next++, { prefix, depth: Path.parts(prefix).length, arrival: arrival++, route: op.route });
						break;
					}
					case "reprice":
						if (was && key !== undefined)
							file(key, {
								...was,
								route: { ...op.route, identity: was.route.identity, epoch: was.route.epoch },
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
							const identity = was?.route.identity;
							if (![...held.values()].some((filing) => filing.route.identity === identity))
								order.splice(order.indexOf(identity), 1);
						}
						break;
				}
				expect(ranking.best()?.key).toBe(oracle(held));
				expect(ranking.size).toBe(held.size);
				expect([...ranking.identities()]).toEqual(order);
			}
		}),
		{ numRuns: 500 },
	);
});
