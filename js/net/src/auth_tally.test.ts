import { expect, test } from "bun:test";
import { Duration, Wall } from "@moq/clock";
import { Signal } from "@moq/signals";
import * as fc from "fast-check";
import type { Grant } from "./auth.ts";
import { Cursor, GrantView, Tally } from "./auth_tally.ts";
import { Prefix, Prefixes } from "./prefix.ts";

// Nested, sibling, look-alike (`ab` beside `a`), and escaped (`b\/c` is one segment) prefixes.
const TEXTS = ["", "a", "a/b", "a/b/c", "a/b!", "a/b\0", "a/c", "ab", "b", "b\\/c", "b\\/c/d", "b/c"];
// The longest prefix there is, which nothing can extend.
TEXTS.push(`a/${"b".repeat(4094)}`);
const prefixes = fc.subarray(TEXTS).map((texts) => new Prefixes(texts.map((text) => Prefix.parse(text))));
const expires = fc.option(
	fc.integer({ min: 1, max: 4 }).map((secs) => Wall.UNIX_EPOCH.add(Duration.secs(secs))),
	{ nil: undefined },
);
const grant: fc.Arbitrary<Grant | undefined> = fc.option(
	fc.record({ publish: prefixes, subscribe: prefixes, expires }),
	{ nil: undefined },
);

// The union read from scratch: every grant's prefixes, reduced, lapsing at the earliest expiry.
function rebuild(grants: (Grant | undefined)[]): Grant {
	const held = grants.filter((grant) => grant !== undefined);
	let expires: Wall | undefined;
	for (const grant of held) {
		if (grant.expires && (expires === undefined || grant.expires.lt(expires))) expires = grant.expires;
	}
	return {
		publish: new Prefixes(held.flatMap((grant) => grant.publish.toArray())),
		subscribe: new Prefixes(held.flatMap((grant) => grant.subscribe.toArray())),
		expires,
	};
}

function same(a: Grant, b: Grant): boolean {
	const expires =
		a.expires === undefined || b.expires === undefined ? a.expires === b.expires : a.expires.eq(b.expires);
	return a.publish.equals(b.publish) && a.subscribe.equals(b.subscribe) && expires;
}

test("a tally's union matches a rebuild, and it reports exactly the replacements that move it", async () => {
	await fc.assert(
		fc.property(fc.array(fc.tuple(fc.nat({ max: 2 }), grant), { maxLength: 40 }), (steps) => {
			const tally = new Tally();
			const slots: (Grant | undefined)[] = [undefined, undefined, undefined];
			for (const [slot, next] of steps) {
				const before = rebuild(slots);
				const changed = tally.replace(slots[slot], next);
				slots[slot] = next;
				const after = rebuild(slots);
				expect(same(tally.union(), after)).toBe(true);
				expect(changed).toBe(!same(before, after));
			}
		}),
		{ numRuns: 500 },
	);
});

test("a stalled cursor reports the exact losses and gains including across evictions", async () => {
	await fc.assert(
		fc.property(
			fc.array(fc.tuple(fc.nat({ max: 4 }), prefixes, fc.boolean()), { minLength: 1, maxLength: 48 }),
			(steps) => {
				const tally = new Tally();
				const source = new GrantView(() => tally);
				const cursor = new Cursor();
				cursor.read(source, "publish");
				const slots: (Grant | undefined)[] = [];
				let held = new Set<string>();
				for (const [i, [slot, publish, read]] of steps.entries()) {
					const next = { publish, subscribe: new Prefixes() };
					tally.replace(slots[slot], next);
					slots[slot] = next;
					expect(tally.publish.touches.size).toBeLessThanOrEqual(2 * tally.publish.members.size);
					if (!read && i !== steps.length - 1) continue;
					const rebuilt = new Set(rebuild(slots).publish.toJSON());
					const { gone, came } = cursor.read(source, "publish");
					expect(gone.map((p) => p.text).sort()).toEqual([...held].filter((p) => !rebuilt.has(p)).sort());
					expect(came.map((p) => p.text).sort()).toEqual([...rebuilt].filter((p) => !held.has(p)).sort());
					held = rebuilt;
				}
			},
		),
	);
});

test("a plain grant signal can change its prefixes in place", async () => {
	const source = new Signal({ publish: new Prefixes(), subscribe: new Prefixes() });
	const cursor = new Cursor();
	cursor.read(source, "publish");
	const path = Prefix.parse("live");
	source.mutate((grant) => {
		grant.publish.insert(path);
	});
	expect(cursor.read(source, "publish")).toEqual({ came: [path], gone: [] });
});
