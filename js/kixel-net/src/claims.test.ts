import { beforeEach, expect, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import * as fc from "fast-check";
import { type Claim, type ClaimEvent, Claims, type Seen, type Watch } from "./claims.ts";
import { Reader } from "./io.ts";
import { covers } from "./path.ts";
import type { PeerSetup } from "./wire.ts";

const PEER: PeerSetup = { routing: false, cost: 1n, priority: 5, services: new Set(), probe: "none" };

/** What a watch heard, which must always be told of a claim before it ends. */
class Heard {
	readonly live = new Map<string, Seen>();
	synced = 0;
	ends: { path: string; lost: boolean }[] = [];
	readonly hear = (event: ClaimEvent) => {
		if (event.type === "synced") {
			this.synced++;
			return;
		}
		const key = JSON.stringify([event.claim.path, event.claim.identity]);
		if (event.type === "live") this.live.set(key, event.claim);
		else {
			if (!this.live.delete(key)) throw new Error(`${key} ended before it was told`);
			this.ends.push({ path: event.claim.path, lost: event.lost });
		}
	};
	paths() {
		return [...this.live.values()].map(({ path }) => path).sort();
	}
}

/** Two ends of one service, each of which claims to the other. */
function link() {
	const abort = new AbortController();
	const failed: unknown[] = [];
	const [near, far] = [new Claims(), new Claims()];
	const grant = () => ({ claim: new Signal<readonly string[]>([""]), request: new Signal<readonly string[]>([""]) });
	// What each end may do, as the other grants it.
	const [nearMay, farMay] = [grant(), grant()];
	const attach = (claims: Claims, mine: typeof nearMay, theirs: typeof nearMay) =>
		claims.attach({ signal: abort.signal, requests: theirs.request, claims: mine.claim, allowed: theirs.claim });
	const ends = [attach(near, nearMay, farMay), attach(far, farMay, nearMay)];
	const pipes = [new TransformStream<Uint8Array, Uint8Array>(), new TransformStream<Uint8Array, Uint8Array>()];
	for (const [at, end] of ends.entries()) {
		end.write(pipes[at].writable.getWriter()).catch((err) => failed.push(err));
		end.read(new Reader(pipes[1 - at].readable), PEER).catch((err) => failed.push(err));
	}
	const settle = async () => {
		// Each edit takes a round trip of streams and microtasks, none of which wait on time.
		for (let turn = 0; turn < 20; turn++) await new Promise((resolve) => setImmediate(resolve));
		expect(failed).toEqual([]);
	};
	return { near, far, nearMay, farMay, settle, abort };
}

// Nothing here waits on time, which the preload uninstalls again.
beforeEach(() => {
	new Manual().install();
});

test("a watch hears claims come, change hands, and go", async () => {
	const { near, far, settle, abort } = link();
	const early = near.claim("a/b", { identity: "one", epoch: 3n, cost: 4n, priority: 9 });
	const heard = new Heard();
	far.watch("a", heard.hear);
	await settle();
	expect(heard.synced).toBe(1);
	expect([...heard.live.values()]).toEqual([
		{
			path: "a/b",
			prefix: "a/b",
			identity: "one",
			minted: false,
			epoch: 3n,
			// The link's own cost adds to it, and its priority caps it.
			cost: 5n,
			hops: 1,
			minRtt: undefined,
			priority: 5,
			draining: false,
			unavailable: false,
		},
	]);
	near.claim("a", { identity: "two" });
	near.claim("b");
	await settle();
	expect(heard.paths()).toEqual(["a", "a/b"]);
	early.close();
	await settle();
	expect(heard.ends).toEqual([{ path: "a/b", lost: false }]);
	abort.abort();
	expect(heard.ends[1]).toEqual({ path: "a", lost: true });
});

test("grants bound what is told, both ways", async () => {
	const { near, far, nearMay, farMay, settle } = link();
	nearMay.claim.set(["a/x", "b"], true);
	farMay.request.set(["a"], true);
	near.claim("a", { identity: "i" });
	near.claim("b/c", { identity: "i" });
	const heard = new Heard();
	far.watch("", heard.hear);
	await settle();
	expect([...heard.live.values()].map(({ path, prefix }) => [path, prefix])).toEqual([["a/x", "a"]]);
	farMay.request.set([""], true);
	await settle();
	expect(heard.paths()).toEqual(["a/x", "b/c"]);
	nearMay.claim.set(["b"], true);
	await settle();
	expect(heard.ends).toEqual([{ path: "a/x", lost: true }]);
});

test("hidden claims need asking for, or naming", async () => {
	const { near, far, settle } = link();
	for (const path of ["a/.h/x", "a/y"]) near.claim(path);
	const [plain, all, named] = [new Heard(), new Heard(), new Heard()];
	far.watch("a", plain.hear);
	await settle();
	expect(plain.paths()).toEqual(["a/y"]);
	far.watch("a/.h", named.hear);
	await settle();
	expect(named.paths()).toEqual(["a/.h/x"]);
	far.watch("a", all.hear, { hidden: true });
	await settle();
	expect(all.paths()).toEqual(["a/.h/x", "a/y"]);
	expect(plain.paths()).toEqual(["a/y"]);
	// Asking anew for what a watch already holds is no news to it.
	expect(plain.ends).toEqual([]);
});

test("claims and watches that cannot be told are refused at once", () => {
	const claims = new Claims();
	claims.claim("a", { identity: "i" });
	expect(() => claims.claim("a", { identity: "i" })).toThrow("already claimed");
	expect(() => claims.claim("a/*")).toThrow(TypeError);
	expect(() => claims.claim("a", { priority: 128 })).toThrow(RangeError);
	expect(() => claims.claim("a", { identity: "" })).toThrow(TypeError);
	expect(() => {
		for (let at = 0; at <= 1024; at++) claims.watch(`${at}`, () => {});
	}).toThrow(RangeError);
});

// Few and nested, so that claims, watches, and grants keep landing inside one another.
const PREFIXES = ["", "a", "b", "a/a", "a/a/a"];
const prefix = fc.constantFrom(...PREFIXES);
const grants = fc.uniqueArray(prefix, { minLength: 1, maxLength: 2 });
const step = fc.oneof(
	fc.record({
		do: fc.constant("claim" as const),
		prefix,
		identity: fc.constantFrom("i", "j"),
		epoch: fc.bigInt(0n, 3n),
	}),
	fc.record({ do: fc.constant("unclaim" as const), at: fc.nat(8) }),
	fc.record({ do: fc.constant("watch" as const), prefix }),
	fc.record({ do: fc.constant("unwatch" as const), at: fc.nat(8) }),
	fc.record({ do: fc.constant("mayClaim" as const), grants }),
	fc.record({ do: fc.constant("mayRequest" as const), grants }),
	fc.record({ do: fc.constant("settle" as const) }),
	fc.record({ do: fc.constant("yield" as const), turns: fc.nat(30) }),
);

/** Whatever happens in whatever order, each watch ends up with what the claims and grants say, path by path. */
test("watches converge on what the claims and grants say", async () => {
	await fc.assert(
		fc.asyncProperty(fc.array(step, { maxLength: 25 }), async (steps) => {
			const { near, far, nearMay, farMay, settle, abort } = link();
			const claims = new Map<Claim, bigint>();
			const watches = new Map<Watch, Heard>();
			for (const step of steps) {
				switch (step.do) {
					case "claim": {
						const { prefix, identity, epoch } = step;
						if ([...claims.keys()].some((c) => c.prefix === prefix && c.identity === identity)) break;
						claims.set(near.claim(prefix, { identity, epoch }), epoch);
						break;
					}
					case "unclaim": {
						const claim = [...claims.keys()][step.at];
						claim?.close();
						claims.delete(claim);
						break;
					}
					case "watch": {
						const heard = new Heard();
						watches.set(far.watch(step.prefix, heard.hear), heard);
						break;
					}
					case "unwatch": {
						const watch = [...watches.keys()][step.at];
						watch?.close();
						watches.delete(watch);
						break;
					}
					case "mayClaim":
						nearMay.claim.set(step.grants, true);
						break;
					case "mayRequest":
						farMay.request.set(step.grants, true);
						break;
					case "settle":
						await settle();
						break;
					case "yield":
						await Promise.resolve();
						break;
				}
			}
			await settle();
			for (const [watch, heard] of watches) {
				expect(heard.synced).toBeGreaterThan(0);
				for (const at of [...PREFIXES, "a/a/b", "a/a/a/a"]) {
					if (!covers(watch.prefix, at)) continue;
					const may = [nearMay.claim, farMay.request].every((of) => of.peek().some((p) => covers(p, at)));
					for (const identity of ["i", "j"]) {
						const deepest = <T extends { prefix: string; identity: string }>(all: Iterable<T>) =>
							[...all]
								.filter((claim) => claim.identity === identity)
								.sort((a, b) => b.prefix.length - a.prefix.length)[0];
						const own = deepest([...claims.keys()].filter((claim) => covers(claim.prefix, at)));
						const seen = deepest([...heard.live.values()].filter((claim) => covers(claim.path, at)));
						expect(seen?.prefix === (may ? own?.prefix : undefined)).toBe(true);
						if (seen) expect(seen.epoch).toBe(claims.get(own) as bigint);
					}
				}
			}
			abort.abort();
			for (const heard of watches.values()) expect(heard.live.size).toBe(0);
		}),
		{ numRuns: 1000 },
	);
}, 30_000);
