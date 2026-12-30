import { expect, spyOn, test } from "bun:test";
import * as Path from "./path.ts";

/** Brand a literal as a relative reference; the tests feed raw strings on purpose. */
const asRel = (s: string) => s as Path.Relative;

test("from refuses empty segments", () => {
	for (const raw of ["/foo", "foo/", "/foo/bar/", "foo//bar", "/", "//"]) {
		expect(() => Path.from(raw)).toThrow("empty segment");
		expect(() => Path.from("ok", raw)).toThrow("empty segment");
	}
	expect(Path.from("foo/bar")).toBe("foo/bar" as Path.Valid);
});

test("from refuses a backslash that escapes neither a backslash nor a slash", () => {
	for (const raw of ["\\", "a\\", "\\a", "a\\b", "a\\\\\\b", "a\\.b/c"]) {
		expect(() => Path.from(raw)).toThrow("escapes neither");
		expect(() => Path.normalizeRelative(raw)).toThrow("escapes neither");
	}
	// An escape takes exactly the byte after it, so runs of backslashes pair up.
	for (const raw of ["\\\\", "a\\/b", "\\/a", "a\\\\/b", "a\\\\\\/b"]) {
		expect(Path.from(raw)).toBe(raw as Path.Valid);
	}
	// A component ending in half an escape is refused even though the join would complete it.
	expect(() => Path.from("a\\", "b")).toThrow("escapes neither");
});

test("from refuses a lone surrogate, which UTF-8 would write as U+FFFD", () => {
	for (const raw of ["\uD800", "a\uDC00", "a/\uD800b", "\uDC00\uD800"]) {
		expect(() => Path.from(raw)).toThrow("lone surrogate");
		expect(() => Path.from("ok", raw)).toThrow("lone surrogate");
		expect(() => Path.decode(raw)).toThrow("lone surrogate");
		expect(Path.tryDecode(raw)).toBeUndefined();
		expect(() => Path.normalizeRelative(raw)).toThrow("lone surrogate");
	}
	// A pair is one scalar, U+10000, and U+FFFD itself is text like any other.
	for (const raw of ["\uD800\uDC00", "a/\uFFFD", "\uFEFFconcert"]) {
		expect(Path.from(raw)).toBe(raw as Path.Valid);
	}
});

test("an escaped slash is content, never a separator", () => {
	// It neither ends nor empties a segment, wherever it sits.
	for (const raw of ["\\/a", "\\/\\/a", "a/\\/b", "\\/", "a\\/", "a\\//b", "\\/\\/", "a/\\/", "\\//a"]) {
		expect(Path.from(raw)).toBe(raw as Path.Valid);
		expect(Path.parts(Path.from(raw)).includes("")).toBe(false);
	}
	// A bare one beside it still does.
	for (const raw of ["a\\///b", "/\\/", "\\//", "a\\\\/", "\\\\//a"]) {
		expect(() => Path.from(raw)).toThrow("empty segment");
	}

	const path = Path.from("room/a\\/b/.c\\/d");
	expect(Path.parts(path)).toEqual(["room", "a\\/b", ".c\\/d"]);
	expect(Path.parts(path).map(Path.unescape)).toEqual(["room", "a/b", ".c/d"]);
	expect(Path.hasPrefix(Path.from("room/a\\/b"), path)).toBe(true);
	expect(Path.hasPrefix(Path.from("room/a"), path)).toBe(false);
	expect(Path.stripPrefix(Path.from("room/a\\/b"), path)).toBe(Path.from(".c\\/d"));
	expect(Path.head(path, 2)).toBe(Path.from("room/a\\/b"));
	expect(Path.head(path, 4)).toBeUndefined();

	// Nor does it count against the limit.
	const deep = Array.from({ length: Path.MAX_PARTS }, (_, i) => `${i}\\/${i}`).join("/");
	expect(Path.parts(Path.from(deep))).toHaveLength(Path.MAX_PARTS);
	expect(Path.decode(deep)).toBe(deep as Path.Valid);
	expect(() => Path.decode(`${deep}/a`)).toThrow("parts");
});

// TEMPORARY MIGRATION, delete at the 0.24 version cut (see `Path.check`).
test("a path 0.22 refuses decodes but is never sent", () => {
	const deep = Array.from({ length: Path.MAX_PARTS }, (_, i) => `${i}\\/${i}`).join("/");
	for (const raw of ["\\/", "a\\/", "a\\//b", "\\/\\/", "a/\\/", "\\//a", deep]) {
		expect(Path.decode(raw)).toBe(raw as Path.Valid);
		expect(Path.tryDecode(raw)).toBe(raw as Path.Valid);
		expect(Path.check(raw as Path.Valid)).toBeDefined();
		expect(() => Path.encode(raw as Path.Valid)).toThrow();
	}
	// An escape 0.22 reads as this release does is sent, up to its count of 32.
	const most = `${"a\\/b/".repeat(15)}a\\/b`;
	for (const raw of ["", "a", "\\/a", "\\/\\/a", "a/\\/b", "a\\\\/b", most]) {
		expect(Path.encode(Path.from(raw))).toBe(raw as Path.Valid);
	}
	expect(() => Path.encode(Path.from(`${most}/c`))).toThrow("0.22");
});

test("resolve walks whole escaped segments", () => {
	// `a\/b` is one segment, so `..` pops all of it.
	const base = Path.from("a\\/b/c/d");
	expect(Path.resolve(base, asRel(".."))).toBe(Path.from("a\\/b"));
	expect(Path.tryResolve(base, asRel("../.."))).toBe(Path.empty());
	expect(Path.tryResolve(base, asRel("../../.."))).toBeUndefined();
	expect(Path.resolve(base, asRel("x\\/y"))).toBe(Path.from("a\\/b/c/x\\/y"));

	const target = Path.from("a\\/b/e\\/f");
	const rel = Path.relative(target, base);
	expect(rel).toBe(asRel("../e\\/f"));
	expect(Path.resolve(base, rel as Path.Relative)).toBe(target);
});

test("from treats the empty path as the root", () => {
	expect(Path.from("")).toBe(Path.empty());
	expect(Path.from()).toBe(Path.empty());
});

test("hasPrefix matches exact paths", () => {
	const path = Path.from("foo/bar");
	expect(Path.hasPrefix(Path.from("foo/bar"), path)).toBe(true);
});

test("hasPrefix matches proper prefixes", () => {
	const path = Path.from("foo/bar/baz");
	expect(Path.hasPrefix(Path.from("foo"), path)).toBe(true);
	expect(Path.hasPrefix(Path.from("foo/bar"), path)).toBe(true);
});

test("hasPrefix does not match partial segment prefixes", () => {
	const path = Path.from("foobar");
	expect(Path.hasPrefix(Path.from("foo"), path)).toBe(false);

	const path2 = Path.from("foo/bar");
	expect(Path.hasPrefix(Path.from("fo"), path2)).toBe(false);
});

test("hasPrefix handles empty prefix", () => {
	const path = Path.from("foo/bar");
	expect(Path.hasPrefix(Path.empty(), path)).toBe(true);
});

test("stripPrefix strips valid prefixes", () => {
	const path = Path.from("foo/bar/baz");

	const suffix1 = Path.stripPrefix(Path.from("foo"), path);
	expect(suffix1).toBe("bar/baz" as Path.Valid);

	const suffix2 = Path.stripPrefix(Path.from("foo/bar"), path);
	expect(suffix2).toBe("baz" as Path.Valid);

	const suffix3 = Path.stripPrefix(Path.from("foo/bar/baz"), path);
	expect(suffix3).toBe("" as Path.Valid);
});

test("stripPrefix returns null for invalid prefixes", () => {
	const path = Path.from("foo/bar");
	expect(Path.stripPrefix(Path.from("notfound"), path)).toBe(null);
	expect(Path.stripPrefix(Path.from("fo"), path)).toBe(null);
});

test("stripPrefix handles empty prefix", () => {
	const path = Path.from("foo/bar");
	const result = Path.stripPrefix(Path.empty(), path);
	expect(result).toBe("foo/bar" as Path.Valid);
});

test("stripPrefix accepts Path identities", () => {
	const path = Path.from("foo/bar/baz");
	const prefix = Path.from("foo/bar");
	const result = Path.stripPrefix(prefix, path);
	expect(result).toBe("baz" as Path.Valid);
});

// Every ordered pair of the shared fixture that `Path.from` accepts.
test("stripPrefix matches the Rust parity fixture", async () => {
	const cases: [string, string[]][] = await Bun.file(
		new URL("../../../rs/moq-auth/tests/path-parts.json", import.meta.url),
	).json();
	const valid = cases.flatMap(([raw, parts]) => {
		const path = Path.tryDecode(raw);
		return path === undefined ? [] : [{ path, parts }];
	});
	expect(valid).not.toBeEmpty();
	for (const { path, parts } of valid) {
		for (const { path: prefix, parts: prefixParts } of valid) {
			const matches = prefixParts.every((part, i) => part === parts[i]);
			const want = matches ? Path.from(parts.slice(prefixParts.length).join("/")) : null;
			expect(Path.stripPrefix(prefix, path), JSON.stringify({ path, prefix })).toBe(want);
		}
	}
});

test("join paths with slashes", () => {
	const base = Path.from("foo");
	const joined = Path.join(base, Path.from("bar"));
	expect(joined).toBe("foo/bar" as Path.Valid);
});

test("join handles empty base", () => {
	const base = Path.empty();
	const joined = Path.join(base, Path.from("bar"));
	expect(joined).toBe("bar" as Path.Valid);
});

test("join handles empty suffix", () => {
	const base = Path.from("foo");
	const joined = Path.join(base, Path.empty());
	expect(joined).toBe("foo" as Path.Valid);
});

test("join accepts Path identities", () => {
	const base = Path.from("foo");
	const suffix = Path.from("bar");
	const joined = Path.join(base, suffix);
	expect(joined).toBe("foo/bar" as Path.Valid);
});

test("join handles multiple joins", () => {
	const path = Path.join(
		Path.join(Path.join(Path.from("api"), Path.from("v1")), Path.from("users")),
		Path.from("123"),
	);
	expect(path).toBe("api/v1/users/123" as Path.Valid);
});

test("handles special characters", () => {
	const path = Path.from("foo-bar_baz.txt");
	expect(path).toBe("foo-bar_baz.txt" as Path.Valid);
	expect(Path.hasPrefix(Path.from("foo-bar"), path)).toBe(false);
	expect(Path.hasPrefix(Path.from("foo-bar_baz.txt"), path)).toBe(true);
});

test("from accepts multiple arguments", () => {
	expect(Path.from("foo", "bar", "baz")).toBe("foo/bar/baz" as Path.Valid);
	expect(Path.from("api", "v1", "users")).toBe("api/v1/users" as Path.Valid);
});

test("from handles empty strings in arguments", () => {
	expect(Path.from("foo", "", "bar")).toBe("foo/bar" as Path.Valid);
	expect(Path.from("", "foo", "bar", "")).toBe("foo/bar" as Path.Valid);
});

test("resolve replaces the base name", () => {
	expect(Path.resolve(Path.from("a/b"), asRel("c"))).toBe(Path.from("a/c"));
	expect(Path.resolve(Path.from("a/b"), asRel("c/d"))).toBe(Path.from("a/c/d"));
	expect(Path.resolve(Path.from("foo.hang/catalog.pro"), asRel("./transcode.pro"))).toBe(
		Path.from("foo.hang/transcode.pro"),
	);
});

test("resolve with empty rel returns base", () => {
	expect(Path.resolve(Path.from("a/b"), asRel(""))).toBe(Path.from("a/b"));
});

test("resolve single dotdot pops one segment", () => {
	expect(Path.resolve(Path.from("a/b/c"), asRel("../d"))).toBe(Path.from("a/d"));
	expect(Path.resolve(Path.from("a/b/c"), asRel(".."))).toBe(Path.from("a"));
});

test("resolve multiple dotdot pops multiple segments", () => {
	expect(Path.resolve(Path.from("a/b/c"), asRel("../../x"))).toBe(Path.from("x"));
	expect(Path.resolve(Path.from("a/b/c"), asRel("../../../x"))).toBe(Path.from("x"));
});

test("resolve excess dotdot clamps at empty", () => {
	expect(Path.resolve(Path.from("a"), asRel("../../../foo"))).toBe(Path.from("foo"));
	expect(Path.resolve(Path.from("a"), asRel(".."))).toBe(Path.from(""));
});

test("relative inverts resolve", () => {
	// Nested under the base: the base's own last segment is replaced, so it repeats.
	expect(Path.relative(Path.from("foo/bar/baz"), Path.from("foo/bar"))).toBe(asRel("bar/baz"));
	// Sibling.
	expect(Path.relative(Path.from("foo/baz"), Path.from("foo/bar"))).toBe(asRel("baz"));
	// Different subtree.
	expect(Path.relative(Path.from("foo/baz/bar"), Path.from("foo/bar/baz"))).toBe(asRel("../baz/bar"));
	// The base's parent, which only `.` can name.
	expect(Path.relative(Path.from("a/b"), Path.from("a/b/transcode.hang"))).toBe(asRel("."));
	expect(Path.relative(Path.from("a/b"), Path.from("a/b/one/two/transcode.hang"))).toBe(asRel("../.."));
	// Roots.
	expect(Path.relative(Path.from("foo/bar"), Path.empty())).toBe(asRel("foo/bar"));
	expect(Path.relative(Path.empty(), Path.from("foo"))).toBe(asRel("."));
	// The base itself, which only the empty reference names.
	expect(Path.relative(Path.from("a/b"), Path.from("a/b"))).toBe(asRel(""));
	expect(Path.relative(Path.empty(), Path.empty())).toBe(asRel(""));
});

test("relative rejects unnameable targets", () => {
	// A segment literally named `.` or `..` is a legal path component, but resolution
	// would walk on it instead of naming it.
	expect(Path.relative(Path.from("a/../b"), Path.empty())).toBeUndefined();
	expect(Path.relative(Path.from("x/./y"), Path.from("x/z"))).toBeUndefined();
	expect(Path.relative(Path.from("a/.."), Path.from("a/b"))).toBeUndefined();

	// A base is always nameable by itself, however its last segment is spelled.
	expect(Path.relative(Path.from("a/.."), Path.from("a/.."))).toBe(asRel(""));

	// Dot segments inside the shared prefix are never emitted, so they are fine.
	const rel = Path.relative(Path.from("a/../b/x"), Path.from("a/../b/c"));
	expect(rel).toBe(asRel("x"));
	expect(Path.resolve(Path.from("a/../b/c"), rel as Path.Relative)).toBe(Path.from("a/../b/x"));
});

test("relative round trips through resolve", () => {
	const paths = ["", "a", "b", "a/b", "a/c", "a/b/c", "a/b/c/d", "x/y/z", "a/../b", "a/./b", "a/..", "a/."].map((p) =>
		Path.from(p),
	);

	for (const base of paths) {
		for (const target of paths) {
			const rel = Path.relative(target, base);
			if (rel === undefined) {
				// Only an unnameable target may be refused, and never the base itself.
				expect(target !== base && target.split("/").some((part) => part === "." || part === "..")).toBe(true);
				continue;
			}

			expect(Path.resolve(base, rel)).toBe(target);
			// The reference is derived from a real target, so it never escapes the root.
			expect(Path.tryResolve(base, rel)).toBe(target);
		}
	}
});

test("resolve with empty base", () => {
	expect(Path.resolve(Path.empty(), asRel("foo"))).toBe(Path.from("foo"));
	expect(Path.resolve(Path.empty(), asRel(".."))).toBe(Path.from(""));
});

test("resolve dot names the base parent", () => {
	expect(Path.resolve(Path.from("a/b"), asRel("."))).toBe(Path.from("a"));
	expect(Path.resolve(Path.from("a/b"), asRel("./c"))).toBe(Path.from("a/c"));
	expect(Path.resolve(Path.from("a/b"), asRel("./../c"))).toBe(Path.from("c"));
	expect(Path.resolve(Path.from("a/b"), asRel("foo/./bar"))).toBe(Path.from("a/foo/bar"));
});

test("resolve self-reference via sibling name equals base", () => {
	expect(Path.resolve(Path.from("a/b"), asRel("./b"))).toBe(Path.from("a/b"));
});

test("tryResolve distinguishes the root from an escape", () => {
	expect(Path.tryResolve(Path.from("top"), asRel("."))).toBe(Path.empty());
	expect(Path.tryResolve(Path.from("top"), asRel(".."))).toBeUndefined();
	expect(Path.tryResolve(Path.from("a/b"), asRel(".."))).toBe(Path.empty());
	expect(Path.tryResolve(Path.from("a/b"), asRel("../.."))).toBeUndefined();
});

test("normalizeRelative preserves an all-dot reference", () => {
	expect(Path.normalizeRelative("")).toBe(asRel(""));
	expect(Path.normalizeRelative(".")).toBe(asRel("."));
	expect(Path.normalizeRelative("./.")).toBe(asRel("."));
	expect(Path.normalizeRelative("./foo")).toBe(asRel("foo"));
	expect(Path.normalizeRelative("foo/./bar")).toBe(asRel("foo/bar"));
	expect(Path.normalizeRelative("../foo")).toBe(asRel("../foo"));
	// A `.` after an escaped `/` is inside its segment, not one of its own.
	expect(Path.normalizeRelative("a\\/.")).toBe(asRel("a\\/."));
	expect(Path.normalizeRelative("./a\\/.")).toBe(asRel("a\\/."));
	expect(Path.normalizeRelative("a\\\\/.")).toBe(asRel("a\\\\"));
});

test("normalizeRelative refuses empty segments", () => {
	for (const raw of ["/", "/foo", "foo/", "./", "foo//bar", "./foo/", "../"]) {
		expect(() => Path.normalizeRelative(raw)).toThrow("empty segment");
	}
});

// Replays `rs/kixel-net/fixtures/relative-path.json`, which kixel-net's `Relative::new` replays
// too, so Rust and JS agree on normalization and raw MAX_BYTES bounds.
const relativeCases = (await Bun.file(
	new URL("../../../rs/kixel-net/fixtures/relative-path.json", import.meta.url),
).json()) as {
	name: string;
	raw: string;
	normalized: string | null;
}[];

test("normalizeRelative matches Rust parity fixtures", () => {
	for (const { name, raw, normalized } of relativeCases) {
		if (normalized === null) {
			expect(() => Path.normalizeRelative(raw), name).toThrow();
		} else {
			expect(Path.normalizeRelative(raw), name).toBe(asRel(normalized));
		}
	}
});

test("relative returns undefined when the reference exceeds MAX_BYTES", () => {
	const base = Path.from("a/b/c");
	const target = Path.from("z".repeat(Path.MAX_BYTES));
	expect(Path.relative(target, base)).toBeUndefined();
});

test("parts splits a path into its components", () => {
	expect(Path.parts(Path.from(""))).toEqual([]);
	expect(Path.parts(Path.from("foo"))).toEqual(["foo"]);
	expect(Path.parts(Path.from("foo/bar"))).toEqual(["foo", "bar"]);
});

test("decode enforces the max part count", () => {
	const atLimit = Array.from({ length: Path.MAX_PARTS }, (_, i) => `${i}`).join("/");
	expect(Path.decode(atLimit)).toBe(atLimit as Path.Valid);
	expect(() => Path.decode(`${atLimit}/extra`)).toThrow();
});

test("decode never allocates per slash of a hostile path", () => {
	// Splitting a path would hold one entry per slash, so decode must count separators and stop at
	// the limit instead, even for the most slashes MAX_BYTES admits.
	const slashes = "/".repeat(Path.MAX_BYTES);
	const parts = `${"a/".repeat(Path.MAX_BYTES / 2 - 1)}a`;
	const split = spyOn(String.prototype, "split");
	const indexOf = spyOn(String.prototype, "indexOf");
	try {
		expect(() => Path.decode(slashes)).toThrow("parts");
		indexOf.mockClear();
		let error: unknown;
		try {
			Path.decode(parts);
		} catch (e) {
			error = e;
		}
		const scans = indexOf.mock.calls.length;
		expect(error).toBeInstanceOf(Error);
		expect(split).not.toHaveBeenCalled();
		// The scan stops at the limit rather than walking the whole input.
		expect(scans).toBeLessThanOrEqual(Path.MAX_PARTS + 1);
	} finally {
		split.mockRestore();
		indexOf.mockRestore();
	}
});

test("encode enforces the max part count", () => {
	const atLimit = Array.from({ length: Path.MAX_PARTS }, (_, i) => `${i}`).join("/") as Path.Valid;
	expect(Path.encode(atLimit)).toBe(atLimit);
	expect(() => Path.encode(`${atLimit}/extra` as Path.Valid)).toThrow();
});

test("encode and decode enforce the max byte length in UTF-8", () => {
	const atLimit = "a".repeat(Path.MAX_BYTES) as Path.Valid;
	expect(Path.encode(atLimit)).toBe(atLimit);
	expect(Path.decode(atLimit)).toBe(atLimit);
	expect(() => Path.encode(`${atLimit}b` as Path.Valid)).toThrow();
	expect(() => Path.decode(`${atLimit}b`)).toThrow();

	// One UTF-16 unit of "é" is two UTF-8 bytes, so half as many units reach the limit.
	const wide = "é".repeat(Math.floor(Path.MAX_BYTES / 2)) as Path.Valid;
	expect(Path.encode(wide)).toBe(wide);
	expect(() => Path.encode(`${wide}é` as Path.Valid)).toThrow();
	expect(() => Path.decode(`${wide}é`)).toThrow();
});

test("every resolved path keeps the segment and byte limits", () => {
	const segments = (n: number) => Array(n).fill("a").join("/");
	const deepest = Path.from(segments(Path.MAX_PARTS));
	expect(() => Path.from(segments(Path.MAX_PARTS + 1))).toThrow();
	expect(() => Path.from(segments(Path.MAX_PARTS), "a")).toThrow();
	expect(() => Path.from("a".repeat(Path.MAX_BYTES + 1))).toThrow();

	// Joins and resolution can outgrow both sides.
	const half = Path.from(segments(Path.MAX_PARTS / 2));
	expect(Path.join(half, half)).toBe(Path.from(segments(Path.MAX_PARTS)));
	expect(() => Path.join(half, deepest)).toThrow();
	expect(Path.tryJoin(half, deepest)).toBeUndefined();
	expect(Path.tryJoin(half, half)).toBe(Path.join(half, half));
	expect(() => Path.resolve(deepest, Path.normalizeRelative("b/c"))).toThrow();
	expect(Path.tryResolve(deepest, Path.normalizeRelative("b/c"))).toBeUndefined();

	// A reference between two 18-part paths walks up and down past the limit; only the path it
	// resolves to is bounded.
	const from = Path.from(`${segments(17)}/x`);
	const to = Path.from(Array(18).fill("b").join("/"));
	const rel = Path.relative(to, from);
	if (rel === undefined) throw new Error("a reference between valid paths");
	expect(rel.split("/").length).toBeGreaterThan(Path.MAX_PARTS);
	expect(Path.normalizeRelative(rel)).toBe(rel);
	expect(Path.resolve(from, rel)).toBe(to);
});
