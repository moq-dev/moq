import { expect, spyOn, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Once, Signal } from "@moq/signals";
import * as fc from "fast-check";
import * as announce from "../announced.ts";
import type { Goaway } from "../connection/goaway.ts";
import { draining, type Liveness } from "../connection/liveness.ts";
import { BroadcastCache } from "../consume.ts";
import { ProtocolViolation } from "../error.ts";
import { Cost } from "../hop.ts";
import * as Identity from "../identity.ts";
import { coveringPrefixes } from "../internal.ts";
import * as Path from "../path.ts";
import { fakeTransport } from "../transport.test-util.ts";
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
	| { kind: "goaway" }
	| { kind: "liveness"; stale: boolean };

const op: fc.Arbitrary<Op> = fc.oneof(
	{
		arbitrary: fc.record({ kind: fc.constant("start" as const), path: fc.nat(3), identity: fc.nat(2), claim }),
		weight: 3,
	},
	{ arbitrary: fc.record({ kind: fc.constant("change" as const), pick: fc.nat(), claim }), weight: 3 },
	{ arbitrary: fc.record({ kind: fc.constant("end" as const), pick: fc.nat(), lost: fc.boolean() }), weight: 2 },
	{ arbitrary: fc.record({ kind: fc.constant("goaway" as const) }), weight: 1 },
	{ arbitrary: fc.record({ kind: fc.constant("liveness" as const), stale: fc.boolean() }), weight: 2 },
);

// A reader's view: what it holds of each path, by identity with `claims`, folded from its events,
// and the key of each event it was told.
function attach(routed: Routed, request: Request) {
	const producer = new announce.Producer();
	const view = new Map<string, announce.WireRouteEvent["route"]>();
	const told: string[] = [];
	const append = producer.append.bind(producer);
	producer.append = (event) => {
		const key = request.claims ? `${event.prefix} ${event.route.identity}` : event.prefix;
		told.push(key);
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
	return { producer, view, told };
}

function session() {
	const goaway = new Once<Goaway>();
	const liveness = new Signal<Liveness>("live");
	const routed = new Routed({
		quic: fakeTransport({ close: () => {} }),
		version: Version.DRAFT_07,
		consumes: new BroadcastCache(),
		slots: new Slots(1000, { reason: "announces" }),
		bytes: new Slots(1_000_000, { reason: "bytes" }),
		cost: async () => Cost.zero + 1n,
		priority: 127,
		draining: draining(goaway, liveness),
		send: async () => {},
	});
	return { routed, goaway, liveness };
}

test.each(["pending", "outside", "duplicate"])("rejects a %s claim", async (kind) => {
	const { routed } = session();
	attach(routed, { ...requests[0], prefix: Path.from("a") });
	await yieldNow();
	if (kind !== "pending") await routed.receive({ status: "ok" });
	const suffix = Path.from(kind === "outside" ? "ab" : "a/b");
	const start = { status: "start" as const, suffix, identity: names[0], claim: ownClaim(0n) };
	if (kind === "duplicate") await routed.receive({ ...start, claim: { ...start.claim, unavailable: true } });
	await expect(routed.receive(start)).rejects.toThrow(ProtocolViolation);
	routed.close();
});

test("a large listing logs once at sync and never per claim", async () => {
	const { routed } = session();
	const producer = new announce.Producer();
	const reader = producer.consume();
	routed.attach(producer, requests[0]);
	await yieldNow();
	await routed.receive({ status: "ok" });

	const debug = spyOn(console, "debug").mockImplementation(() => {});
	try {
		const listing = Array.from({ length: 1_000 }, (_, i) => Path.from(`live/${i}`));
		for (const suffix of listing) {
			await routed.receive({ status: "start", suffix, identity: names[0], claim: ownClaim(0n) });
		}
		expect(debug).not.toHaveBeenCalled();
		await routed.receive({ status: "synced", prefix: 0n });
		for (const prefix of listing) {
			expect(await reader.next()).toMatchObject({ kind: "start", prefix, route: { identity: names[0] } });
		}
		expect(debug).toHaveBeenCalledTimes(1);
		debug.mockClear();

		await routed.receive({ status: "change", id: 0n, claim: { ...ownClaim(0n), draining: true } });
		expect(await reader.next()).toMatchObject({ kind: "update", prefix: listing[0] });
		await routed.receive({ status: "endedId", id: 0n });
		expect(await reader.next()).toMatchObject({ kind: "end", prefix: listing[0] });
		expect(debug).not.toHaveBeenCalled();
	} finally {
		debug.mockRestore();
		reader.close();
		routed.close();
	}
});

test("a reader attached by a GOAWAY listener starts with the draining winner", async () => {
	const { routed, goaway } = session();
	const prefix = Path.from("a/b");
	const request = { prefix, hidden: false, covering: true, claims: false };
	const early = attach(routed, request);
	attach(routed, requests[0]);
	await yieldNow();
	await routed.receive({ status: "ok" });
	await routed.receive({
		status: "start",
		suffix: prefix,
		identity: names[0],
		claim: { ...ownClaim(0n, 1n), draining: true },
	});
	await routed.receive({
		status: "start",
		suffix: Path.from("a"),
		identity: names[1],
		claim: { ...ownClaim(0n), cost: 1n },
	});
	expect(early.view.get(prefix)?.identity).toBe(names[1]);
	const during: ReturnType<typeof attach>[] = [];
	const stop = goaway.subscribe(() => during.push(attach(routed, request)));
	goaway.set({} as Goaway);
	await yieldNow();
	stop();
	expect(during[0].told).toEqual([prefix]);
	expect(during[0].view.get(prefix)?.identity).toBe(names[0]);
	expect(during[0].view).toEqual(early.view);
	routed.close();
});

test("a re-price queued before GOAWAY listeners run cannot move the winner twice", async () => {
	const { routed, goaway } = session();
	const prefix = Path.from("a");
	const producer = new announce.Producer();
	const reader = producer.consume();
	routed.attach(producer, { prefix, hidden: false, covering: true, claims: false });
	await yieldNow();
	await routed.receive({ status: "ok" });
	for (const [i, cost] of [1n, 5n].entries()) {
		await routed.receive({ status: "start", suffix: prefix, identity: names[i], claim: { ...ownClaim(0n), cost } });
	}
	expect((await reader.next())?.route.identity).toBe(names[0]);
	goaway.set({} as Goaway);
	await routed.receive({ status: "change", id: 0n, claim: { ...ownClaim(0n), cost: 2n } });
	expect((await reader.next())?.kind).toBe("update");
	reader.close();
	routed.close();
});

test("readers told claim by claim hold what a reader attached afterwards is told", async () => {
	await fc.assert(
		fc.asyncProperty(fc.array(op, { minLength: 10, maxLength: 60 }), async (ops) => {
			const { routed, goaway, liveness } = session();
			const early = requests.map((request) => attach(routed, request));
			await yieldNow();
			await routed.receive({ status: "ok" });
			// The claims live, by Announce ID: its path and identity, its run's claim, and while it is
			// shown (told available on its run), the order it was shown or last restarted in.
			type Held = { path: Path.Valid; identity: Identity.Valid; claim: Claim; shown?: number };
			const live = new Map<bigint, Held>();
			let next = 0n;
			let showing = 0;
			// A claim shown anew or restarted is shown last, as the newest; a re-price keeps its place.
			const show = (held: Held, taken: boolean, restart = false) => {
				if (!taken) held.shown = undefined;
				else if (restart || held.shown === undefined) held.shown = showing++;
			};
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
						const held: Held = { path, identity, claim: op.claim };
						show(held, !op.claim.unavailable);
						live.set(next++, held);
						break;
					}
					case "change": {
						const held = id === undefined ? undefined : live.get(id);
						if (id === undefined || !held) break;
						await routed.receive({ status: "change", id, claim: op.claim });
						// Availability counts only on a run already held: another run is shown once told.
						const run = held.claim.epoch !== op.claim.epoch || held.claim.above !== op.claim.above;
						const restart = held.claim.epoch !== op.claim.epoch;
						show(
							held,
							run ? !op.claim.unavailable : held.shown !== undefined || !op.claim.unavailable,
							restart,
						);
						held.claim = op.claim;
						break;
					}
					case "end":
						if (id !== undefined) {
							await routed.receive({ status: "endedId", id, lost: op.lost });
							live.delete(id);
						}
						break;
					case "goaway":
					case "liveness": {
						const told = early.map((reader) => reader.told.length);
						if (op.kind === "liveness") liveness.set(op.stale ? "stale" : "live");
						else if (goaway.peek() === undefined) goaway.set({} as Goaway);
						await yieldNow();
						// Every claim drains as one change: no reader is told of a path, or of an identity
						// there, twice, as it would be were one claim to rank ahead while another has yet to drain.
						for (const [i, reader] of early.entries()) {
							const keys = reader.told.slice(told[i]);
							expect(new Set(keys).size).toBe(keys.length);
						}
						break;
					}
				}
			}
			// Every route drains while the session does: a GOAWAY lasts, and staleness until heard.
			// Otherwise only a claim its peer said drains does.
			const draining = goaway.peek() !== undefined || liveness.peek() === "stale";
			for (const { view } of early) {
				for (const route of view.values()) {
					const upstream = [...live.values()].some(
						(held) => held.identity === route.identity && held.claim.draining,
					);
					if (draining) expect(route.draining).toBe(true);
					else if (route.draining) expect(upstream).toBe(true);
				}
			}
			// Let the early readers go, so each scope's ranking is rebuilt from the claims alone.
			for (const { producer } of early) producer.close();
			await yieldNow();
			const late = requests.map((request) => attach(routed, request));
			for (const [i, { view }] of early.entries()) expect(view).toEqual(late[i].view);
			// A late reader is replayed each path's identities as the peer showed their claims: by
			// filing, then in the order each claim was shown or restarted, so a cache they are forwarded to ties alike.
			const shown = [...live.values()]
				.filter((held) => held.shown !== undefined)
				.sort((a, b) => (a.shown ?? 0) - (b.shown ?? 0));
			for (const [i, { told }] of late.entries()) {
				const { prefix, claims } = requests[i];
				if (!claims) continue;
				const rank = (key: string) => {
					const [path, identity] = key.split(" ");
					const filings = path === prefix ? [...coveringPrefixes(Path.from(path))] : [Path.from(path)];
					const holds = (filing: Path.Valid) => (claim: (typeof shown)[number]) =>
						claim.path === filing && claim.identity === identity;
					const at = filings.findIndex((filing) => shown.some(holds(filing)));
					return { path, at, seq: shown.findIndex(holds(filings[at])) };
				};
				const ranks = told.map(rank);
				for (const path of new Set(ranks.map((rank) => rank.path))) {
					const here = ranks.filter((rank) => rank.path === path);
					expect(here).toEqual([...here].sort((a, b) => a.at - b.at || a.seq - b.seq));
				}
			}
			routed.close();
		}),
		{ numRuns: 300 },
	);
});
