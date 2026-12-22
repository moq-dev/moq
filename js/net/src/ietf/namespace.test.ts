import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { ProtocolViolation } from "../error.ts";
import * as Path from "../path.ts";
import { Reader, Writer } from "../stream.ts";
import { decode, decodeTrack, encode, encodeTrack, fromTuple, reserved } from "./namespace.ts";
import { Version } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

test("reserved namespaces preserve tuple fields and draft boundaries", () => {
	for (const [fields, expected] of [
		[["."], true],
		[[".", "child"], true],
		[[".session"], true],
		[[".session", "extension"], true],
		[[".session/extension"], false],
		[[".application"], false],
		[[".sessionish"], false],
	] as [string[], boolean][]) {
		const path = fromTuple(fields);
		expect(reserved(path, Version.DRAFT_22)).toBe(expected);
		expect(reserved(path, Version.DRAFT_18)).toBe(false);
	}
});

test("separators and escapes count toward a path but not its tuple fields", async () => {
	const segments = Array(Path.MAX_PARTS - 1)
		.fill("a")
		.join("/");
	const deepest = Path.from(`${segments}/${"é".repeat(Path.MAX_BYTES / 2 - 31)}`);
	expect(await roundTrip((w) => encode(w, deepest), decode)).toBe(deepest);

	expect(fromTuple([`${"/".repeat(Path.MAX_BYTES / 2 - 1)}a`]).length).toBe(Path.MAX_BYTES - 1);
	expect(() => fromTuple([`${"/".repeat(Path.MAX_BYTES / 2)}a`])).toThrow(ProtocolViolation);
});

test("a full track name counts field bytes and is refused before writing", async () => {
	// 4095 path bytes holding 2048 field bytes.
	const namespace = Path.from(`${"\\/".repeat(Path.MAX_BYTES / 2 - 1)}a`);
	const name = "x".repeat(2048);
	expect(await roundTrip((w) => encodeTrack(w, namespace, name), decodeTrack)).toEqual({ namespace, name });
	await expect(roundTrip((w) => encodeTrack(w, namespace, `${name}x`), decodeTrack)).rejects.toThrow(
		"full track name exceeds",
	);
});

test("every path, `\\` and `/` included, returns from its namespace tuple unchanged", async () => {
	let texts = [""];
	for (let length = 1; length <= 8; length++) {
		texts = texts.flatMap((text) => ["a", "/", "\\"].map((c) => text + c));
		for (const text of texts) {
			let path: Path.Valid;
			try {
				path = Path.from(text);
			} catch {
				continue;
			}
			expect(await roundTrip((w) => encode(w, path), decode)).toBe(path);
		}
	}
});

test("a lone backslash in a field is escaped on the way in", () => {
	expect(fromTuple(["foo\\bar/baz", "qux"])).toBe(Path.from("foo\\\\bar\\/baz/qux"));
});

test("slashes at field boundaries", async () => {
	// A slash anywhere in a field escapes to content of one segment, never an empty one.
	for (const fields of [
		["/foo", "/bar"],
		["/foo", "b/ar", "/baz"],
	]) {
		expect(Path.parts(fromTuple(fields)).map(Path.unescape)).toEqual(fields);
	}
	expect(fromTuple(["/a/b", "c"])).toBe(Path.from("\\/a\\/b/c"));

	// TEMPORARY MIGRATION, delete at the next version cut and move these up: a field ending in a
	// slash, or holding `//`, spells a bare slash beside an escaped one, which the previous release
	// would trim or collapse into another path, so it is refused until it is gone.
	for (const fields of [["/foo", "bar/", "/baz/"], ["foo/", "bar"], ["/"], ["a//"], ["//", "/"]]) {
		expect(() => fromTuple(fields)).toThrow();
	}

	// A namespace of 32 fields stays 32 segments however many of them hold a slash.
	const path = fromTuple(Array.from({ length: Path.MAX_PARTS }, (_, i) => `${i}/${i}`));
	expect(Path.parts(path)).toHaveLength(Path.MAX_PARTS);
	expect(await roundTrip((w) => encode(w, path), decode)).toBe(path);
});

/** Write with `write`, then read the bytes back with `read`. */
async function roundTrip<T>(write: (w: Writer) => Promise<void>, read: (r: Reader) => Promise<T>): Promise<T> {
	const bytes: number[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({
			write: (chunk) => {
				bytes.push(...chunk);
			},
		}),
		Version.DRAFT_22,
	);
	try {
		await write(writer);
	} finally {
		await writer.close();
	}
	return read(new Reader(undefined, Uint8Array.from(bytes), Version.DRAFT_22));
}
