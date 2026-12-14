import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Once } from "@moq/signals";
import fc from "fast-check";
import * as announce from "../announced.ts";
import type { Goaway } from "../connection/goaway.ts";
import { BroadcastCache } from "../consume.ts";
import { Cost } from "../hop.ts";
import * as Identity from "../identity.ts";
import * as Path from "../path.ts";
import { Slots } from "../util/limits.ts";
import { type Claim, ownClaim } from "./announce.ts";
import { type Request, Routed } from "./routed.ts";
import { Version } from "./version.ts";

const paths = ["a", "a/b", "a/b/c", "a/d"].map((path) => Path.from(path));
const prefixes = ["", "a", "a/b"].map((prefix) => Path.from(prefix));
const names = ["p", "q", "r"].map((name) => Identity.parse(name));
const requests: Request[] = prefixes.flatMap((prefix) =>
	[false, true].map((claims) => ({ prefix, hidden: false, covering: false, claims })),
);

// Mostly the common case, so full ties, and the tie-breaks behind them, come up often.
const claim: fc.Arbitrary<Claim> = fc
	.record({
		epoch: fc.constantFrom(0n, 0n, 1n),
		cost: fc.constantFrom(0n, 0n, 1n),
		above: fc.constantFrom(0n, 0n, 1n),
		unavailable: fc.constantFrom(false, false, false, true),
		draining: fc.constantFrom(false, false, false, true),
		priority: fc.constantFrom(127, 127, 1),
	})
	.map((fields) => ({ ...ownClaim(0n), ...fields, cost: fields.cost as Cost }));

type Op =
	| { kind: "start"; path: number; identity: number; claim: Claim }
	| { kind: "change"; pick: number; claim: Claim }
	| { kind: "end"; pick: number; lost: boolean }
	| { kind: "goaway" };

const op: fc.Arbitrary<Op> = fc.oneof(
	{
		arbitrary: fc.record({ kind: fc.constant("start" as const), path: fc.nat(3), identity: fc.nat(2), claim }),
		weight: 3,
	},
	{ arbitrary: fc.record({ kind: fc.constant("change" as const), pick: fc.nat(), claim }), weight: 3 },
	{ arbitrary: fc.record({ kind: fc.constant("end" as const), pick: fc.nat(), lost: fc.boolean() }), weight: 2 },
	{ arbitrary: fc.record({ kind: fc.constant("goaway" as const) }), weight: 1 },
);

// A reader's view: what it holds of each path, by identity with `claims`, folded from its events.
function attach(routed: Routed, request: Request) {
	const producer = new announce.Producer();
	const view = new Map<string, announce.RouteEvent["route"]>();
	const append = producer.append.bind(producer);
	producer.append = (event) => {
		const key = request.claims ? `${event.prefix} ${event.route.identity}` : event.prefix;
		const held = view.has(key);
		if (event.kind === "end" || event.kind === "offline") {
			expect(held).toBe(true);
			view.delete(key);
		} else {
			expect(held).toBe(event.kind !== "start");
			view.set(key, event.route);
		}
		append(event);
	};
	routed.attach(producer, request);
	return { producer, view };
}

test("readers told claim by claim hold what a reader attached afterwards is told", async () => {
	await fc.assert(
		fc.asyncProperty(fc.array(op, { minLength: 10, maxLength: 60 }), async (ops) => {
			const goaway = new Once<Goaway>();
			const routed = new Routed({
				quic: { close: () => {} } as unknown as WebTransport,
				version: Version.DRAFT_07,
				consumes: new BroadcastCache(),
				slots: new Slots(1000, { reason: "announces" }),
				bytes: new Slots(1_000_000, { reason: "bytes" }),
				drained: (route) => (goaway.peek() ? { ...route, draining: true } : route),
				cost: async () => Cost.zero + 1n,
				priority: 127,
				goaway,
				send: async () => {},
			});
			const early = requests.map((request) => attach(routed, request));
			// The claims live, by Announce ID: its path and identity.
			const live = new Map<bigint, { path: Path.Valid; identity: Identity.Valid }>();
			let next = 0n;
			for (const op of ops) {
				const ids = [...live.keys()];
				const id = "pick" in op ? ids[op.pick % Math.max(ids.length, 1)] : undefined;
				switch (op.kind) {
					case "start": {
						const path = paths[op.path];
						const identity = names[op.identity];
						// A second claim of one identity at one path is the peer's protocol violation.
						if ([...live.values()].some((claim) => claim.path === path && claim.identity === identity))
							break;
						await routed.receive({ status: "start", suffix: path, identity, claim: op.claim });
						live.set(next++, { path, identity });
						break;
					}
					case "change":
						if (id !== undefined) await routed.receive({ status: "change", id, claim: op.claim });
						break;
					case "end":
						if (id !== undefined) {
							await routed.receive({ status: "endedId", id, lost: op.lost });
							live.delete(id);
						}
						break;
					case "goaway":
						if (goaway.peek() === undefined) goaway.set({} as Goaway);
						await yieldNow();
						break;
				}
			}
			// Let the early readers go, so each scope's ranking is rebuilt from the claims alone.
			for (const { producer } of early) producer.close();
			await yieldNow();
			const late = requests.map((request) => attach(routed, request));
			for (const [i, { view }] of early.entries()) expect(view).toEqual(late[i].view);
			routed.close();
		}),
		{ numRuns: 300 },
	);
});
