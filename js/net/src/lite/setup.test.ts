import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { ProtocolViolation } from "../error.ts";
import { toHop } from "../hop.ts";
import { encodeVarint, Reader, Writer } from "../stream.ts";
import * as Varint from "../varint.ts";
import { ProbeLevel, Role, Setup } from "./setup.ts";
import { Version } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

// Parameter ids, duplicated from setup.ts so a typo there fails a test rather than
// silently agreeing with itself.
const PARAM_PROBE = 0x1n;
const PARAM_PATH = 0x2n;
const PARAM_ROLE = 0x3n;
const PARAM_COST = 0x4n;
const PARAM_HOP = 0x5n;
const PARAM_IMPLEMENTATION = 0x6n;

function concat(chunks: Uint8Array[]): Uint8Array {
	const total = chunks.reduce((sum, c) => sum + c.byteLength, 0);
	const out = new Uint8Array(total);
	let offset = 0;
	for (const c of chunks) {
		out.set(c, offset);
		offset += c.byteLength;
	}
	return out;
}

async function bytes(f: (w: Writer) => Promise<void>, version: Version): Promise<Uint8Array> {
	const written: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void written.push(new Uint8Array(chunk)) }),
		version,
	);
	await f(writer);
	writer.close();
	await writer.closed;
	return concat(written);
}

async function roundTrip(msg: Setup, version: Version = Version.DRAFT_05): Promise<Setup> {
	const reader = new Reader(undefined, await bytes((w) => msg.encode(w, version), version), version);
	const got = await Setup.decode(reader, version);
	expect(await reader.done()).toBe(true);
	return got;
}

// Hand-frame a SETUP carrying a single raw parameter, so we can feed the decoder values
// our own encoder would never produce (unknown levels, empty paths).
async function decodeParams(entries: [bigint, Uint8Array][], version: Version = Version.DRAFT_05): Promise<Setup> {
	const body = await bytes(async (w) => {
		await w.u53(entries.length);
		for (const [id, value] of entries) {
			await w.u62(id);
			await w.u53(value.byteLength);
			if (value.byteLength > 0) await w.write(value);
		}
	}, version);
	const framed = await bytes(async (w) => {
		await w.u53(body.byteLength);
		await w.write(body);
	}, version);
	return Setup.decode(new Reader(undefined, framed, version), version);
}

async function decodeParam(id: bigint, value: Uint8Array, version: Version = Version.DRAFT_05): Promise<Setup> {
	return decodeParams([[id, value]], version);
}

test("empty SETUP round-trips on draft-05", async () => {
	const got = await roundTrip(new Setup());
	expect(got.probe).toBe(ProbeLevel.None);
	expect(got.path).toBeUndefined();
	expect(got.role).toBe(Role.Both);
	expect(got.implementation).toBeUndefined();
});

test("each probe level round-trips on draft-05", async () => {
	for (const probe of [ProbeLevel.None, ProbeLevel.Report, ProbeLevel.Increase]) {
		const got = await roundTrip(new Setup({ probe }));
		expect(got.probe).toBe(probe);
		expect(got.path).toBeUndefined();
	}
});

test("SETUP with path round-trips on draft-05", async () => {
	const got = await roundTrip(new Setup({ probe: ProbeLevel.Report, path: "/room/123" }));
	expect(got.probe).toBe(ProbeLevel.Report);
	expect(got.path).toBe("/room/123");
});

test("each role round-trips on draft-05", async () => {
	for (const role of [Role.Both, Role.Publisher, Role.Subscriber]) {
		const got = await roundTrip(new Setup({ role }));
		expect(got.role).toBe(role);
	}
});

test("SETUP carries role alongside probe and path", async () => {
	const got = await roundTrip(new Setup({ probe: ProbeLevel.Increase, path: "/room/123", role: Role.Publisher }));
	expect(got.probe).toBe(ProbeLevel.Increase);
	expect(got.path).toBe("/room/123");
	expect(got.role).toBe(Role.Publisher);
});

test("Both is the wire default, so it is omitted rather than encoded", async () => {
	// Both must be the absence of the parameter, so a server that predates it decodes a
	// Both client back to Both. Assert the empty bag directly: comparing against another
	// default-constructed Setup would agree with itself even if we encoded Both.
	const both = await bytes((w) => new Setup({ role: Role.Both }).encode(w, Version.DRAFT_05), Version.DRAFT_05);
	const emptyBag = await bytes(async (w) => {
		await w.u53(1); // Message size prefix: one byte of body follows
		await w.u53(0); // parameter count
	}, Version.DRAFT_05);
	expect(both).toEqual(emptyBag);

	// A directional role is still encoded, so the check above can actually fail.
	const publisher = await bytes(
		(w) => new Setup({ role: Role.Publisher }).encode(w, Version.DRAFT_05),
		Version.DRAFT_05,
	);
	expect(publisher.byteLength).toBeGreaterThan(both.byteLength);
});

test("unknown role falls back to Both", async () => {
	// Hand-frame a SETUP carrying an unrecognized role (99). The draft requires a receiver
	// that doesn't know the value to treat it as Both, so a newer client can't break us.
	const got = await decodeParam(PARAM_ROLE, Varint.encode(99));
	expect(got.role).toBe(Role.Both);
});

test("role 0 decodes as Both", async () => {
	const got = await decodeParam(PARAM_ROLE, Varint.encode(0));
	expect(got.role).toBe(Role.Both);
});

test("unknown probe level saturates to Increase", async () => {
	const got = await decodeParam(PARAM_PROBE, Varint.encode(99));
	expect(got.probe).toBe(ProbeLevel.Increase);
});

test("SETUP with hop round-trips", async () => {
	const hop = toHop(42n);
	const got = await roundTrip(new Setup({ hop }));
	expect(got.hop).toBe(hop);
});

test("hop 0 decodes as absent", async () => {
	// 0 carries no identity (it cannot be excluded), so it decodes as undefined.
	const got = await decodeParam(PARAM_HOP, Varint.encode(0));
	expect(got.hop).toBeUndefined();
});

// An endpoint declares no Node ID, so it sends none, and reads a peer's only to check its form:
// a non-zero Node ID, then its Marked.
test("lite-07 SETUP sends no Node ID and checks the one it is sent", async () => {
	const v = Version.DRAFT_07;
	const sent = await roundTrip(new Setup({ hop: toHop(7n) }), v);
	expect(sent.hop).toBeUndefined();

	const node = (id: bigint, marked?: number) =>
		concat([encodeVarint(id, v), ...(marked === undefined ? [] : [new Uint8Array([marked])])]);
	expect((await decodeParam(PARAM_HOP, node(7n, 0), v)).hop).toBeUndefined();
	await expect(decodeParam(PARAM_HOP, node(0n, 0), v)).rejects.toThrow();
	await expect(decodeParam(PARAM_HOP, node(7n), v)).rejects.toThrow();
	// A session's node is never a marked identity.
	await expect(decodeParam(PARAM_HOP, node(7n, 1), v)).rejects.toThrow();
	await expect(decodeParam(PARAM_HOP, concat([node(7n, 0), new Uint8Array([0])]), v)).rejects.toThrow();
});

test("lite-07 SETUP refuses a zero link cost, which older versions ignore", async () => {
	const cost = (value: bigint, v: Version) => decodeParam(PARAM_COST, encodeVarint(value, v), v);
	await expect(cost(0n, Version.DRAFT_07)).rejects.toThrow(ProtocolViolation);
	await cost(5n, Version.DRAFT_07);
	await cost(0n, Version.DRAFT_06);
});

test("SETUP with implementation round-trips", async () => {
	const got = await roundTrip(new Setup({ implementation: "moq-ffi/0.4.12 moq-net-rs/0.3.10" }), Version.DRAFT_07);
	expect(got.implementation).toBe("moq-ffi/0.4.12 moq-net-rs/0.3.10");
});

test("an empty implementation is omitted rather than encoded", async () => {
	const empty = await bytes((w) => new Setup({ implementation: "" }).encode(w, Version.DRAFT_05), Version.DRAFT_05);
	const none = await bytes((w) => new Setup().encode(w, Version.DRAFT_05), Version.DRAFT_05);
	expect(empty).toEqual(none);
});

test("SETUP rejects an implementation with malformed UTF-8", async () => {
	expect(
		(await decodeParam(PARAM_IMPLEMENTATION, new TextEncoder().encode("x/1"), Version.DRAFT_07)).implementation,
	).toBe("x/1");
	await expect(decodeParam(PARAM_IMPLEMENTATION, new Uint8Array([0xc3, 0x28]), Version.DRAFT_07)).rejects.toThrow();
});

test("SETUP is rejected before draft-05", async () => {
	await expect(bytes((w) => new Setup().encode(w, Version.DRAFT_04), Version.DRAFT_04)).rejects.toThrow();
});

test("SETUP decode is rejected before draft-05", async () => {
	const framed = await bytes((w) => new Setup().encode(w, Version.DRAFT_05), Version.DRAFT_05);
	await expect(Setup.decode(new Reader(undefined, framed, Version.DRAFT_04), Version.DRAFT_04)).rejects.toThrow();
});

test("empty path decodes as the root", async () => {
	// Valid on the wire and equivalent to omitting the parameter.
	const got = await decodeParam(PARAM_PATH, new Uint8Array());
	expect(got.path).toBe("");
});

test("SETUP rejects a path with malformed UTF-8", async () => {
	await expect(decodeParam(PARAM_PATH, new Uint8Array([0xc3, 0x28]))).rejects.toThrow();
});

// Mirrors the Rust `setup_request_target_syntax`.
test("SETUP path decodes only an RFC 3986 request target", async () => {
	const decode = (path: string) => decodeParam(PARAM_PATH, new TextEncoder().encode(path), Version.DRAFT_07);
	for (const valid of [
		"",
		"?a",
		"?a:b",
		"/room:1",
		"/a:b@c/!$&'()*+,;=~%20?x=/??%af",
		"room",
		"room/a:b",
		"room/live?auth=a",
	]) {
		expect((await decode(valid)).path).toBe(valid);
	}
	for (const invalid of [
		"/#frag",
		"/a b",
		"/%fa%",
		"/%aZ",
		"/a?x=[",
		"/é",
		"https://host",
		"room:1",
		"/a\\b",
		"a\nb",
		"/a\n",
	]) {
		await expect(decode(invalid)).rejects.toThrow(ProtocolViolation);
	}
});

test("SETUP encode stops at the 65,535-byte receive limit", async () => {
	// Count, id, and a 4-byte length varint precede the path.
	const atLimit = 65_535 - 6;
	const msg = new Setup({ path: "a".repeat(atLimit) });
	expect((await roundTrip(msg)).path).toBe(msg.path);

	const over = new Setup({ path: "a".repeat(atLimit + 1) });
	await expect(bytes((w) => over.encode(w, Version.DRAFT_05), Version.DRAFT_05)).rejects.toThrow("too large");
});

test("SETUP decode refuses an oversized length before reading the body", async () => {
	// Only the prefix is present, so reading the body would fail with a different error.
	const prefix = await bytes((w) => w.u53(65_536), Version.DRAFT_05);
	await expect(Setup.decode(new Reader(undefined, prefix, Version.DRAFT_05), Version.DRAFT_05)).rejects.toThrow(
		"too large",
	);
});

const PARAM_TOKEN = 0x7;

test("SETUP token round-trips on lite-07 only", async () => {
	const msg = new Setup({ token: new TextEncoder().encode("jwt") });
	const wire = await bytes((w) => msg.encode(w, Version.DRAFT_07), Version.DRAFT_07);
	// Length, one parameter, its id, then the token's length and bytes.
	expect([...wire]).toEqual([0x06, 0x01, PARAM_TOKEN, 0x03, 0x6a, 0x77, 0x74]);
	const got = await Setup.decode(new Reader(undefined, wire, Version.DRAFT_07), Version.DRAFT_07);
	expect(new TextDecoder().decode(got.token)).toBe("jwt");

	await expect(bytes((w) => msg.encode(w, Version.DRAFT_06), Version.DRAFT_06)).rejects.toThrow();
	// An older version ignores the parameter like any unknown one.
	const older = await Setup.decode(new Reader(undefined, wire, Version.DRAFT_06), Version.DRAFT_06);
	expect(older.token).toBeUndefined();
});

test("SETUP refuses an empty token", async () => {
	const empty = new Setup({ token: new Uint8Array() });
	await expect(bytes((w) => empty.encode(w, Version.DRAFT_07), Version.DRAFT_07)).rejects.toThrow();
	const wire = new Uint8Array([0x03, 0x01, PARAM_TOKEN, 0x00]);
	await expect(Setup.decode(new Reader(undefined, wire, Version.DRAFT_07), Version.DRAFT_07)).rejects.toThrow();
});

test("SETUP carries no Hop ID on lite-07, and reads past a peer's Node ID", async () => {
	const msg = new Setup({ hop: toHop(7n) });
	// An endpoint forwards nothing, so it declares no Node ID.
	expect([...(await bytes((w) => msg.encode(w, Version.DRAFT_07), Version.DRAFT_07))]).toEqual([0x01, 0x00]);
	// A forwarding peer's Node ID and Marked.
	expect((await decodeParam(0x5n, new Uint8Array([7, 0]), Version.DRAFT_07)).hop).toBeUndefined();
	// A Node ID of 0 names nobody, Marked must follow it, a session's node is never marked, and
	// nothing may follow that.
	for (const value of [[0, 0], [7], [7, 1], [7, 2], [7, 0, 1]]) {
		await expect(decodeParam(0x5n, new Uint8Array(value), Version.DRAFT_07)).rejects.toThrow();
	}
});

test("older SETUP versions ignore the unknown Implementation parameter before parsing it", async () => {
	for (const version of [Version.DRAFT_05, Version.DRAFT_06]) {
		for (const value of [new TextEncoder().encode("x/1"), new Uint8Array([0xff])]) {
			expect((await decodeParam(PARAM_IMPLEMENTATION, value, version)).implementation).toBeUndefined();
		}
	}
});

test("SETUP parameter count is bounded by the message instead of a separate count cap", async () => {
	const entries: [bigint, Uint8Array][] = Array.from({ length: 1024 }, (_, n) => [BigInt(n + 100), new Uint8Array()]);
	await decodeParams(entries);
	entries.push(entries[0]);
	await expect(decodeParams(entries)).rejects.toThrow("duplicate parameter id");
});

test("track resync is an empty offer on lite-07", async () => {
	const version = Version.DRAFT_07;
	const msg = new Setup({ trackResync: true });
	expect([...(await bytes((w) => msg.encode(w, version), version))]).toEqual([3, 1, 8, 0]);
	expect((await roundTrip(msg, version)).trackResync).toBe(true);
	expect((await roundTrip(new Setup(), version)).trackResync).toBe(false);
	await expect(decodeParam(8n, new Uint8Array([1]), version)).rejects.toThrow();
	await expect(roundTrip(msg, Version.DRAFT_06)).rejects.toThrow();
});

test("handover is an empty offer on lite-07", async () => {
	const version = Version.DRAFT_07;
	const msg = new Setup({ handover: true });
	expect([...(await bytes((w) => msg.encode(w, version), version))]).toEqual([3, 1, 9, 0]);
	expect((await roundTrip(msg, version)).handover).toBe(true);
	expect((await roundTrip(new Setup(), version)).handover).toBe(false);
	await expect(decodeParam(9n, new Uint8Array([1]), version)).rejects.toThrow();
	expect((await decodeParam(9n, new Uint8Array([1]), Version.DRAFT_06)).handover).toBe(false);
	await expect(roundTrip(msg, Version.DRAFT_06)).rejects.toThrow();
});
