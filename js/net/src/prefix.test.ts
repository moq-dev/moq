import { describe, expect, test } from "bun:test";
import * as fc from "fast-check";
import * as Segments from "./prefix.ts";
import { InvalidPrefix, Prefix, Prefixes, parts } from "./prefix.ts";

function code(fn: () => unknown): InvalidPrefix.Code | "ok" {
	try {
		fn();
		return "ok";
	} catch (err) {
		if (err instanceof InvalidPrefix) return err.code;
		throw err;
	}
}

function set(...texts: string[]): Prefixes {
	return Prefixes.parse(texts);
}

describe("Prefix", () => {
	test("refuses every wildcard loudly", () => {
		for (const text of ["**", "a/**", "*", "cam-*.hang", "a*", "a/*/b", "**/a", "a\\*"]) {
			expect(
				code(() => Prefix.parse(text)),
				text,
			).toBe("wildcard");
		}
		expect(() => Prefix.parse("live/**")).toThrow('write "live" for its subtree');
		expect(() => Prefix.parse("**")).toThrow('write the empty prefix "" for everything');
	});

	test("refuses malformed paths", () => {
		for (const text of ["/a", "a/", "a//b", "a\\b", Array(33).fill("a").join("/")]) {
			expect(
				code(() => Prefix.parse(text)),
				text,
			).toBe("path");
		}
		expect(code(() => Prefix.parse(Array(32).fill("a").join("/")))).toBe("ok");
	});

	test("the empty prefix covers everything", () => {
		const all = Prefix.parse("");
		expect(all.equals(Prefix.all())).toBe(true);
		for (const path of ["", "a", "a/b/c"]) expect(all.matches(path)).toBe(true);
		expect(all.isEmpty).toBe(true);
		expect(Prefix.parse("a").isEmpty).toBe(false);
	});

	test("matches segment by segment", () => {
		const room = Prefix.parse("room");
		expect(room.matches("room")).toBe(true);
		expect(room.matches("room/alice")).toBe(true);
		expect(room.matches("roomy")).toBe(false);
		expect(room.matches("room-b/alice")).toBe(false);
		expect(room.matches("")).toBe(false);
	});

	test("respects escapes", () => {
		const escaped = Prefix.parse("a\\/b");
		expect(escaped.segments).toEqual(["a\\/b"]);
		expect(escaped.matches("a\\/b/c")).toBe(true);
		expect(escaped.matches("a/b/c")).toBe(false);
		expect(Prefix.parse("a").matches("a\\/b")).toBe(false);
		expect(Prefix.parse("a\\\\").matches("a\\\\/b")).toBe(true);
	});

	test("overlaps a path above or beneath it", () => {
		const ab = Prefix.parse("a/b");
		expect(ab.overlaps("a")).toBe(true);
		expect(ab.overlaps("a/b/c")).toBe(true);
		expect(ab.overlaps("")).toBe(true);
		expect(ab.overlaps("a/c")).toBe(false);
		expect(ab.overlaps("a/bc")).toBe(false);
		// A path no prefix can spell still gets an answer.
		expect(Prefix.parse("cam").matches("cam/*")).toBe(true);
		expect(Prefix.parse("cam/x").overlaps("cam/*")).toBe(false);
	});

	test("rooted and rebase", () => {
		expect(Prefix.parse("b").rooted("a").text).toBe("a/b");
		expect(Prefix.all().rooted("a").text).toBe("a");
		expect(code(() => Prefix.parse("b").rooted("a/*"))).toBe("wildcard");
		// A root is normalized like a broadcast path.
		expect(Prefix.parse("b").rooted("/a//c/").text).toBe("a/c/b");
		expect(Prefix.parse("a/b").rebase("/a//")?.text).toBe("b");
		// A root ending inside an escape is no segment of a prefix.
		expect(Prefix.parse("a\\/b").rebase("a\\")).toBeUndefined();
		expect(Prefix.parse("a\\/b").rebase("a\\/b")?.text).toBe("");
		expect(code(() => Prefix.parse(Array(30).fill("a").join("/")).rooted("x/y/z"))).toBe("path");

		expect(Prefix.parse("a/b").rebase("a")?.text).toBe("b");
		expect(Prefix.parse("a").rebase("a")?.text).toBe("");
		expect(Prefix.parse("a").rebase("a/b")?.text).toBe("");
		expect(Prefix.parse("a").rebase("c")).toBeUndefined();
		expect(Prefix.parse("a").rebase("")?.text).toBe("a");
	});

	test("orders segment by segment", () => {
		const sorted = ["a-b", "a/b", "a", "ab", "a/b/c"].map((text) => Prefix.parse(text)).sort(Prefix.compare);
		expect(sorted.map((prefix) => prefix.text)).toEqual(["a", "a/b", "a/b/c", "a-b", "ab"]);
	});
});

describe("Prefixes", () => {
	test("reduces and sorts", () => {
		expect(set("a-b", "a/b", "a", "ab").toJSON()).toEqual(["a", "a-b", "ab"]);
		expect(set("x", "", "y").toJSON()).toEqual([""]);
		expect(set().size).toBe(0);
		expect(set("b", "a").equals(set("a", "b", "a/c"))).toBe(true);
		expect(Prefixes.all().toJSON()).toEqual([""]);
	});

	test("insert drops the members beneath it", () => {
		const prefixes = set("a/b", "a/c", "a-b", "b");
		expect(prefixes.insert(Prefix.parse("a/b/c"))).toBe(false);
		expect(prefixes.insert(Prefix.parse("a"))).toBe(true);
		expect(prefixes.toJSON()).toEqual(["a", "a-b", "b"]);
		expect(prefixes.insert(Prefix.parse("0"))).toBe(true);
		expect(prefixes.toJSON()).toEqual(["0", "a", "a-b", "b"]);
	});

	test("matches and overlaps paths", () => {
		const grant = set("a/b", "a-b", "c");
		expect(grant.matches("a/b/x")).toBe(true);
		expect(grant.matches("a/b")).toBe(true);
		expect(grant.matches("a")).toBe(false);
		expect(grant.matches("a/c")).toBe(false);
		expect(grant.matches("a-b")).toBe(true);
		expect(grant.matches("c/d")).toBe(true);
		expect(grant.overlaps("a")).toBe(true);
		expect(grant.overlaps("")).toBe(true);
		expect(grant.overlaps("a/b/c")).toBe(true);
		expect(grant.overlaps("a/c")).toBe(false);
		expect(grant.overlaps("b")).toBe(false);
		expect(grant.overlaps("a/bc")).toBe(false);
		expect(grant.matches("c/*")).toBe(true);
		expect(set().matches("")).toBe(false);
		expect(set().overlaps("")).toBe(false);
		expect(Prefixes.all().matches("anything/at/all")).toBe(true);
	});

	test("normalizes a path it is asked about", () => {
		const grant = set("é", "a/ü");
		for (const path of ["é", "/é", "é/", "//é//x", "é//x/"]) {
			expect(Prefix.parse("é").matches(path), path).toBe(true);
			expect(grant.matches(path), path).toBe(true);
			expect(grant.overlaps(path), path).toBe(true);
		}
		for (const path of ["/a", "a/", "//a//"]) {
			expect(grant.matches(path), path).toBe(false);
			expect(grant.overlaps(path), path).toBe(true);
			expect(Prefix.parse("a/ü").overlaps(path), path).toBe(true);
		}
		expect(grant.matches("/a//ü/")).toBe(true);
		expect(grant.overlaps("/ü")).toBe(false);
		// Slashes collapse, but an escaped `/` still never splits a segment.
		expect(Prefix.parse("a").matches("/a\\/b")).toBe(false);
		expect(Prefix.parse("a\\/b").overlaps("a\\")).toBe(false);
		expect(Prefix.parse("a\\/b").overlaps("/a\\/b//")).toBe(true);
	});

	test("agrees with each member on any short path", () => {
		const pieces = ["", "/", "a", "é", "\\/", "\\\\", "\\"];
		let paths = [""];
		for (let i = 0; i < 4; i++) paths = [...paths, ...paths.flatMap((path) => pieces.map((piece) => path + piece))];
		paths = [...new Set(paths)];
		const members = ["", "a", "é", "a/é", "é/a", "a\\/é", "\\\\", "é/é"].map((text) => Prefix.parse(text));
		const sets: Prefixes[] = [];
		for (let mask = 0; mask < 1 << members.length; mask += 7) {
			sets.push(new Prefixes(members.filter((_, bit) => mask & (1 << bit))));
		}
		for (const path of paths) {
			for (const grant of sets) {
				const all = grant.toArray();
				expect(grant.matches(path), path).toBe(all.some((member) => member.matches(path)));
				expect(grant.overlaps(path), path).toBe(all.some((member) => member.overlaps(path)));
			}
		}
	});

	test("covers", () => {
		expect(set("a", "b").covers(set("a/x", "b"))).toBe(true);
		expect(set("a/x").covers(set("a"))).toBe(false);
		expect(set("a").covers(set())).toBe(true);
		expect(set().covers(set("a"))).toBe(false);
	});

	test("intersect keeps the deeper of each overlapping pair", () => {
		expect(
			set("a", "b/c")
				.intersect(set("a/x", "b", "d"))
				.toJSON(),
		).toEqual(["a/x", "b/c"]);
		expect(set("a").intersect(set("a")).toJSON()).toEqual(["a"]);
		expect(Prefixes.all().intersect(set("x", "y")).toJSON()).toEqual(["x", "y"]);
		expect(set("a").intersect(set("b")).size).toBe(0);
	});

	test("rebase and rooted", () => {
		expect(set("a/b", "a/c", "d").rebase("a").toJSON()).toEqual(["b", "c"]);
		expect(set("a", "d").rebase("a/b").toJSON()).toEqual([""]);
		expect(set("b", "c").rooted("a").toJSON()).toEqual(["a/b", "a/c"]);
	});

	test("insert shows after a read", () => {
		const grant = set("a", "b/c").rooted("r");
		expect(grant.toJSON()).toEqual(["r/a", "r/b/c"]);
		expect(grant.insert(Prefix.parse("r/b"))).toBe(true);
		expect(grant.toJSON()).toEqual(["r/a", "r/b"]);
		expect(grant.insert(Prefix.parse("q"))).toBe(true);
		expect(grant.toJSON()).toEqual(["q", "r/a", "r/b"]);
	});

	test("a root split anywhere is the same set", () => {
		const flat = set("a/b/c", "a/b/d");
		const splits = [set("b/c", "b/d").rooted("a"), set("c", "d").rooted("a/b")];
		for (const split of splits) {
			expect(split.equals(flat)).toBe(true);
			expect(flat.equals(split)).toBe(true);
			expect(split.equals(splits[0])).toBe(true);
			expect(split.toJSON()).toEqual(flat.toJSON());
		}
		expect(splits[1].equals(set("a/b", "a/b/c"))).toBe(false);
		expect(splits[1].equals(set("a/b/c", "a/b/e"))).toBe(false);
		expect(set("a").rooted("r").equals(Prefixes.all().rooted("r/a"))).toBe(true);
		expect(set().rooted("*").size).toBe(0);
	});

	test("near-linear on a large grant", () => {
		// A member per path and a query per member: quadratic work would take seconds here.
		const n = 50_000;
		const texts = Array.from({ length: n }, (_, i) => `room/${i}/cam`);
		const grant = Prefixes.parse(texts);
		const wider = Prefixes.parse(Array.from({ length: n }, (_, i) => `room/${i}`));
		expect(grant.size).toBe(n);
		expect(wider.covers(grant)).toBe(true);
		expect(grant.covers(wider)).toBe(false);
		expect(wider.intersect(grant).size).toBe(n);
	});
});

// The reference a rooted set has to agree with: every member spelled in full, and each
// operation read member by member off `Prefix`.
class Flat {
	readonly members: Prefix[];

	constructor(members: Prefix[]) {
		const sorted = [...new Map(members.map((member) => [member.text, member])).values()].sort(Prefix.compare);
		this.members = sorted.filter(
			(member) => !sorted.some((other) => other !== member && other.matches(member.text)),
		);
	}

	matches(path: string): boolean {
		return this.members.some((member) => member.matches(path));
	}

	overlaps(path: string): boolean {
		return this.members.some((member) => member.overlaps(path));
	}

	covers(other: Flat): boolean {
		return other.members.every((member) => this.matches(member.text));
	}

	equals(other: Flat): boolean {
		return JSON.stringify(this.members) === JSON.stringify(other.members);
	}

	rooted(root: string): Flat {
		return new Flat(this.members.map((member) => member.rooted(root)));
	}

	rebase(root: string): Flat {
		return new Flat(this.members.flatMap((member) => member.rebase(root) ?? []));
	}

	intersect(other: Flat): Flat {
		return new Flat([
			...this.members.filter((member) => other.matches(member.text)),
			...other.members.filter((member) => this.matches(member.text)),
		]);
	}

	union(other: Flat): Flat {
		return new Flat([...this.members, ...other.members]);
	}
}

describe("a rooted set grants what its members spelled in full do", () => {
	// Few enough segments that sets and roots nest, repeat, and just miss each other: a hidden
	// one, one that starts another, and ones holding an escape.
	const segment = fc.constantFrom("a", "b", "ab", ".a", ".", "a\\/b", "\\\\", "é");
	const path = (minLength: number, maxLength: number) =>
		fc.array(segment, { minLength, maxLength }).map((segments) => segments.join("/"));
	// Usually a path, sometimes with stray slashes, sometimes one no prefix can spell or too deep
	// to root most members beneath.
	const anyPath = fc.oneof(
		{ weight: 12, arbitrary: path(0, 3) },
		{ weight: 3, arbitrary: path(0, 3).map((text) => `//${text.replaceAll("a/", "a//")}/`) },
		{ weight: 1, arbitrary: path(0, 2).map((text) => `${text}/*`) },
		{ weight: 1, arbitrary: path(0, 2).map((text) => `${text}/a\\`) },
		{ weight: 1, arbitrary: path(29, 33) },
	);
	const members = fc.array(path(0, 3), { maxLength: 4 });
	const root = fc.option(path(0, 3), { nil: undefined });
	const step = fc.oneof(
		{ weight: 4, arbitrary: fc.record({ op: fc.constant("rooted" as const), path: anyPath }) },
		{ weight: 2, arbitrary: fc.record({ op: fc.constant("rebase" as const), path: anyPath }) },
		{ weight: 2, arbitrary: fc.record({ op: fc.constant("intersect" as const), root, members }) },
		{ weight: 2, arbitrary: fc.record({ op: fc.constant("union" as const), root, members }) },
		{ weight: 1, arbitrary: fc.record({ op: fc.constant("insert" as const), path: path(0, 4) }) },
	);

	// Both operands, placed beneath a root of their own.
	const place = (texts: string[], root = ""): [Prefixes, Flat] => {
		const parsed = texts.map((text) => Prefix.parse(text));
		return [new Prefixes(parsed).rooted(root), new Flat(parsed).rooted(root)];
	};

	test("over any steps", async () => {
		await fc.assert(
			fc.property(
				members,
				fc.array(fc.tuple(step, fc.boolean()), { minLength: 1, maxLength: 6 }),
				fc.array(anyPath, { minLength: 8, maxLength: 8 }),
				(start, steps, paths) => {
					let [grant, flat] = place(start);
					for (const [step, read] of steps) {
						// Members spelled out before a step must not outlive it.
						if (read) grant.toArray();
						if (step.op === "rooted") {
							const failed = code(() => flat.rooted(step.path));
							expect(code(() => grant.rooted(step.path))).toBe(failed);
							if (failed === "ok") [grant, flat] = [grant.rooted(step.path), flat.rooted(step.path)];
						} else if (step.op === "rebase") {
							[grant, flat] = [grant.rebase(step.path), flat.rebase(step.path)];
						} else if (step.op === "insert") {
							const added = Prefix.parse(step.path);
							expect(grant.insert(added)).toBe(!flat.matches(step.path));
							flat = flat.union(new Flat([added]));
						} else {
							const [other, theirs] = place(step.members, step.root);
							if (step.op === "union") {
								[grant, flat] = [new Prefixes([...grant, ...other]), flat.union(theirs)];
							} else {
								expect(grant.covers(other)).toBe(flat.covers(theirs));
								expect(other.covers(grant)).toBe(theirs.covers(flat));
								expect(grant.equals(other)).toBe(flat.equals(theirs));
								expect(grant.intersect(other).equals(other.intersect(grant))).toBe(true);
								[grant, flat] = [grant.intersect(other), flat.intersect(theirs)];
							}
						}
						for (const path of paths) {
							expect(grant.matches(path), path).toBe(flat.matches(path));
							expect(grant.overlaps(path), path).toBe(flat.overlaps(path));
						}
						expect(grant.size).toBe(flat.members.length);
						expect(grant.equals(new Prefixes(flat.members))).toBe(true);
						// Otherwise read out of a copy, so the set goes on without its members spelled.
						const out = read ? grant : grant.rebase("");
						expect(out.toJSON()).toEqual(flat.members.map((member) => member.text));
					}
				},
			),
			{ numRuns: 1000 },
		);
	});
});

describe("parts", () => {
	test("splits only at an unescaped separator", () => {
		const cases: [string, string[]][] = [
			["", []],
			["a/b/c", ["a", "b", "c"]],
			["a\\/b", ["a\\/b"]],
			["a\\\\/b", ["a\\\\", "b"]],
			["a\\\\\\/b", ["a\\\\\\/b"]],
			["\\//\\/", ["\\/", "\\/"]],
			["/a//b/", ["", "a", "", "b", ""]],
		];
		for (const [path, want] of cases) expect(parts(path)).toEqual(want);
		expect(parts("a/b\\/c/d", 2)).toEqual(["a", "b\\/c"]);
	});

	test("rejoining the parts gives back the path", () => {
		let texts = [""];
		for (let n = 0; n < 7; n++) {
			texts = texts.flatMap((text) => ["a", "/", "\\"].map((c) => text + c));
			for (const text of texts) expect(parts(text).join("/")).toBe(text);
		}
	});

	test("escape and unescape are inverses", () => {
		for (const content of ["", "plain", "/", "\\", "a/\\b", "\\\\//", "café/"]) {
			const segment = Segments.escape(content);
			expect(parts(segment)).toHaveLength(content === "" ? 0 : 1);
			expect(Segments.unescape(segment)).toBe(content);
		}
		expect(Segments.escape("a/b\\c")).toBe("a\\/b\\\\c");
	});
});
