import { expect, test } from "bun:test";
import { runInNewContext } from "node:vm";
import { CatalogSchema, decode, encode } from "./catalog.ts";

// The limits every hang and MSF catalog implementation shares.
const LIMITS = await Bun.file(new URL("../../../rs/hang/fixtures/catalog-limits.json", import.meta.url)).json();

function encodeJson(value: unknown): Uint8Array {
	return new TextEncoder().encode(JSON.stringify(value));
}

function decodeJson(raw: Uint8Array): Record<string, unknown> {
	return JSON.parse(new TextDecoder().decode(raw));
}

test("preserves explicit catalog metadata and rejects negative timing", () => {
	const catalog = { tracks: [], generatedAt: 0, isComplete: false };
	expect(decode(encode(catalog))).toEqual(catalog);
	for (const field of ["jitter", "delay"]) {
		expect(() => encode({ tracks: [{ name: "v", packaging: "loc", [field]: -1 }] })).toThrow();
	}
});

test("rejects non-positive or non-finite framerates", () => {
	for (const framerate of [0, -1, Number.NaN, Number.POSITIVE_INFINITY]) {
		expect(() => encode({ tracks: [{ name: "v", packaging: "loc", framerate }] })).toThrow();
	}
});

test("decodes a draft-00 catalog with a numeric version", () => {
	// Example 1 from draft-ietf-moq-msf-00, trimmed. Numeric version plus unmodeled
	// fields such as targetLatency which must be ignored.
	const catalog = decode(
		encodeJson({
			version: 1,
			generatedAt: 1746104606044,
			tracks: [
				{
					name: "1080p-video",
					namespace: "conference.example.com/conference123/alice",
					packaging: "loc",
					isLive: true,
					targetLatency: 2000,
					role: "video",
					codec: "av01.0.08M.10.0.110.09",
					width: 1920,
					height: 1080,
					framerate: 30,
					bitrate: 1500000,
				},
			],
		}),
	);

	expect(catalog.tracks).toHaveLength(1);
	expect(catalog.tracks[0].codec).toBe("av01.0.08M.10.0.110.09");
});

test("decodes a draft-00 catalog whose timeline tracks omit isLive", () => {
	// Example 8 from draft-ietf-moq-msf-00: mediatimeline tracks omit isLive/role/codec.
	const catalog = decode(
		encodeJson({
			version: 1,
			tracks: [
				{
					name: "history",
					packaging: "mediatimeline",
					mimetype: "application/json",
					depends: ["1080p-video"],
				},
				{
					name: "1080p-video",
					packaging: "loc",
					isLive: true,
					role: "video",
					codec: "av01.0.08M.10.0.110.09",
				},
			],
		}),
	);

	expect(catalog.tracks).toHaveLength(2);
	expect(catalog.tracks[0].isLive).toBe(false);
	expect(catalog.tracks[0].packaging).toBe("mediatimeline");
});

test("decodes a draft-01 catalog with a string version", () => {
	const catalog = decode(
		encodeJson({
			version: "draft-01",
			tracks: [{ name: "audio", packaging: "loc", isLive: true, role: "audio", codec: "opus" }],
		}),
	);

	expect(catalog.tracks[0].role).toBe("audio");
});

test("resolves draft-01 initRef into inline initData", () => {
	const catalog = decode(
		encodeJson({
			version: "draft-01",
			initDataList: [{ id: "v0", type: "inline", data: "AQID" }],
			tracks: [
				{ name: "video0", packaging: "cmaf", isLive: true, role: "video", codec: "avc1.640028", initRef: "v0" },
			],
		}),
	);

	expect(catalog.tracks[0].initData).toBe("AQID");
});

// Mirrors the Rust side: a malformed initRef must not decode as a track with no init data.
function initRefCatalog(entry: { type: string; data: string }, track: Record<string, unknown>): Uint8Array {
	return encodeJson({
		version: "draft-01",
		initDataList: [{ id: "v0", ...entry }],
		tracks: [{ name: "video0", packaging: "cmaf", isLive: true, role: "video", codec: "avc1.640028", ...track }],
	});
}

test("rejects a dangling initRef", () => {
	const raw = initRefCatalog({ type: "inline", data: "AQID" }, { initRef: "missing" });
	expect(() => decode(raw)).toThrow(/missing initData/);
});

test("rejects an initRef to a non-inline entry", () => {
	const raw = initRefCatalog({ type: "url", data: "https://example.com/init" }, { initRef: "v0" });
	expect(() => decode(raw)).toThrow(/unsupported type/);
});

test("rejects inline initData that disagrees with its initRef", () => {
	const raw = initRefCatalog({ type: "inline", data: "AQID" }, { initData: "BAUG", initRef: "v0" });
	expect(() => decode(raw)).toThrow(/conflicting/);
});

test("accepts inline initData that matches its initRef", () => {
	const catalog = decode(initRefCatalog({ type: "inline", data: "AQID" }, { initData: "AQID", initRef: "v0" }));
	expect(catalog.tracks[0].initData).toBe("AQID");
});

test("rejects a duplicate initDataList id", () => {
	// Mirrors the Rust side: keeping either entry would let two readers disagree on init bytes.
	const raw = encodeJson({
		version: "draft-01",
		initDataList: [
			{ id: "v", type: "inline", data: "AQID" },
			{ id: "v", type: "inline", data: "BAUG" },
		],
		tracks: [
			{ name: "video0", packaging: "cmaf", isLive: true, role: "video", codec: "avc1.640028", initRef: "v" },
		],
	});

	expect(() => decode(raw)).toThrow(/duplicate initData/);
});

test("rejects an unsupported numeric version", () => {
	// Mirrors the Rust side: any number other than 1 is rejected.
	expect(() => decode(encodeJson({ version: 2, tracks: [] }))).toThrow();
});

test("encode hoists and dedups init data, then round-trips", () => {
	const catalog = {
		tracks: [
			{ name: "a", packaging: "cmaf", isLive: true, role: "video", codec: "avc1.640028", initData: "AQID" },
			{ name: "b", packaging: "cmaf", isLive: true, role: "video", codec: "avc1.640028", initData: "AQID" },
		],
	};

	const wire = decodeJson(encode(catalog));
	const list = wire.initDataList as { id: string; type: string; data: string }[];
	expect(list).toHaveLength(1);
	expect(list[0].data).toBe("AQID");
	expect(wire.version).toBe("draft-01");

	const wireTracks = wire.tracks as { initRef?: string; initData?: string }[];
	for (const t of wireTracks) {
		expect(t.initRef).toBe(list[0].id);
		expect(t.initData).toBeUndefined();
	}

	const parsed = decode(encode(catalog));
	expect(parsed.tracks[0].initData).toBe("AQID");
	expect(parsed.tracks[1].initData).toBe("AQID");
});

test("encode emits isLive when omitted", () => {
	const wire = decodeJson(
		encode({
			tracks: [{ name: "history", packaging: "mediatimeline" }],
		}),
	);

	const wireTracks = wire.tracks as { isLive?: boolean }[];
	expect(wireTracks[0].isLive).toBe(false);

	const parsed = decode(encodeJson(wire));
	expect(parsed.tracks[0].isLive).toBe(false);
});

test("preserves SAP fields through decode and encode", () => {
	const catalog = decode(
		encodeJson({
			version: "draft-01",
			tracks: [
				{
					name: "video0",
					packaging: "cmaf",
					isLive: true,
					role: "video",
					codec: "avc1.640028",
					maxGrpSapStartingType: 1,
					maxObjSapStartingType: 2,
					jitter: 15.0,
				},
			],
		}),
	);

	expect(catalog.tracks[0].maxGrpSapStartingType).toBe(1);
	expect(catalog.tracks[0].maxObjSapStartingType).toBe(2);
	expect(catalog.tracks[0].jitter).toBe(15);

	const wire = decodeJson(encode(catalog));
	const wireTracks = wire.tracks as {
		maxGrpSapStartingType?: number;
		maxObjSapStartingType?: number;
		jitter?: number;
	}[];
	expect(wireTracks[0].maxGrpSapStartingType).toBe(1);
	expect(wireTracks[0].maxObjSapStartingType).toBe(2);
	expect(wireTracks[0].jitter).toBe(15);
});

test("preserves delay through decode and encode", () => {
	const catalog = decode(
		encodeJson({
			version: "draft-01",
			tracks: [
				{
					name: "video0",
					packaging: "loc",
					isLive: true,
					role: "video",
					codec: "avc1.640028",
					delay: 200,
				},
			],
		}),
	);

	expect(catalog.tracks[0].delay).toBe(200);

	const wire = decodeJson(encode(catalog));
	const wireTracks = wire.tracks as { delay?: number }[];
	expect(wireTracks[0].delay).toBe(200);
});

test("reads fractional maxGroupDuration and rounds up to whole milliseconds only on write", () => {
	for (const [maxGroupDuration, expected] of [
		[0, 0],
		[2000, 2000],
		[2000.1, 2001],
		[Number.MAX_SAFE_INTEGER, Number.MAX_SAFE_INTEGER],
	]) {
		const catalog = decode(
			encodeJson({
				version: "draft-01",
				tracks: [{ name: "video0", packaging: "loc", role: "video", codec: "avc1.640028", maxGroupDuration }],
			}),
		);
		expect(catalog.tracks[0].maxGroupDuration).toBe(maxGroupDuration);

		const wireTracks = decodeJson(encode(catalog)).tracks as { maxGroupDuration?: number }[];
		expect(wireTracks[0].maxGroupDuration).toBe(expected);
		expect(catalog.tracks[0].maxGroupDuration).toBe(maxGroupDuration);
	}
});

test("rejects an out-of-range maxGroupDuration", () => {
	for (const maxGroupDuration of [-1, Number.MAX_SAFE_INTEGER + 1, 1e300, "2000", null]) {
		const track = { name: "video0", packaging: "loc", codec: "avc1.640028", maxGroupDuration };
		expect(() => decode(encodeJson({ version: "draft-01", tracks: [track] }))).toThrow();
		// biome-ignore lint/suspicious/noExplicitAny: deliberately malformed input
		expect(() => encode({ tracks: [track as any] })).toThrow();
	}
});

test("bounds each track number as moq-msf does", () => {
	const wire = (member: object) =>
		encodeJson({ version: "draft-01", tracks: [{ name: "video0", packaging: "loc", ...member }] });
	const integers = {
		width: 0xffff_ffff,
		height: 0xffff_ffff,
		samplerate: 0xffff_ffff,
		renderGroup: 0xffff_ffff,
		altGroup: 0xffff_ffff,
		maxGrpSapStartingType: 0xff,
		maxObjSapStartingType: 0xff,
		bitrate: Number.MAX_SAFE_INTEGER,
	};
	for (const [field, max] of Object.entries(integers)) {
		expect(decode(wire({ [field]: max })).tracks[0]).toMatchObject({ [field]: max });
		for (const bad of [max + 1, -1, 1.5, null]) expect(() => decode(wire({ [field]: bad }))).toThrow();
	}
	for (const field of ["jitter", "delay"]) {
		decode(wire({ [field]: Number.MAX_SAFE_INTEGER }));
		expect(() => decode(wire({ [field]: Number.MAX_SAFE_INTEGER + 1 }))).toThrow();
	}
});

test("bounds generatedAt and mpeg2tsMuxRate on read and write", () => {
	const max = Number.MAX_SAFE_INTEGER;
	const track = { name: "ts", packaging: "mpeg2ts", isLive: true };
	const valid = { generatedAt: max, tracks: [{ ...track, mpeg2tsMuxRate: max }] };
	expect(decode(encode(valid))).toEqual(valid);
	for (const bad of [max + 1, -1, 1.5]) {
		for (const catalog of [{ generatedAt: bad, tracks: [] }, { tracks: [{ ...track, mpeg2tsMuxRate: bad }] }]) {
			expect(() => encode(catalog)).toThrow();
			expect(() => decode(encodeJson({ version: "draft-01", ...catalog }))).toThrow();
		}
	}
});

test("rejects a negative delay", () => {
	const raw = encodeJson({
		version: "draft-01",
		tracks: [{ name: "video0", packaging: "loc", isLive: true, role: "video", codec: "avc1.640028", delay: -1 }],
	});
	expect(() => decode(raw)).toThrow();
	expect(() =>
		encode({
			tracks: [
				{ name: "video0", packaging: "loc", isLive: true, role: "video", codec: "avc1.640028", delay: -1 },
			],
		}),
	).toThrow();
});

test("carries extension root members through decode and encode", () => {
	// An extension section (here `mpegts`) rides the catalog root untouched, and a
	// section this build has never heard of survives the same way.
	const catalog = decode(
		encodeJson({
			version: "draft-01",
			generatedAt: 1746104606044,
			tracks: [],
			mpegts: { program: { transportStreamId: 4660, programNumber: 1, pmtPid: 100 } },
			somethingElse: [1, 2, 3],
		}),
	);

	expect(Object.keys(catalog.ext ?? {})).toEqual(["mpegts", "somethingElse"]);

	const wire = decodeJson(encode(catalog));
	expect(wire.mpegts).toEqual({ program: { transportStreamId: 4660, programNumber: 1, pmtPid: 100 } });
	expect(wire.somethingElse).toEqual([1, 2, 3]);
	expect(wire.generatedAt).toBe(1746104606044);
});

test("refuses an extension section named after a reserved root field", () => {
	expect(() => encode({ tracks: [], ext: { tracks: "nope" } })).toThrow(/reserved root field/);
});

test("shared Rust extension names survive decoding and the public schema", async () => {
	const raw = await Bun.file(new URL("../../../rs/moq-msf/fixtures/catalog-names.json", import.meta.url)).bytes();
	const { version: _, tracks, ...ext } = decodeJson(raw);
	const catalog = decode(raw);
	for (const parsed of [catalog, CatalogSchema.parse({ tracks, ext }), CatalogSchema.parse(catalog)]) {
		expect(Object.keys(parsed.ext ?? {}).sort()).toEqual(Object.keys(ext).sort());
		expect(Object.getPrototypeOf(parsed.ext)).toBeNull();
		expect(decodeJson(encode(parsed))).toEqual(decodeJson(raw));
	}
	// Like a record, the extension accepts only plain objects: these have no own members to keep.
	for (const bad of [new Map([["mpegts", 1]]), new Set(["mpegts"]), [1, 2], "mpegts"]) {
		expect(() => CatalogSchema.parse({ tracks: [], ext: bad })).toThrow();
	}
	// A plain object from another realm has a different `Object.prototype`, yet is still plain.
	const foreign = runInNewContext(`JSON.parse('{"mpegts":1,"constructor":2,"__proto__":3}')`);
	expect(Object.getPrototypeOf(foreign)).not.toBe(Object.prototype);
	expect(Object.keys(CatalogSchema.parse({ tracks: [], ext: foreign }).ext ?? {}).sort()).toEqual([
		"__proto__",
		"constructor",
		"mpegts",
	]);
});

test("caption role, label, language and codec survive the wire", () => {
	const track = {
		name: "captions.en",
		packaging: "loc",
		isLive: true,
		role: "caption",
		codec: "ttml",
		lang: "en",
		label: "English SDH",
	};
	expect(decode(encode({ tracks: [track] })).tracks).toEqual([track]);
});

test("preserves a track namespace through MSF decoding and encoding", () => {
	for (const version of [1, "draft-01"]) {
		const wire = encodeJson({
			version,
			tracks: [{ name: "video", namespace: "room/left", packaging: "loc", role: "video", codec: "vp8" }],
		});
		expect(decodeJson(encode(decode(wire))).tracks).toEqual([
			{ name: "video", namespace: "room/left", packaging: "loc", role: "video", codec: "vp8", isLive: false },
		]);
	}
});

test("refuses duplicate JSON members before schema validation", () => {
	for (const text of [
		'{"version":1,"version":"draft-01","tracks":[]}',
		'{"version":1,"tracks":[{"name":"a","name":"b","packaging":"loc"}]}',
		'{"version":1,"tracks":[],"extension":{"x":0,"x":1}}',
	]) {
		expect(() => decode(new TextEncoder().encode(text))).toThrow(/duplicate JSON object key/);
	}
});

test("refuses malformed Unicode in catalogs", () => {
	for (const text of ['\ufeff{"version":1}', '{"version":1,"extension":"\\ud800"}', '{"version":1,"\\udfff":0}']) {
		expect(() => decode(new TextEncoder().encode(text))).toThrow();
	}
	const prefix = new TextEncoder().encode('{"version":1,"extension":"');
	expect(() => decode(new Uint8Array([...prefix, 0xff, 0x22, 0x7d]))).toThrow();
});

test("refuses a catalog over 1 MiB before parsing it", () => {
	const limit = LIMITS.bytes;
	const prefix = new TextEncoder().encode('{"version":"draft-01","tracks":[]}');
	const raw = new Uint8Array(limit + 1).fill(0x20);
	raw.set(prefix);
	expect(decode(raw.subarray(0, limit))).toEqual({ tracks: [] });
	// Invalid trailing JSON proves the byte check runs before parsing.
	raw[limit] = 0x21;
	expect(() => decode(raw)).toThrow(`MSF catalog exceeds ${limit} serialized bytes`);
});

const LIMIT = 32 * 1024 * 1024;

function track(name: string, fields: Record<string, unknown> = {}): Record<string, unknown> {
	return { name, packaging: "loc", ...fields };
}

test("refuses resolved initData over 32 MiB before resolving references", () => {
	// A missing reference first proves the size check precedes resolution.
	const tracks = [track("missing", { initRef: "absent" })];
	for (let i = 0; i < 65; i++) tracks.push(track(`v${i}`, { initRef: "shared" }));
	const raw = encodeJson({
		version: "draft-01",
		tracks,
		initDataList: [{ id: "shared", type: "inline", data: "A".repeat(512 * 1024) }],
	});
	expect(() => decode(raw)).toThrow(`MSF catalog exceeds ${LIMIT} resolved initData bytes`);
});

test("counts inline and referenced initData toward the resolved limit", () => {
	const tracks = [track("inline", { initData: "B".repeat(1024) })];
	for (let i = 0; i < 64; i++) tracks.push(track(`v${i}`, { initRef: "shared" }));
	const raw = encodeJson({
		version: "draft-01",
		tracks,
		initDataList: [{ id: "shared", type: "inline", data: "A".repeat(512 * 1024) }],
	});
	expect(() => decode(raw)).toThrow(`MSF catalog exceeds ${LIMIT} resolved initData bytes`);
});

test("accepts resolved initData of exactly 32 MiB, counting matching inline data once", () => {
	const payload = "A".repeat(LIMIT / 128);
	const tracks = Array.from({ length: 128 }, (_, i) => track(`v${i}`, { initRef: "shared" }));
	tracks[0].initData = payload;
	const catalog = decode(
		encodeJson({ version: "draft-01", tracks, initDataList: [{ id: "shared", type: "inline", data: payload }] }),
	);
	expect(catalog.tracks).toHaveLength(128);
	expect(catalog.tracks.every((t) => t.initData === payload)).toBe(true);
	// One UTF-8 byte more, from a two-byte character, crosses the limit: UTF-16 units would not.
	tracks[0] = track("v0", { initData: `${"A".repeat(LIMIT / 128 - 1)}\u00e9` });
	expect(() =>
		decode(
			encodeJson({
				version: "draft-01",
				tracks,
				initDataList: [{ id: "shared", type: "inline", data: payload }],
			}),
		),
	).toThrow(`MSF catalog exceeds ${LIMIT} resolved initData bytes`);
});

test("accepts more than 64 tracks and initData entries within the byte limits", () => {
	const tracks = Array.from({ length: 65 }, (_, i) => track(`v${i}`, { initRef: `i${i}` }));
	const initDataList = Array.from({ length: 65 }, (_, i) => ({ id: `i${i}`, type: "inline", data: "AQID" }));
	const catalog = decode(encodeJson({ version: "draft-01", tracks, initDataList }));
	expect(catalog.tracks).toHaveLength(65);
	expect(catalog.tracks.every((t) => t.initData === "AQID")).toBe(true);
});

test("encode refuses a catalog decode would refuse for its size", () => {
	// Deduplicated on the wire, but 65 tracks resolve to over 32 MiB.
	const shared = "A".repeat(512 * 1024);
	const tracks = Array.from({ length: 65 }, (_, i) => ({ name: `v${i}`, packaging: "loc", initData: shared }));
	expect(() => encode({ tracks })).toThrow(`MSF catalog exceeds ${LIMIT} resolved initData bytes`);
	expect(() => encode({ tracks: [], ext: { pad: "A".repeat(LIMITS.bytes) } })).toThrow(
		`MSF catalog exceeds ${LIMITS.bytes} serialized bytes`,
	);
	// Exactly at the resolved limit still encodes, and decodes back.
	const payload = "A".repeat(LIMIT / 128);
	const full = Array.from({ length: 128 }, (_, i) => ({ name: `v${i}`, packaging: "loc", initData: payload }));
	expect(decode(encode({ tracks: full })).tracks).toHaveLength(128);
});

test("counts initData as the UTF-8 bytes it encodes to", () => {
	// Two-, three-, and four-byte characters.
	for (const tail of ["\u00e9", "\u20ac", "\u{1f600}"]) {
		const bytes = new TextEncoder().encode(tail).byteLength;
		// The tracks share the payload, so it resolves to exactly the limit.
		const exact = `${"A".repeat(LIMIT / 64 - bytes)}${tail}`;
		const tracks = (initData: string) =>
			Array.from({ length: 64 }, (_, i) => ({ name: `v${i}`, packaging: "loc", initData }));
		expect(decode(encode({ tracks: tracks(exact) })).tracks).toHaveLength(64);
		expect(() => encode({ tracks: tracks(`A${exact}`) })).toThrow(
			`MSF catalog exceeds ${LIMIT} resolved initData bytes`,
		);
	}
});

test("reads and writes a catalog up to the byte limit", () => {
	const catalog = (pad: number) => ({ tracks: [], ext: { pad: "x".repeat(pad) } });
	const base = encode(catalog(0)).byteLength;
	const raw = encode(catalog(LIMITS.bytes - base));
	expect(raw.byteLength).toBe(LIMITS.bytes);
	expect(decode(raw).ext?.pad).toHaveLength(LIMITS.bytes - base);
	expect(() => encode(catalog(LIMITS.bytes - base + 1))).toThrow(`exceeds ${LIMITS.bytes} serialized bytes`);
});

test("reads and writes 256 renditions", () => {
	const video = (i: number) => ({ name: `v${i}`, packaging: "loc", role: "video", isLive: true });
	// Neither a timeline nor the multiplex the renditions came from is another rendition.
	const others = [
		{ name: "timeline", packaging: "mediatimeline", isLive: true },
		{ name: "ts", packaging: "mpeg2ts", role: "video", isLive: true },
	];
	const tracks = [...Array.from({ length: LIMITS.renditions }, (_, i) => video(i)), ...others];
	expect(decode(encode({ tracks })).tracks).toHaveLength(tracks.length);
	const over = { tracks: [...tracks, video(LIMITS.renditions)] };
	const message = `MSF catalog lists more than ${LIMITS.renditions} renditions`;
	expect(() => encode(over)).toThrow(message);
	expect(() => decode(encodeJson({ version: "draft-01", ...over }))).toThrow(message);
});
