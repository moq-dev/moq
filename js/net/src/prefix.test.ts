import { describe, expect, test } from "bun:test";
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

	test("bounds the UTF-8 bytes, parsed or rooted", () => {
		for (const text of ["a".repeat(4096), "é".repeat(2048), "😀".repeat(1024), `${"€".repeat(1365)}a`]) {
			expect(Prefix.parse(text).text).toBe(text);
			expect(code(() => Prefix.parse(`${text}a`))).toBe("path");
			expect(code(() => Prefix.parse("a").rooted(text))).toBe("path");
			expect(Prefix.all().rooted(text).text).toBe(text);
		}
		// The separator counts too.
		const half = Prefix.parse("é".repeat(1024));
		expect(half.rooted("a".repeat(2047)).text.length).toBe(2047 + 1 + 1024);
		expect(code(() => half.rooted("a".repeat(2048)))).toBe("path");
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

	// Counted as listed, before reducing, so both languages refuse the same lists.
	test("parse bounds the prefixes listed", () => {
		const texts = (count: number) => Array.from({ length: count }, (_, i) => `a${i >> 1}`);
		expect(Prefixes.parse(texts(1024)).size).toBe(512);
		expect(() => Prefixes.parse(texts(1025))).toThrow("more than 1024 prefixes");
	});

	test("near-linear on a large grant", () => {
		// A member per path and a query per member: quadratic work would take seconds here.
		const n = 50_000;
		const build = (text: (i: number) => string) =>
			new Prefixes(Array.from({ length: n }, (_, i) => Prefix.parse(text(i))));
		const grant = build((i) => `room/${i}/cam`);
		const wider = build((i) => `room/${i}`);
		expect(grant.size).toBe(n);
		expect(wider.covers(grant)).toBe(true);
		expect(grant.covers(wider)).toBe(false);
		expect(wider.intersect(grant).size).toBe(n);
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

	// `kixel-net`, `moq-auth`, and `@moq/auth` replay this fixture too.
	test("splits the Rust parity fixture", async () => {
		const cases: [string, string[]][] = await Bun.file(
			new URL("../../../rs/moq-auth/tests/path-parts.json", import.meta.url),
		).json();
		expect(cases).not.toBeEmpty();
		for (const [path, want] of cases) expect(parts(path), path).toEqual(want);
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
