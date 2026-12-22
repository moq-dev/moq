/**
 * The lite-07 answer checked over random grant changes, claims, and edits, interleaved with its
 * stream's sends, mirroring the Rust `lite::publisher::routed::tests`.
 *
 * Two promises, each judged as the peer reads the stream:
 *
 * - When a prefix's SYNCED goes out, every claim the grant shows under it has had its Start. The
 *   grant and the claims are those the answer last read; a fresh answer under them tells what
 *   the grant shows.
 * - A claim that leaves while the origin still advertises it ends as lost, never as withdrawn.
 * - A claim is shown only where its scope covers every path beneath it, so a request there never
 *   fails Unroutable for want of a route. The table files each claim as the origin does.
 *
 * `MOQ_ANSWER_SEED` and `MOQ_ANSWER_CASES` pick the cases.
 */

import { afterAll, beforeAll, expect, spyOn, test } from "bun:test";
import { type Getter, Once, Signal } from "@moq/signals";
import * as fc from "fast-check";
import { RouteTable } from "../advertisements.ts";
import type { Grant } from "../auth.ts";
import { GrantView, Tally } from "../auth_tally.ts";
import { ProtocolViolation } from "../error.ts";
import { routesEqual, WireRoute } from "../hop.ts";
import * as Identity from "../identity.ts";
import { type Claim, Producer } from "../origin.ts";
import * as Path from "../path.ts";
import { type Advertised, type Advertisements, type OriginConsumer, wireOf } from "../wire.ts";
import type { AnnounceBroadcast } from "./announce.ts";
import type { AnnounceStream } from "./announce_stream.ts";
import { Answer } from "./answer.ts";
import { Version } from "./version.ts";

/** Where claims are advertised: some above what grants and prefixes name, and one hidden. */
const PATHS = ["a", "a/x", "a/q/x", "a/.h", "b", "b/c"].map((path) => Path.from(path));
/** The scopes claims are advertised with, which bound what each may serve. */
const SCOPES: (string[] | undefined)[] = [undefined, ["a/q/x"], ["a/x", "b/c"]];
/** The grants: widen, narrow, move, and revoke between them. */
const GRANTS: (string[] | undefined)[] = [undefined, [""], ["a"], ["b"], ["a/x", "a/q"], ["a/x"], []];
/** The prefixes the peer asks for. */
const PREFIXES = ["", "a", "a/x", "a/q", "b"].map((path) => Path.from(path));
/** The handle's own scope. */
const HANDLES: (string[] | undefined)[] = [undefined, ["a", "b"], ["a/q", "b"]];

function patterns(members: string[]): Path.Prefixes {
	return Path.Prefixes.parse(members);
}

/**
 * Where the origin files a claim at `path` under `members`: there when they cover it, and
 * otherwise at each of them beneath it, with how many segments beneath it each lies.
 */
function filed(path: Path.Valid, members: string[] | undefined): [Path.Valid, bigint][] {
	if (!members || patterns(members).matches(path)) return [[path, 0n]];
	const depth = Path.parts(path).length;
	return members
		.map((member) => Path.from(member))
		.filter((at) => Path.hasPrefix(path, at))
		.map((at) => [at, BigInt(Path.parts(at).length - depth)]);
}

function grant(index: number): Grant | undefined {
	const members = GRANTS[index];
	return members && { publish: patterns(members), subscribe: patterns([]) };
}

type Op =
	| { kind: "grant"; index: number }
	| { kind: "advertise"; path: number; scope: number }
	| { kind: "withdraw"; path: number }
	| { kind: "reprice"; path: number; cost: number }
	| { kind: "edit"; remove: number; add: [number, boolean][] }
	/** The oldest send in flight completes. */
	| { kind: "send" }
	/** The answer runs as far as it can without a send completing. */
	| { kind: "run" };

interface Case {
	handle: number;
	initial: number;
	claims: [number, number][];
	ops: Op[];
}

const op: fc.Arbitrary<Op> = fc.oneof(
	{ weight: 4, arbitrary: fc.nat(GRANTS.length - 1).map((index) => ({ kind: "grant", index }) as const) },
	{
		weight: 2,
		arbitrary: fc
			.tuple(fc.nat(PATHS.length - 1), fc.nat(SCOPES.length - 1))
			.map(([path, scope]) => ({ kind: "advertise", path, scope }) as const),
	},
	{ weight: 1, arbitrary: fc.nat(PATHS.length - 1).map((path) => ({ kind: "withdraw", path }) as const) },
	{
		weight: 3,
		arbitrary: fc
			.tuple(fc.nat(PATHS.length - 1), fc.integer({ min: 1, max: 3 }))
			.map(([path, cost]) => ({ kind: "reprice", path, cost }) as const),
	},
	{
		weight: 3,
		arbitrary: fc
			.tuple(fc.nat(255), fc.array(fc.tuple(fc.nat(PREFIXES.length - 1), fc.boolean()), { maxLength: 2 }))
			.map(([remove, add]) => ({ kind: "edit", remove, add }) as const),
	},
	{ weight: 5, arbitrary: fc.constant({ kind: "send" } as const) },
	{ weight: 3, arbitrary: fc.constant({ kind: "run" } as const) },
);

const cases: fc.Arbitrary<Case> = fc.record({
	handle: fc.nat(HANDLES.length - 1),
	initial: fc.nat(GRANTS.length - 1),
	claims: fc.array(fc.tuple(fc.nat(PATHS.length - 1), fc.nat(SCOPES.length - 1)), { maxLength: 5 }),
	ops: fc.array(op, { minLength: 1, maxLength: 32 }),
});

/** Let the answer's loop run until it waits on something outside it. */
async function settle() {
	for (let i = 0; i < 64; i++) await Promise.resolve();
}

/** A getter that remembers the value its reader last read. */
class Watched<T> {
	signal: Signal<T>;
	read: T;
	getter: Getter<T>;

	constructor(value: T, snapshot: (value: T) => T = (value) => value) {
		this.signal = new Signal(value);
		this.read = value;
		const signal = this.signal;
		this.getter = {
			peek: () => {
				const current = signal.peek();
				this.read = snapshot(current);
				return current;
			},
			changed: signal.changed.bind(signal),
			subscribe: signal.subscribe.bind(signal),
			watch: signal.watch.bind(signal),
		};
	}
}

/** The claims the peer holds, by Announce ID: each its path and identity. */
class Peer {
	live = new Map<bigint, [Path.Valid, Identity.Valid]>();
	#next = 0n;

	start(path: Path.Valid, identity: Identity.Valid) {
		this.live.set(this.#next++, [path, identity]);
	}

	end(id: bigint): [Path.Valid, Identity.Valid] {
		const held = this.live.get(id);
		if (!held) throw new Error(`ends ${id}, which is not live`);
		this.live.delete(id);
		return held;
	}

	/** Both ends drop every claim within a prefix the edit removed. */
	dropWithin(removed: Path.Valid[]) {
		for (const [id, [path]] of [...this.live]) {
			if (removed.some((prefix) => Path.hasPrefix(prefix, path))) this.live.delete(id);
		}
	}

	holds(): Set<string> {
		return new Set([...this.live.values()].map(([path, identity]) => `${path} ${identity}`));
	}
}

/** A stream whose sends complete only when the test says, recording each as it is made. */
function stream(onSend: (msgs: AnnounceBroadcast[]) => void, gated: boolean) {
	const pending: (() => void)[] = [];
	const fake = {
		send: (...msgs: AnnounceBroadcast[]) => {
			onSend(msgs);
			if (!gated) return Promise.resolve();
			return new Promise<void>((resolve) => pending.push(resolve));
		},
	} as unknown as AnnounceStream;
	return { stream: fake, pending };
}

function answer(
	advertised: Getter<Advertisements | undefined>,
	grant: Getter<Grant | undefined>,
	allowed: Path.Prefixes | undefined,
	stream: AnnounceStream,
) {
	return new Answer({
		version: Version.DRAFT_07,
		advertised,
		origin: { covers: () => true, shows: () => true, allowed, root: Path.empty() },
		grant,
		ready: Promise.resolve(),
		closing: new Once<true>(),
		stream,
	});
}

/** What a fresh answer under `grant` tells for `prefix` from `table`, once it settles. */
async function shown(
	table: Advertisements,
	grant: Grant | undefined,
	allowed: Path.Prefixes | undefined,
	prefix: Path.Valid,
	hidden: boolean,
): Promise<Set<string>> {
	const peer = new Peer();
	let synced = false;
	const { stream: fake } = stream((msgs) => {
		for (const msg of msgs) {
			if (msg.status === "start") peer.start(msg.suffix, msg.identity);
			else if (msg.status === "endedId") peer.end(msg.id);
			else if (msg.status === "synced") synced = true;
		}
	}, false);
	const granted = new Signal(grant);
	const fresh = answer(new Signal<Advertisements | undefined>(table), granted, allowed, fake);
	void fresh.request(false, [], [{ prefix, hidden }]);
	await settle();
	expect(synced).toBe(true);
	// What it settles to, judged again from scratch, so its own SYNCED proves nothing.
	granted.set(grant, true);
	await settle();
	fresh.close();
	return peer.holds();
}

async function run(c: Case) {
	const members = HANDLES[c.handle];
	const allowed = members && patterns(members);
	const routes = new RouteTable();
	const table = new Watched<Advertisements>(routes, (value) => new Map(value));
	const granted = new Watched<Grant | undefined>(grant(c.initial));
	const claims = new Map<number, { scope: number; route: WireRoute }>();
	let nextIdentity = 0;
	const peer = new Peer();
	const prefixes = new Map<bigint, { path: Path.Valid; hidden: boolean }>();
	let nextPrefix = 0n;
	let edit: { remove: bigint[]; add: [bigint, Path.Valid, boolean][] } | undefined;
	// Each send's SYNCED checks, run once the send is recorded, outside the answer's call.
	const checks: Promise<void>[] = [];

	// One ref per claim, wherever it is filed, as the origin keeps it.
	const refs = new Map<number, object>();
	const publish = () => {
		const out = new Map<Path.Valid, Advertised[]>();
		for (const [index, { scope, route }] of claims) {
			const ref = refs.get(index) ?? {};
			refs.set(index, ref);
			for (const [at, below] of filed(PATHS[index], SCOPES[scope])) {
				const snap = { ref, route: below === 0n ? route : { ...route, above: below } };
				out.set(at, [...(out.get(at) ?? []), snap]);
			}
		}
		for (const path of new Set([...routes.keys(), ...out.keys()])) {
			const before = routes.get(path);
			const after = out.get(path);
			if (
				before &&
				after &&
				before.length === after.length &&
				before.every((row, i) => row.ref === after[i].ref && routesEqual(row.route, after[i].route))
			)
				continue;
			routes.write(path, after);
		}
		table.signal.set(routes, true);
	};
	const advertise = (path: number, scope: number) => {
		if (claims.has(path)) return;
		const identity = Identity.parse(`i${++nextIdentity}`);
		refs.delete(path);
		claims.set(path, { scope, route: WireRoute.normalize({ identity, epoch: 0n }) });
		publish();
	};

	const { stream: fake, pending } = stream((msgs) => {
		const advertised = new Set([...claims.values()].map((snap) => snap.route.identity));
		for (const msg of msgs) {
			switch (msg.status) {
				case "start": {
					peer.start(msg.suffix, msg.identity);
					const claim = [...claims.values()].find(({ route }) => route.identity === msg.identity);
					const members = claim && SCOPES[claim.scope];
					if (members && !patterns(members).matches(msg.suffix))
						throw new Error(`${msg.suffix} (${msg.identity}) is shown beyond its scope ${members}`);
					break;
				}
				case "change":
					break;
				case "endedId": {
					const [path, identity] = peer.end(msg.id);
					if (!msg.lost && advertised.has(identity))
						throw new Error(`${path} (${identity}) ended as withdrawn while still advertised`);
					break;
				}
				case "ok": {
					if (!edit) throw new Error("an ANNOUNCE_OK answers no edit");
					const removed = edit.remove.flatMap((id) => {
						const asked = prefixes.get(id);
						prefixes.delete(id);
						return asked ? [asked.path] : [];
					});
					peer.dropWithin(removed);
					for (const [id, path, hidden] of edit.add) prefixes.set(id, { path, hidden });
					edit = undefined;
					break;
				}
				case "synced": {
					const asked = prefixes.get(msg.prefix);
					if (!asked) throw new Error(`SYNCED for ${msg.prefix}, which is not in effect`);
					const read = table.read;
					const grant = granted.read;
					const held = peer.holds();
					checks.push(
						shown(read, grant, allowed, asked.path, asked.hidden).then((owed) => {
							for (const claim of owed) {
								if (!held.has(claim))
									throw new Error(`SYNCED for "${asked.path}" went out before ${claim}`);
							}
						}),
					);
					break;
				}
				default:
					throw new Error(`a claims-only peer is sent ${msg.status}`);
			}
		}
	}, true);

	for (const [path, scope] of c.claims) advertise(path, scope);
	const subject = answer(table.getter, granted.getter, allowed, fake);
	let running: Promise<void> | undefined;
	try {
		for (const step of c.ops) {
			switch (step.kind) {
				case "grant":
					granted.signal.set(grant(step.index));
					break;
				case "advertise":
					advertise(step.path, step.scope);
					break;
				case "withdraw":
					if (claims.delete(step.path)) publish();
					break;
				case "reprice": {
					const claim = claims.get(step.path);
					if (!claim) break;
					claims.set(step.path, { ...claim, route: { ...claim.route, cost: BigInt(step.cost) } });
					publish();
					break;
				}
				case "edit": {
					if (edit) break;
					const remove = [...prefixes.keys()].filter((_, bit) => step.remove & (1 << bit));
					// Only what a peer may ask for: no prefix twice, or at or below another in the set.
					const set = [...prefixes].filter(([id]) => !remove.includes(id)).map(([, asked]) => asked.path);
					const add: { prefix: Path.Valid; hidden: boolean }[] = [];
					for (const [index, hidden] of step.add) {
						const prefix = PREFIXES[index];
						if (set.some((other) => Path.hasPrefix(other, prefix) || Path.hasPrefix(prefix, other)))
							continue;
						set.push(prefix);
						add.push({ prefix, hidden });
					}
					running = subject.request(false, remove, add);
					edit = { remove, add: add.map(({ prefix, hidden }) => [nextPrefix++, prefix, hidden]) };
					break;
				}
				case "send":
					pending.shift()?.();
					break;
				case "run":
					break;
			}
			await settle();
		}
		// Then everything queued goes out.
		while (pending.length > 0) {
			pending.shift()?.();
			await settle();
		}
		await Promise.all(checks);
		// Once all writes settle, the incremental answer must agree with a fresh snapshot.
		const expected = new Set<string>();
		for (const { path, hidden } of prefixes.values()) {
			for (const claim of await shown(routes, granted.signal.peek(), allowed, path, hidden)) expected.add(claim);
		}
		expect(peer.holds()).toEqual(expected);
	} finally {
		subject.close();
		for (const release of pending) release();
		await running;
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

// The answer logs every claim it tells.
let quiet: ReturnType<typeof spyOn> | undefined;
beforeAll(() => {
	quiet = spyOn(console, "debug").mockImplementation(() => {});
});
afterAll(() => quiet?.mockRestore());

test(
	"synced follows what the grant shows",
	async () => {
		const seed = setting("MOQ_ANSWER_SEED", 0x616e73, 0);
		const numRuns = setting("MOQ_ANSWER_CASES", 1024, 1);
		await fc.assert(fc.asyncProperty(cases, run), { seed, numRuns });
	},
	{ timeout: 3_600_000 },
);

// A claim is shown only where it is filed and the handle's scope shares a path, granted or not:
// one at `a` serving `a/q/x` and `a/r/y` is filed at each, so through a handle admitting `a/q/y`
// and `a/r/y` it serves nothing under `a/q`.
test("a claim is shown only where its filing and the handle's scope share a path", async () => {
	const ref = {};
	const route = WireRoute.normalize({ identity: Identity.parse("i1"), epoch: 0n, above: 2n });
	const table: Advertisements = new Map([
		[Path.from("a/q/x"), [{ ref, route }]],
		[Path.from("a/r/y"), [{ ref, route }]],
	]);
	const allowed = patterns(["a/q/y", "a/r/y"]);
	for (const grant of [undefined, { publish: patterns([""]), subscribe: patterns([]) }]) {
		expect(await shown(table, grant, allowed, Path.from("a/q"), false)).toEqual(new Set());
		expect(await shown(table, grant, allowed, Path.from("a/r"), false)).toEqual(new Set(["a/r/y i1"]));
	}
});

// A peer must wait for ANNOUNCE_OK before its next edit. One that does not is refused even while
// the answer is still telling a claim change ahead of the OK, rather than checked against the
// prefixes before the pending edit: there `a/x` would pass, nested below the pending `a`.
test("an edit sent before the last was answered is refused", async () => {
	const ref = {};
	const route = (cost: bigint) => WireRoute.normalize({ identity: Identity.parse("i1"), epoch: 0n, cost });
	const table = new Signal<Advertisements | undefined>(new Map([[Path.from("b"), [{ ref, route: route(1n) }]]]));
	const { stream: fake, pending } = stream(() => {}, true);
	const subject = answer(table, new Signal<Grant | undefined>(undefined), undefined, fake);
	const running = subject.request(false, [], [{ prefix: Path.from("b"), hidden: false }]);
	try {
		for (let i = 0; i < 8; i++) {
			await settle();
			pending.shift()?.();
		}
		expect(pending.length).toBe(0);

		// A change the answer tells before the next edit's OK, held in flight.
		table.set(new Map([[Path.from("b"), [{ ref, route: route(2n) }]]]));
		void subject.request(false, [], [{ prefix: Path.from("a"), hidden: false }]);
		await settle();
		expect(pending.length).toBe(1);
		// Not returned: toThrow would wait on the loop's promise, which settles only on close.
		expect(() => {
			void subject.request(false, [], [{ prefix: Path.from("a/x"), hidden: false }]);
		}).toThrow(ProtocolViolation);
	} finally {
		subject.close();
		// The pending edit still writes its answer as each send completes.
		while (pending.length > 0) {
			pending.shift()?.();
			await settle();
		}
		await running;
	}
});

test("a grant change and its acknowledgement leave unrelated reads alone", async () => {
	const tally = new Tally();
	const view = new GrantView(() => tally);
	const snapshots = spyOn(tally, "union");
	const grant = (path: string) => ({ publish: patterns([path]), subscribe: patterns([]) });
	tally.replace(undefined, grant("a"));
	const sent: AnnounceBroadcast[] = [];
	const { stream: fake } = stream((msgs) => sent.push(...msgs), false);
	const route = WireRoute.normalize({ identity: Identity.parse("i1"), epoch: 0n });
	let visited = false;
	const table = new Map([
		[
			Path.from("a"),
			[
				{
					ref: {},
					get route() {
						visited = true;
						return route;
					},
				},
			],
		],
	]);
	const subject = answer(new Signal<Advertisements | undefined>(table), view, undefined, fake);
	const running = subject.request(false, [], [{ prefix: Path.empty(), hidden: false }]);
	try {
		await settle();
		expect(visited).toBe(true);
		visited = false;
		sent.length = 0;
		tally.replace(undefined, grant("b"));
		view.revision.update((n) => n + 1);
		void subject.request(false, [], []);
		await settle();
		expect(sent).toEqual([{ status: "ok" }]);
		expect(visited).toBe(false);
		expect(snapshots).not.toHaveBeenCalled();
		expect(view.peek()?.publish.toJSON()).toEqual(["a", "b"]);
	} finally {
		subject.close();
		await running;
		snapshots.mockRestore();
	}
});

// Narrowing the grant from `a` to `a/live` ends only what lies beside `a/live` and presents the
// claim of `a` there instead; widening it back undoes just that. Nothing beneath `a/live`, which
// both grants show, is sent again: the same moves the Rust answer makes when it reshapes its reads
// in place (`a_grant_moving_within_a_read_sends_only_what_moves`), in whatever order.
test("a grant moving within a read sends only what moves", async () => {
	const claim = (identity: string) => ({
		ref: {},
		route: WireRoute.normalize({ identity: Identity.parse(identity), epoch: 0n }),
	});
	const table: Advertisements = new Map([
		[Path.from("a"), [claim("i1")]],
		[Path.from("a/live/x"), [claim("i2")]],
		[Path.from("a/other"), [claim("i3")]],
	]);
	const grant = (path: string) => ({ publish: patterns([path]), subscribe: patterns([]) });
	const granted = new Signal<Grant | undefined>(grant("a"));
	const peer = new Peer();
	let moves: string[] = [];
	const { stream: fake } = stream((msgs) => {
		for (const msg of msgs) {
			if (msg.status === "start") {
				peer.start(msg.suffix, msg.identity);
				moves.push(`+${msg.suffix}`);
			} else if (msg.status === "endedId") {
				const [path] = peer.end(msg.id);
				expect(msg.lost).toBe(true);
				moves.push(`-${path}`);
			} else if (msg.status === "change") {
				moves.push(`~${peer.live.get(msg.id)?.[0]}`);
			}
		}
	}, false);
	const subject = answer(new Signal<Advertisements | undefined>(table), granted, undefined, fake);
	const running = subject.request(false, [], [{ prefix: Path.empty(), hidden: false }]);
	const regrant = async (path: string) => {
		moves = [];
		granted.set(grant(path));
		await settle();
		return moves;
	};
	try {
		await settle();
		expect(moves.sort()).toEqual(["+a", "+a/live/x", "+a/other"]);
		// What goes, goes before what comes, as the Rust answer sends it.
		expect(await regrant("a/live")).toEqual(["-a", "-a/other", "+a/live"]);
		expect(await regrant("a")).toEqual(["-a/live", "+a", "+a/other"]);
		expect(peer.holds()).toEqual(new Set(["a i1", "a/live/x i2", "a/other i3"]));
	} finally {
		subject.close();
		await running;
	}
});

/** A running answer from `advertised` through `origin`, for a peer asking for everything. */
async function follow(advertised: Getter<Advertisements | undefined>, origin: OriginConsumer) {
	const peer = new Peer();
	const { stream: fake } = stream((msgs) => {
		for (const msg of msgs) {
			if (msg.status === "start") peer.start(msg.suffix, msg.identity);
			else if (msg.status === "endedId") peer.end(msg.id);
		}
	}, false);
	const subject = new Answer({
		version: Version.DRAFT_07,
		advertised,
		origin,
		ready: Promise.resolve(),
		closing: new Once<true>(),
		stream: fake,
	});
	const running = subject.request(false, [], [{ prefix: Path.empty(), hidden: false }]);
	await settle();
	return {
		holds: () => peer.holds(),
		close: async () => {
			subject.close();
			await running;
		},
	};
}

// Each filing is judged by its own row, so no other copy of its identity, nor its Above, moves what
// it is told by: Rust's answer judges a claim by every route of the identity covering it, and so
// judges it again when any changes.
test("a claim is judged again when another copy of its identity comes, goes, or moves", async () => {
	const origin = new Producer();
	const exact = (...paths: string[]) =>
		origin.scopeExact(
			Path.empty(),
			paths.map((path) => Path.from(path)),
		);
	const reader = wireOf(exact("room/a/b").consume());
	// The rows a claim limited to `room/a` and `room/a/b` leaves.
	const holder = exact("room/a", "room/a/b").claim(Path.from("room/a"));
	const only = wireOf(origin.consume()).advertised.peek()?.get(Path.from("room/a"))?.[0]?.only;
	if (!only) throw new Error("the claim carries its limit");
	holder.close();

	const table = new RouteTable();
	const signal = new Signal<Advertisements | undefined>(table);
	const write = async (at: string, row: Partial<Advertised> | undefined, above = 0n) => {
		const route = WireRoute.normalize({ identity: Identity.parse("i1"), epoch: 0n, above });
		table.write(Path.from(at), row && [{ ref: {}, route, only, ...row }]);
		signal.set(table, true);
		await settle();
	};
	const running = await follow(signal, reader);
	try {
		// Filed alone at `room/a`, it serves nothing the peer may ask for, whatever covers it.
		await write("room/a", { alone: Path.from("room/a") }, 1n);
		expect(running.holds()).toEqual(new Set());
		await write("room", {});
		expect(running.holds()).toEqual(new Set(["room i1"]));
		// Its Above starts, then stops, limiting the covering copy to its own path.
		await write("room", { alone: Path.from("room") }, 1n);
		expect(running.holds()).toEqual(new Set());
		await write("room", {});
		expect(running.holds()).toEqual(new Set(["room i1"]));
		await write("room", undefined);
		expect(running.holds()).toEqual(new Set());
	} finally {
		await running.close();
		origin.close();
	}
});

// Whatever claims of two identities come and go over nested exact paths, a running answer tells
// just what a fresh one does: the table is all it is told from, so nothing is judged before the
// origin holds it. Mirrors Rust's `a_running_answer_tells_what_a_fresh_one_does`.
test("a running answer tells what a fresh one does", async () => {
	const at = ["", "room", "room/a", "room/a/b"];
	const limits = [undefined, ["room/a/b"], ["room/a", "room/a/b"], ["room", "room/a", "room/a/b"]];
	const step = fc.record({
		slot: fc.nat(2 * at.length - 1),
		leaves: fc.boolean(),
		limit: fc.nat(limits.length - 1),
	});
	const paths = (members: string[]) => members.map((member) => Path.from(member));
	const property = fc.asyncProperty(
		fc.nat(2),
		fc.array(step, { minLength: 1, maxLength: 16 }),
		async (reader, steps) => {
			const origin = new Producer();
			const scoped = [
				() => origin.scopeExact(Path.empty(), paths(["room/a/b"])),
				() => origin.scope(Path.empty(), patterns(["room/a"])),
				() => origin.scopeExact(Path.from("room"), paths(["a/b"])),
			][reader]();
			const consumer = wireOf(scoped.consume());
			const running = await follow(consumer.advertised, consumer);
			const claims = new Map<number, Claim>();
			try {
				for (const { slot, leaves, limit } of steps) {
					const members = limits[limit];
					const path = at[slot % at.length];
					if (leaves || claims.has(slot)) {
						claims.get(slot)?.close();
						claims.delete(slot);
					} else if (
						!members ||
						members.some((member) => Path.hasPrefix(Path.from(path), Path.from(member)))
					) {
						const handle = members ? origin.scopeExact(Path.empty(), paths(members)) : origin;
						const id = Identity.parse(`i${Math.floor(slot / at.length)}`);
						claims.set(slot, handle.claim(Path.from(path), { identity: { id, epoch: 0n } }));
					}
					await settle();
					const fresh = await follow(consumer.advertised, consumer);
					expect(running.holds()).toEqual(fresh.holds());
					await fresh.close();
				}
			} finally {
				await running.close();
				origin.close();
			}
		},
	);
	await fc.assert(property, { seed: 0x116d, numRuns: 256 });
});
