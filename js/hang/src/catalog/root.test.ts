import { expect, test } from "bun:test";
import { Path } from "@moq/net";
import * as z from "zod/mini";
import { u53 } from "./integers.ts";
import type { RelativeBroadcast } from "./path.ts";
import {
	checkRenditions,
	checkResolvable,
	DuplicateRendition,
	encode,
	extend,
	type Root,
	RootSchema,
	skipped,
	TooLarge,
	TooManyIncludes,
	TooManyRenditions,
	UnsupportedVersion,
	VERSION,
} from "./root.ts";
import { track } from "./track.ts";

// The base catalog carries the media sections (`video`/`audio`) and the data track sections
// (`json`/`binary`). Applications add their own root sections (e.g. `scte35`) without modifying
// hang, relying on the loose schema to pass them through.

// The limits every hang and MSF catalog implementation shares.
const LIMITS = await Bun.file(new URL("../../../../rs/hang/fixtures/catalog-limits.json", import.meta.url)).json();

test("base catalog preserves unknown sections", () => {
	const extended = { video: { renditions: {} }, scte35: { spliceId: 42 } };
	const parsed = RootSchema.parse(extended);
	// A base consumer validates the known fields but keeps the unknown section untouched.
	expect(parsed.scte35).toEqual({ spliceId: 42 });
	expect(encode(parsed)).toEqual(extended);
});

test("encode refuses the same malformed renditions as decode", () => {
	const container = { kind: "legacy" } as const;
	const video = { codec: "avc1.64001f", container };
	const audio = { codec: "opus", container, sampleRate: u53(48_000), numberOfChannels: u53(2) };
	const refuse = (root: Root) => {
		expect(RootSchema.safeParse(root).success).toBe(false);
		expect(() => encode(root)).toThrow();
	};
	for (const fov of [0, -90, 360.5, Number.NaN, Number.POSITIVE_INFINITY]) {
		const projection = { kind: "equirectangular", fov } as const;
		refuse({ video: { renditions: { video, bad: { ...video, projection } } } });
	}
	for (const field of ["codedWidth", "codedHeight", "displayAspectWidth", "displayAspectHeight"]) {
		refuse({ video: { renditions: { bad: { ...video, [field]: u53(0) } } } });
	}
	for (const field of ["sampleRate", "numberOfChannels"]) {
		refuse({ audio: { renditions: { bad: { ...audio, [field]: u53(0) } } } });
	}
	for (const channels of [1, 2, 6, 8]) {
		const bad = { ...audio, layout: "ambisonic", numberOfChannels: u53(channels) };
		refuse({ audio: { renditions: { audio, bad } } });
	}
});

test("thumbnail tracks round-trip with their image size and reference", () => {
	const small = { track: "preview.jpg", mime: "image/jpeg", width: u53(320), height: u53(180) };
	const catalog = { thumbnail: { renditions: { small: { version: 4, ...small } } } };
	const parsed = RootSchema.parse(catalog);
	expect(parsed.thumbnail?.renditions.small).toEqual(small);
	expect(encode(parsed)).toEqual(catalog);
	expect(encode({ thumbnail: { renditions: {} } })).toEqual({});
	for (const width of [u53(0), u53(2 ** 32)]) {
		const invalid = { ...small, width };
		expect(() => encode({ thumbnail: { renditions: { invalid } } })).toThrow();
	}
});

test("extended schema validates app sections", () => {
	const Scte35Schema = z.object({ spliceId: z.number() });
	const ExtendedSchema = extend({ scte35: z.optional(Scte35Schema) });

	expect(ExtendedSchema.parse({ scte35: { spliceId: 7 } }).scte35).toEqual({ spliceId: 7 });

	// The extended schema enforces the app's section type.
	expect(() => ExtendedSchema.parse({ scte35: { spliceId: "nope" } })).toThrow();

	// A parsed root stays a `Root`, with every other section and the root's own checks intact.
	const parsed = ExtendedSchema.parse({ scte35: { spliceId: 7 }, stats: { track: "stats.json" }, other: 1 });
	const root: Root = parsed;
	const spliceId: number | undefined = parsed.scte35?.spliceId;
	expect([root.stats?.track, root.other, spliceId]).toEqual(["stats.json", 1, 7]);
	expect(ExtendedSchema.safeParse({ mpegts: { tracks: { bad: {} } } }).success).toBe(false);

	// Sections hang defines keep their shape.
	expect(() => extend({ stats: z.string() })).toThrow();
});

test("rendition broadcast reference is parsed and normalized", () => {
	const catalog = {
		video: {
			renditions: {
				video: {
					broadcast: "././source",
					codec: "avc1.64001f",
					container: { kind: "legacy" },
				},
			},
		},
	};
	const parsed = RootSchema.parse(catalog);
	if (!parsed.video) throw new Error("missing video section");
	// Normalized like Rust path::Relative: redundant `.` segments are dropped.
	expect(parsed.video.renditions.video?.broadcast).toBe("source" as RelativeBroadcast);

	// Spelled like a path, so an empty segment or a lone backslash refuses the catalog.
	for (const broadcast of ["./source/", "/source", "a//b", "a\\b"]) {
		const video = { broadcast, codec: "avc1.64001f", container: { kind: "legacy" } };
		expect(RootSchema.safeParse({ video: { renditions: { video } } }).success).toBe(false);
	}
});

// Mirrors Rust's `includes_roundtrip_and_refuse_malformed_entries`.
test("an include parses beside a same-ID rendition and a malformed one is refused", () => {
	const video = { alice: { codec: "avc1.64001f", container: { kind: "legacy" } } };
	const parsed = RootSchema.parse({
		include: { alice: { broadcast: "./alice.hang" } },
		video: { renditions: video },
	});
	expect(parsed.include?.alice).toEqual({ broadcast: "alice.hang" as RelativeBroadcast });
	// Include IDs are their own namespace, so one may share a rendition's ID.
	expect(() => checkRenditions(parsed)).not.toThrow();
	expect(encode(parsed).version).toBeUndefined();

	for (const include of [[], { alice: null }, { alice: {} }, { alice: { broadcast: 42 } }]) {
		expect(RootSchema.safeParse({ include }).success).toBe(false);
	}
	// The issue names an include, not a rendition.
	const refused = RootSchema.safeParse({ include: { alice: {} } });
	expect(refused.error?.message).toContain("malformed include alice");
});

test("rendition parent broadcast reference stays distinct from empty", () => {
	const catalog = {
		video: {
			renditions: {
				video: {
					broadcast: ".",
					codec: "avc1.64001f",
					container: { kind: "legacy" },
				},
			},
		},
	};
	const parsed = RootSchema.parse(catalog);
	if (!parsed.video) throw new Error("missing video section");
	expect(parsed.video.renditions.video?.broadcast).toBe("." as RelativeBroadcast);
});

test("rendition without broadcast reference stays undefined", () => {
	const catalog = {
		video: {
			renditions: {
				video: { codec: "avc1.64001f", container: { kind: "legacy" } },
			},
		},
	};
	const parsed = RootSchema.parse(catalog);
	if (!parsed.video) throw new Error("missing video section");
	expect(parsed.video.renditions.video?.broadcast).toBeUndefined();
});

test("legacy zero jitter is absent for audio and video", () => {
	const parsed = RootSchema.parse({
		audio: {
			renditions: {
				audio: {
					codec: "opus",
					container: { kind: "legacy" },
					sampleRate: 48000,
					numberOfChannels: 2,
					jitter: 0,
				},
			},
		},
		video: {
			renditions: { video: { codec: "avc1.64001f", container: { kind: "legacy" }, framerate: 30, jitter: 0 } },
		},
	});
	expect(parsed.audio?.renditions.audio?.jitter).toBeUndefined();
	expect(parsed.video?.renditions.video?.jitter).toBeUndefined();
	expect(JSON.stringify(parsed)).not.toContain('"jitter"');
});

test("delay parses beside jitter and zero is absent", () => {
	const parsed = RootSchema.parse({
		audio: {
			renditions: {
				audio: {
					codec: "opus",
					container: { kind: "legacy" },
					sampleRate: 48000,
					numberOfChannels: 2,
					delay: 0,
				},
			},
		},
		video: {
			renditions: { video: { codec: "avc1.64001f", container: { kind: "legacy" }, jitter: 34, delay: 200 } },
		},
		text: { renditions: { captions: { format: "vtt", container: { kind: "legacy" }, delay: 120 } } },
		json: { tracks: { gps: { mode: "stream", jitter: 10, delay: 250 } } },
		binary: { tracks: { frames: { mode: "snapshot", delay: 0 } } },
	});
	expect(parsed.json?.tracks.gps?.delay).toBe(u53(250));
	expect(parsed.binary?.tracks.frames?.delay).toBeUndefined();
	expect(parsed.audio?.renditions.audio?.delay).toBeUndefined();
	expect(parsed.video?.renditions.video?.delay).toBe(u53(200));
	expect(parsed.text?.renditions.captions?.delay).toBe(u53(120));
});

test("sync round-trips at the root", () => {
	const sync = { clock: { wall: 1_751_846_400_000_000, timescale: 1_000_000 }, interval: 2000 };
	const parsed = RootSchema.parse({ sync });
	expect(parsed.sync?.clock).toMatchObject(sync.clock);
	expect(Number(parsed.sync?.interval)).toBe(2000);
	expect(JSON.parse(JSON.stringify(encode(parsed)))).toEqual({ sync });
});

test("sync stays off the wire when it holds nothing", () => {
	expect(JSON.stringify(RootSchema.parse({}))).not.toContain('"sync"');
	expect(encode(RootSchema.parse({ sync: {} }))).toEqual({});
	// An interval without a clock still holds something.
	expect(encode(RootSchema.parse({ sync: { interval: 1000 } })).sync?.interval).toBe(u53(1000));
});

test("a malformed clock fails the catalog", () => {
	for (const clock of [{ wall: -1 }, { wall: 0, timescale: 0 }, "now", null]) {
		expect(RootSchema.safeParse({ sync: { clock } }).success).toBe(false);
	}
});

// The clock moved from the root, then from `media`, to `sync.clock`, and the per-rendition `hls`
// field is gone: a catalog from an older publisher still parses, with its media intact and all of
// them left unread.
test("an old root clock, media section, and rendition hls are ignored", () => {
	const config = { codec: "avc1.64001f", container: { kind: "legacy" } };
	const parsed = RootSchema.parse({
		video: { renditions: { video: { ...config, hls: { track: "video.hls", duration: 2000 } } } },
		audio: {
			renditions: {
				audio: {
					codec: "opus",
					container: { kind: "legacy" },
					sampleRate: 48000,
					numberOfChannels: 2,
					hls: { track: "audio.hls", duration: 2000 },
				},
			},
		},
		clock: { wall: 1000, timescale: 1_000_000 },
		media: { clock: { wall: 1000 }, join: { interval: 2000 } },
	});
	expect(parsed.sync).toBeUndefined();
	expect(encode(parsed)).not.toHaveProperty("sync");
	expect(parsed.video?.renditions.video).toEqual(
		RootSchema.parse({ video: { renditions: { video: config } } }).video?.renditions.video,
	);
	expect(parsed.video?.renditions.video).not.toHaveProperty("hls");
	expect(parsed.audio?.renditions.audio).not.toHaveProperty("hls");
});

// The root `archive` section is gone: a catalog from an older publisher still parses, with its
// media intact and the entry left as an unknown extension.
test("an old root archive is ignored", () => {
	const video = { renditions: { video: { codec: "avc1.64001f", container: { kind: "legacy" } } } };
	const media = RootSchema.parse({ video });
	const parsed = RootSchema.parse({
		video,
		archive: { timelines: { video: { track: "video.timeline.z", duration: 2000 } }, timescale: 1000 },
	});
	expect(parsed.video).toEqual(media.video);
});

const avc = { codec: "avc1.64001f", container: { kind: "legacy" } };
const opus = { codec: "opus", sampleRate: 48000, numberOfChannels: 2, container: { kind: "legacy" } };

test("publishers refuse negative frame rates and accept zero and fractional rates", () => {
	const root = RootSchema.parse({ video: { renditions: { hd: { ...avc, framerate: 29.97 } } } });
	const hd = root.video?.renditions.hd;
	if (!hd) throw new Error("missing video rendition");
	expect(encode(root).video?.renditions.hd?.framerate).toBe(29.97);
	hd.framerate = 0;
	expect(encode(root).video?.renditions.hd?.framerate).toBeUndefined();
	hd.framerate = -0.5;
	expect(() => encode(root)).toThrow();
});

test("a rendition without a track name subscribes to its ID", () => {
	const parsed = RootSchema.parse({ video: { renditions: { hd: avc } }, audio: { renditions: { en: opus } } });
	const video = parsed.video?.renditions.hd;
	const audio = parsed.audio?.renditions.en;
	if (!video || !audio) throw new Error("missing rendition");
	expect(track(video, "hd")).toBe("hd");
	expect(track(audio, "en")).toBe("en");
	expect(JSON.stringify(parsed)).not.toContain('"track"');
});

test("one track name in two broadcasts keeps both renditions", () => {
	const catalog = {
		video: {
			renditions: {
				left: { ...avc, broadcast: "./left", track: "video" },
				right: { ...avc, broadcast: "./right", track: "video" },
			},
		},
	};
	const parsed = checkRenditions(RootSchema.parse(catalog));
	for (const id of ["left", "right"]) {
		const config = parsed.video?.renditions[id];
		if (!config) throw new Error(`missing ${id}`);
		expect(track(config, id)).toBe("video");
		expect(config.broadcast as string).toBe(id);
	}
	expect(RootSchema.parse(JSON.parse(JSON.stringify(parsed)))).toEqual(parsed);
});

test("an ID used by both video and audio is refused", () => {
	const parsed = RootSchema.parse({ video: { renditions: { main: avc } }, audio: { renditions: { main: opus } } });
	expect(() => checkRenditions(parsed)).toThrow(DuplicateRendition);
});

// A newer draft may reshape a section, so the version is refused before any section is read,
// wherever it sits in the object, including through an extended schema.
test("a newer catalog version is refused", () => {
	const reshaped = { video: { renditions: { hd: { codec: 42 } } }, version: 5 };
	expect(() => RootSchema.parse(reshaped)).toThrow(UnsupportedVersion);
	const ExtendedSchema = extend({ scte35: z.optional(z.string()) });
	expect(() => ExtendedSchema.parse(reshaped)).toThrow(UnsupportedVersion);
});

test("a supported catalog version is read", () => {
	for (const version of [undefined, 3, VERSION]) expect(RootSchema.parse({ version }).version).toBe(version);
	for (const version of ["4", -1, 4.5]) {
		expect(() => RootSchema.parse({ version })).toThrow(z.core.$ZodError);
	}
});

// Only a field an older reader would misread raises an entry's version, and no moq-hang-04 field
// raises the root's.
test("an entry version is needed only for misread fields", () => {
	const audio = { ...opus, warmup: 80 };
	const root = (hd: object) =>
		RootSchema.parse({
			video: { renditions: { hd } },
			audio: { renditions: { en: audio } },
			include: { extra: { broadcast: "../extra" } },
		});
	const versions = (value: Root) => {
		expect(value.version).toBeUndefined();
		const entry = (map: Record<string, object> | undefined, id: string) =>
			(map?.[id] as { version?: number } | undefined)?.version;
		return {
			hd: entry(value.video?.renditions, "hd"),
			en: entry(value.audio?.renditions, "en"),
			extra: entry(value.include, "extra"),
		};
	};
	const none = { hd: undefined, en: undefined, extra: undefined };

	expect(versions(encode(root(avc)))).toEqual(none);
	expect(versions(encode(root({ ...avc, track: "hd" })))).toEqual(none);
	expect(versions(encode(root({ ...avc, track: "video" })))).toEqual({ ...none, hd: 4 });
	// moq-hang-04 defines no video `warmup`, so it is dropped as an unknown field.
	expect(versions(encode(root({ ...avc, warmup: 500 })))).toEqual(none);
	expect(JSON.stringify(encode(root({ ...avc, track: "video" })))).toContain('"hd":{"version":4,');

	const data = RootSchema.parse({ json: { tracks: { chat: { mode: "stream", track: "chat.json" } } } });
	expect((encode(data).json?.tracks.chat as { version?: number } | undefined)?.version).toBe(4);

	// A carried version is recomputed, never trusted.
	const carried = {
		...root(avc),
		version: 4,
		json: { tracks: { chat: { mode: "stream", version: 4 } } },
	} as Root;
	expect(JSON.stringify(encode(carried))).not.toContain("version");
});

test("windowed data tracks write entry version 5 and omit the default timescale", () => {
	const parsed = RootSchema.parse({
		json: { tracks: { chat: { mode: "stream", start: 100, end: 200, timescale: 1000 } } },
		binary: { tracks: { state: { mode: "snapshot", end: 48_000, timescale: 48_000 }, open: { mode: "stream" } } },
	});
	const written = encode(parsed);
	expect(written.json?.tracks.chat as unknown).toEqual({ version: 5, mode: "stream", start: 100, end: 200 });
	expect(written.binary?.tracks.state as unknown).toEqual({
		version: 5,
		mode: "snapshot",
		end: 48_000,
		timescale: 48_000,
	});
	expect(written.binary?.tracks.open as unknown).toEqual({ mode: "stream" });
});

test("windowed renditions write entry version 5 and omit the default timescale", () => {
	const parsed = RootSchema.parse({
		video: { renditions: { hd: { ...avc, start: 100, end: 200 } } },
		audio: { renditions: { en: { ...opus, start: 100, timescale: 48_000 } } },
		text: { renditions: { captions: { format: "utf8", container: { kind: "legacy" }, end: 200 } } },
	});
	const written = encode(parsed) as Root & {
		video: { renditions: Record<string, { version?: number; timescale?: number }> };
	};
	expect(written.version).toBeUndefined();
	expect(written.video.renditions.hd?.version).toBe(5);
	expect(written.video.renditions.hd?.timescale).toBeUndefined();
	const audio = written.audio?.renditions.en as { version?: number; timescale?: number } | undefined;
	const text = written.text?.renditions.captions as { version?: number } | undefined;
	expect(audio?.version).toBe(5);
	expect(audio?.timescale).toBe(48_000);
	expect(text?.version).toBe(5);

	for (const bad of [
		{ ...avc, timescale: 0 },
		{ ...avc, timescale: null },
		{ ...avc, timescale: 4_294_967_296 },
		{ ...avc, start: 201, end: 200 },
	]) {
		expect(() => RootSchema.parse({ video: { renditions: { bad } } })).toThrow();
	}
});

// An entry a newer draft defines is skipped and reported, even one this reader would call
// malformed, while the rest of the catalog plays.
test("a newer entry is skipped", () => {
	const catalog = {
		video: { renditions: { compat: avc, next: { version: 6, codec: 42 } } },
		audio: { renditions: { next: { version: 6 } } },
		text: { renditions: { next: { version: 6 } } },
		thumbnail: {
			renditions: {
				old: { version: 5, mime: "image/jpeg", width: 1, height: 1 },
				next: { version: 6 },
			},
		},
		json: { tracks: { next: { version: 6 } } },
		binary: { tracks: { next: { version: 6, mode: [] } } },
		include: { next: { version: 6, broadcast: 7 } },
	};
	const parsed = RootSchema.parse(catalog);
	expect(Object.keys(parsed.video?.renditions ?? {})).toEqual(["compat"]);
	expect(parsed.audio?.renditions).toEqual({});
	expect(parsed.include).toEqual({});
	expect(skipped(parsed)).toEqual({
		version: 6,
		video: { next: 6 },
		audio: { next: 6 },
		text: { next: 6 },
		thumbnail: { old: 5, next: 6 },
		json: { next: 6 },
		binary: { next: 6 },
		include: { next: 6 },
	});

	// Never written, so a republish lists only what this reader read.
	expect(skipped(RootSchema.parse(JSON.parse(JSON.stringify(encode(parsed)))))).toBeUndefined();

	// The root version still refuses the whole catalog.
	expect(() => RootSchema.parse({ ...catalog, version: 5 })).toThrow(UnsupportedVersion);
});

test("a supported entry version is read, and a malformed one refuses the catalog", () => {
	for (const version of [0, 3, VERSION]) {
		const parsed = RootSchema.parse({ video: { renditions: { hd: { ...avc, version } } } });
		expect(Object.keys(parsed.video?.renditions ?? {})).toEqual(["hd"]);
		expect(skipped(parsed)).toBeUndefined();
	}
	for (const version of ["5", -1, 4.5, null, []]) {
		expect(() => RootSchema.parse({ json: { tracks: { chat: { mode: "stream", version } } } })).toThrow(
			z.core.$ZodError,
		);
	}
	// The entry version is not kept as an extension field.
	const data = RootSchema.parse({ json: { tracks: { chat: { mode: "stream", version: 4 } } } });
	expect(data.json?.tracks.chat).toEqual({ mode: "stream" });
});

test("shared stats and echo discovery round trips without changing old catalogs", async () => {
	const fixture = await Bun.file(
		new URL("../../../../rs/hang/fixtures/catalog-stats-echo.json", import.meta.url),
	).json();
	expect(RootSchema.parse(fixture)).toEqual(fixture);
	expect(RootSchema.parse({})).toEqual({});
});

// Mirrors Rust's container and projection serializers, which write an unknown kind's object as is.
test("encode writes unknown containers and projections back verbatim", () => {
	const container = { kind: "future", magic: 7 };
	const projection = { kind: "fisheye", lens: 220 };
	const catalog = {
		video: { renditions: { v: { codec: "avc1.64001f", container, projection } } },
		audio: { renditions: { a: { codec: "opus", sampleRate: 48000, numberOfChannels: 2, container } } },
		text: { renditions: { t: { format: "vtt", container } } },
	};
	const written = JSON.parse(JSON.stringify(encode(RootSchema.parse(catalog))));
	expect(written.video.renditions.v.container).toEqual(container);
	expect(written.video.renditions.v.projection).toEqual(projection);
	expect(written.audio.renditions.a.container).toEqual(container);
	expect(written.text.renditions.t.container).toEqual(container);

	// Reparsing the written catalog lands on the same value.
	expect(RootSchema.parse(written)).toEqual(RootSchema.parse(catalog));
});

test("MPEG-TS rejects reserved and out-of-range PIDs", () => {
	for (const pid of [0, 1, 8190, 8191, 8192, 1.5]) {
		for (const mpegts of [
			{ tracks: { a: { pid } } },
			{ program: { programNumber: 1, transportStreamId: 2, pmtPid: pid } },
			{ passthrough: { track: "ts", pcrPid: pid } },
			{ si: { [pid]: { 0: { track: "si" } } } },
		])
			expect(RootSchema.safeParse({ mpegts }).success).toBe(pid === 1 || pid === 8190);
	}
});

const mpegtsCases = (await Bun.file(
	new URL("../../../../rs/moq-mux/src/container/ts/test_data/catalog.json", import.meta.url),
).json()) as { valid: boolean; base?: string; catalog: unknown }[];

test("MPEG-TS catalog validation agrees with moq-mux", () => {
	for (const { valid, base, catalog } of mpegtsCases) {
		if (base) {
			const parsed = RootSchema.parse(catalog);
			const resolve = () => checkResolvable(parsed, Path.from(base));
			if (valid) expect(resolve).not.toThrow();
			else expect(resolve).toThrow();
		} else expect(RootSchema.safeParse(catalog).success).toBe(valid);
	}
});

test("a publisher cannot add a conflicting MPEG-TS track after parsing", () => {
	const root = RootSchema.parse({ video: { renditions: { ts: avc } } });
	root.mpegts = { passthrough: { track: "ts", randomAccess: false } };
	expect(() => encode(root)).toThrow();
});

test("a catalog holds 256 renditions across its media sections", () => {
	const container = { kind: "loc" };
	const entries = [
		["video", { codec: "vp8", container }],
		["audio", { codec: "opus", sampleRate: 48000, numberOfChannels: 2, container }],
		["text", { format: "vtt", role: "caption", container }],
		["thumbnail", { mime: "image/jpeg", width: 320, height: 180 }],
	] as const;
	const catalog = (count: number) => {
		const root: Record<string, { renditions: Record<string, unknown> }> = {};
		for (let i = 0; i < count; i++) {
			const [section, entry] = entries[i % entries.length];
			root[section] ??= { renditions: {} };
			root[section].renditions[`r${i}`] = entry;
		}
		// Includes have a count of their own.
		const include = Object.fromEntries(
			Array.from({ length: LIMITS.includes }, (_, i) => [`i${i}`, { broadcast: `./${i}` }]),
		);
		return RootSchema.parse({ ...root, include });
	};
	encode(checkRenditions(catalog(LIMITS.renditions)));
	expect(() => checkRenditions(catalog(LIMITS.renditions + 1))).toThrow(TooManyRenditions);
	expect(() => encode(catalog(LIMITS.renditions + 1))).toThrow(TooManyRenditions);
});

test("a catalog holds 256 includes", () => {
	const catalog = (count: number) =>
		RootSchema.parse({
			include: Object.fromEntries(Array.from({ length: count }, (_, i) => [`i${i}`, { broadcast: `./${i}` }])),
		});
	encode(checkRenditions(catalog(LIMITS.includes)));
	expect(() => checkRenditions(catalog(LIMITS.includes + 1))).toThrow(TooManyIncludes);
	expect(() => encode(catalog(LIMITS.includes + 1))).toThrow(TooManyIncludes);
});

test("encode refuses a catalog over 1 MiB of UTF-8", () => {
	// Two bytes a character, so UTF-16 units would pass twice the limit.
	const sized = (bytes: number) => ({ p: `${"\u00e9".repeat((bytes - 8) / 2)}` }) as Root;
	expect(new TextEncoder().encode(JSON.stringify(encode(sized(LIMITS.bytes)))).byteLength).toBe(LIMITS.bytes);
	expect(() => encode(sized(LIMITS.bytes + 2))).toThrow(TooLarge);
});
