import { expect, test } from "bun:test";
import * as Catalog from "@moq/hang/catalog";
import { u53 } from "@moq/hang/catalog";
import * as Msf from "@moq/msf";
import { Path } from "@moq/net";
import { toHang } from "./msf.ts";

// The parameters hang requires of audio, for tests about something else.
const PARAMS = { samplerate: 48000, channelConfig: "2" };

type Rendition = Catalog.VideoConfig | Catalog.AudioConfig | Catalog.TextConfig;

// A case of the fixture `rs/moq-mux` replays too: refused whole, or converted to the listed renditions.
type Case = {
	name: string;
	catalog: unknown;
	base?: string;
	refused?: boolean;
	video?: Record<string, Record<string, unknown>>;
	audio?: Record<string, Record<string, unknown>>;
	text?: Record<string, Record<string, unknown>>;
	syncInterval?: number;
};

const parity = (await Bun.file(
	new URL("../../../rs/moq-msf/fixtures/catalog-parity.json", import.meta.url),
).json()) as Case[];

// The members the fixture lists, leaving out the absent ones as it does.
function listed(renditions: Record<string, Rendition> = {}): Record<string, Record<string, unknown>> {
	return Object.fromEntries(
		Object.entries(renditions).map(([id, config]) => {
			const { container, jitter, delay, broadcast } = config;
			const kind = container.kind === "unknown" ? container.raw.kind : container.kind;
			const members = {
				...("format" in config && { format: config.format }),
				...("codec" in config && { codec: config.codec, description: config.description }),
				...("sampleRate" in config && {
					sampleRate: config.sampleRate,
					numberOfChannels: config.numberOfChannels,
				}),
				container: kind,
				jitter,
				delay,
				broadcast,
			};
			return [id, Object.fromEntries(Object.entries(members).filter(([, value]) => value !== undefined))];
		}),
	);
}

test.each(parity.map((c) => [c.name, c] as const))("shared parity fixture: %s", (_, c) => {
	const convert = () =>
		toHang(Msf.decode(new TextEncoder().encode(JSON.stringify(c.catalog))), Path.from(c.base ?? ""));
	if (c.refused) {
		expect(convert).toThrow();
		return;
	}
	const root = Catalog.checkRenditions(convert());
	expect(listed(root.video?.renditions)).toEqual(c.video ?? {});
	expect(listed(root.audio?.renditions)).toEqual(c.audio ?? {});
	expect(listed(root.text?.renditions)).toEqual(c.text ?? {});
	expect<number | undefined>(root.sync?.interval).toBe(c.syncInterval);
});

test("copies delay onto the hang rendition", () => {
	const catalog: Msf.Catalog = {
		tracks: [
			{
				name: "video",
				packaging: "loc",
				role: "video",
				codec: "vp09.00.10.08",
				delay: 200,
				jitter: 40,
			},
			{
				name: "audio",
				packaging: "loc",
				role: "audio",
				codec: "opus",
				...PARAMS,
				delay: 80,
			},
		],
	};

	expect(toHang(catalog).video?.renditions.video?.delay).toBe(u53(200));
	expect(toHang(catalog).video?.renditions.video?.jitter).toBe(u53(40));
	expect(toHang(catalog).audio?.renditions.audio?.delay).toBe(u53(80));
});

test.each(["loc", "legacy"])("reads language and derives Opus decoder warmup from %s MSF audio", (packaging) => {
	for (const samplerate of [8000, 48000]) {
		const catalog: Msf.Catalog = {
			tracks: [
				{
					name: "audio",
					packaging,
					role: "audio",
					codec: "opus",
					...PARAMS,
					samplerate,
					lang: "es-419",
					delay: 3,
					jitter: 4,
				},
			],
		};
		const audio = toHang(catalog).audio?.renditions.audio;
		expect(audio?.warmup).toBe(u53(80));
		expect(audio?.sampleRate).toBe(u53(samplerate));
		expect(audio?.lang).toBe("es-419");
		expect(audio?.delay).toBe(u53(3));
		expect(audio?.jitter).toBe(u53(4));
	}
});

test.each(["mp4a.40.2", "flac", "future-audio"])("keeps MSF decoder warmup absent for %s", (codec) => {
	const audio = toHang({ tracks: [{ name: "audio", packaging: "loc", role: "audio", codec, ...PARAMS }] }).audio
		?.renditions.audio;
	expect(audio?.codec).toBe(codec);
	expect(audio?.warmup).toBeUndefined();
});

// A raw, cts, or legacy decoder times each packet from the sample rate, so a guessed 48 kHz plays
// 44.1 kHz AAC fast and leaves gaps.
test.each(["loc", "legacy", "raw", "cts"])("derives missing %s audio params from initData", (packaging) => {
	const aac = { name: "aac", packaging, role: "audio", codec: "mp4a.40.2", initData: "EhA=" };
	// An OpusHead declaring mono.
	const head = new Uint8Array([...new TextEncoder().encode("OpusHead"), 1, 1, 0x38, 0x01, 0x44, 0xac, 0, 0, 0, 0, 0]);
	const opus = {
		name: "opus",
		packaging,
		role: "audio",
		codec: "opus",
		initData: btoa(String.fromCharCode(...head)),
	};
	const hang = toHang({ tracks: [aac, opus, { ...aac, name: "explicit", samplerate: 48000, channelConfig: "1" }] });
	const audio = hang.audio?.renditions;

	expect(audio?.aac).toMatchObject({ sampleRate: u53(44100), numberOfChannels: u53(2) });
	expect(audio?.opus).toMatchObject({ sampleRate: u53(48000), numberOfChannels: u53(1) });
	expect(audio?.explicit).toMatchObject({ sampleRate: u53(48000), numberOfChannels: u53(1) });
});

test("rejects a zero dimension, sample rate, or channel count, or a negative frame rate", () => {
	const video = { name: "video", packaging: "loc", role: "video", codec: "vp09.00.10.08" };
	const audio = { name: "audio", packaging: "loc", role: "audio", codec: "opus" };
	for (const bad of [
		{ ...video, width: 0 },
		{ ...video, height: 0 },
		{ ...video, framerate: -1 },
		{ ...video, framerate: Number.POSITIVE_INFINITY },
		{ ...audio, samplerate: 0, channelConfig: "2" },
		{ ...audio, samplerate: 48000, channelConfig: "0" },
	]) {
		expect(() => toHang({ tracks: [{ ...video, name: "valid" }, bad] })).toThrow("must be positive");
	}

	// A fractional frame rate is fine, a zero one is no hint, a signed count is a count, and a
	// channelConfig that is not a count is read from the codec config, here stereo AAC.
	const hang = toHang({
		tracks: [
			{ ...video, framerate: 29.97 },
			{ ...video, name: "still", framerate: 0 },
			{ ...audio, codec: "mp4a.40.2", initData: "EhA=", channelConfig: "2.1" },
			{ ...audio, name: "mono", samplerate: 48000, channelConfig: "+1" },
		],
	});
	expect(hang.video?.renditions.video?.framerate).toBe(29.97);
	expect(hang.video?.renditions.still?.framerate).toBeUndefined();
	expect(hang.audio?.renditions.audio?.numberOfChannels).toBe(u53(2));
	expect(hang.audio?.renditions.mono?.numberOfChannels).toBe(u53(1));
});

test("rounds a fractional MSF delay up, drops zero, and rejects a negative one", () => {
	const catalog: Msf.Catalog = {
		tracks: [
			{
				name: "video",
				packaging: "loc",
				role: "video",
				codec: "vp09.00.10.08",
				delay: 200.2,
			},
			{
				name: "audio",
				packaging: "loc",
				role: "audio",
				codec: "opus",
				...PARAMS,
				delay: 0.2,
			},
			{
				name: "early",
				packaging: "loc",
				role: "audio",
				codec: "opus",
				...PARAMS,
				delay: 0,
			},
		],
	};

	const hang = toHang(catalog);
	expect(hang.video?.renditions.video?.delay).toBe(u53(201));
	expect(hang.audio?.renditions.audio?.delay).toBe(u53(1));
	expect(hang.audio?.renditions.early?.delay).toBeUndefined();

	// A rendition cannot trail the earliest by a negative amount, even between -1 and 0.
	for (const delay of [-1, -0.5]) {
		const negative: Msf.Catalog = {
			tracks: [{ name: "audio", packaging: "loc", role: "audio", codec: "opus", ...PARAMS, delay }],
		};
		expect(() => toHang(negative)).toThrow();
	}
});

test("rounds a fractional MSF jitter up, keeps zero, and rejects a negative one", () => {
	// moq-dev publishers write jitter as fractional milliseconds: one 30 fps frame is 33.333333.
	const catalog: Msf.Catalog = {
		tracks: [
			{ name: "video", packaging: "loc", role: "video", codec: "vp09.00.10.08", jitter: 33.333333 },
			{ name: "audio", packaging: "loc", role: "audio", codec: "opus", ...PARAMS, jitter: 20.5 },
			{ name: "zero", packaging: "loc", role: "video", codec: "vp09.00.10.08", jitter: 0 },
			{ name: "text", packaging: "loc", role: "caption", codec: "vtt", jitter: 12.5 },
			{ name: "text-zero", packaging: "loc", role: "caption", codec: "vtt", jitter: 0 },
		],
	};

	const hang = toHang(catalog);
	expect(hang.video?.renditions.video?.jitter).toBe(u53(34));
	expect(hang.audio?.renditions.audio?.jitter).toBe(u53(21));
	// Unlike delay, zero is kept: without a jitter the player falls back to the frame interval.
	expect(hang.video?.renditions.zero?.jitter).toBe(u53(0));
	// Text matches video and audio.
	expect(hang.text?.renditions.text?.jitter).toBe(u53(13));
	expect(hang.text?.renditions["text-zero"]?.jitter).toBe(u53(0));

	for (const jitter of [-1, -0.5]) {
		for (const track of [
			{ name: "video", packaging: "loc", role: "video", codec: "vp09.00.10.08", jitter },
			{ name: "audio", packaging: "loc", role: "audio", codec: "opus", ...PARAMS, jitter },
		]) {
			expect(() => toHang({ tracks: [track] })).toThrow();
		}
	}
});

test("keeps loc packaging as the loc container", () => {
	const catalog: Msf.Catalog = {
		tracks: [
			{
				name: "video",
				packaging: "loc",
				role: "video",
				codec: "vp09.00.10.08",
			},
		],
	};

	expect(toHang(catalog).video?.renditions.video?.container).toEqual({ kind: "loc" });
});

test("keeps legacy packaging as the legacy container", () => {
	const catalog: Msf.Catalog = {
		tracks: [
			{
				name: "video",
				packaging: "legacy",
				role: "video",
				codec: "vp09.00.10.08",
			},
		],
	};

	expect(toHang(catalog).video?.renditions.video?.container).toEqual({ kind: "legacy" });
});

test("a cmaf rendition without a usable init segment refuses the catalog", () => {
	const playable = { name: "playable", packaging: "loc", role: "video", codec: "vp8" };
	const track: Msf.Track = {
		name: "video",
		packaging: "cmaf",
		role: "video",
		codec: "vp09.00.10.08",
	};

	expect(() => toHang({ tracks: [playable, track] })).toThrow("missing initData");
	expect(() => toHang({ tracks: [playable, { ...track, initData: "not base64!" }] })).toThrow("malformed initData");
});

test("drops a rendition whose packaging is unknown", () => {
	const catalog: Msf.Catalog = {
		tracks: [
			{
				name: "video",
				packaging: "future",
				role: "video",
				codec: "vp09.00.10.08",
			},
		],
	};

	expect(toHang(catalog).video?.renditions.video).toBeUndefined();
});

test("converts timed text without guessing its format", () => {
	for (const codec of ["vtt", "ttml", "utf8", "future-text"]) {
		const track = { name: "subs", packaging: "loc", role: "caption", codec, lang: "en", label: "SDH" };
		const text = toHang({ tracks: [track] }).text?.renditions.subs;
		expect(text?.format).toBe(codec);
		expect(text?.role).toBe("caption");
		expect(text?.lang).toBe("en");
		expect(text?.label).toBe("SDH");
		expect(text?.container).toEqual({ kind: "loc" });
	}
});

test("custom roles map only when the codec identifies text", () => {
	for (const role of ["commentary", "audiodescription", "signlanguage"]) {
		const catalog = toHang({ tracks: [{ name: "track", packaging: "legacy", role, codec: "opus" }] });
		expect(catalog.text).toBeUndefined();
	}
	for (const codec of ["utf8", "transcript", "cea608"]) {
		const text = toHang({ tracks: [{ name: "text", packaging: "legacy", role: "commentary", codec }] });
		expect(text.text?.renditions.text?.role).toBe("commentary");
		expect(text.text?.renditions.text?.format).toBe(codec);
	}
});

test("a track without a role, or with the audiodescription or signlanguage role, is no rendition", () => {
	const catalog = toHang({
		tracks: [
			{ name: "plain", packaging: "legacy", codec: "avc1.640028", width: 1280, height: 720 },
			{ name: "audio-only", packaging: "legacy", codec: "opus", samplerate: 48000 },
			{ name: "described", packaging: "legacy", role: "audiodescription", codec: "vtt" },
			{ name: "signed", packaging: "legacy", role: "signlanguage", codec: "vtt" },
		],
	});
	expect(catalog).toEqual({});
});

test("unsupported text packaging stays listed beside playable audio and video", () => {
	const tracks = [
		{ name: "video", packaging: "loc", role: "video", codec: "vp09.00.10.08" },
		{ name: "audio", packaging: "loc", role: "audio", codec: "opus", samplerate: 48000, channelConfig: "2" },
	];
	for (const role of ["caption", "subtitle", "commentary"]) {
		const catalog = toHang({ tracks: [...tracks, { name: "text", packaging: "future", role, codec: "vtt" }] });
		expect(catalog.video?.renditions.video?.codec).toBe("vp09.00.10.08");
		expect(catalog.audio?.renditions.audio?.codec).toBe("opus");
		expect(catalog.text?.renditions.text).toMatchObject({
			format: "vtt",
			role,
			container: { kind: "unknown", raw: { kind: "future" } },
		});
	}
});

test("a text track with supported packaging still requires its codec", () => {
	expect(() => toHang({ tracks: [{ name: "text", packaging: "loc", role: "caption" }] })).toThrow("missing codec");
});

test("text in unsupported packaging needs no codec", () => {
	const catalog = toHang({ tracks: [{ name: "text", packaging: "eventtimeline", role: "caption" }] });
	expect(catalog.text?.renditions.text).toMatchObject({
		format: "eventtimeline",
		container: { kind: "unknown", raw: { kind: "eventtimeline" } },
	});
});

test("a text track named __proto__ is kept as a rendition", () => {
	const catalog = toHang({ tracks: [{ name: "__proto__", packaging: "loc", role: "caption", codec: "vtt" }] });
	expect(Object.keys(catalog.text?.renditions ?? {})).toEqual(["__proto__"]);
});

test("resolves an MSF namespace relative to its catalog broadcast", () => {
	const catalog = Msf.decode(
		new TextEncoder().encode(
			JSON.stringify({
				version: "draft-01",
				tracks: [{ name: "video", namespace: "room/left", packaging: "loc", role: "video", codec: "vp8" }],
			}),
		),
	);
	const base = Path.from("room/catalog");
	const root = toHang(catalog, base);
	expect(root.video?.renditions.video?.broadcast).toBe(Path.normalizeRelative("./left"));
});

// Example 1 from draft-ietf-moq-msf-00 repeats the publisher's full namespace on every track. The example's
// truncated AV1 codec string is shortened to one the AV1 codecs parameter allows.
test("a mounted draft catalog resolves explicit namespaces from the connection root", () => {
	const namespace = "conference.example.com/conference123/alice";
	const catalog = Msf.decode(
		new TextEncoder().encode(
			JSON.stringify({
				version: 1,
				generatedAt: 1746104606044,
				tracks: [
					{
						name: "1080p-video",
						namespace,
						packaging: "loc",
						isLive: true,
						targetLatency: 2000,
						role: "video",
						renderGroup: 1,
						codec: "av01.0.08M.10",
						width: 1920,
						height: 1080,
						framerate: 30,
						bitrate: 1500000,
					},
					{
						name: "audio",
						namespace,
						packaging: "loc",
						isLive: true,
						targetLatency: 2000,
						role: "audio",
						codec: "opus",
						samplerate: 48000,
						channelConfig: "2",
						bitrate: 32000,
					},
				],
			}),
		),
	);
	for (const base of [namespace, "conference123/alice", "alice"]) {
		const root = toHang(catalog, Path.from(base));
		expect(root.video?.renditions["1080p-video"]).toBeDefined();
		expect(root.video?.renditions["1080p-video"]?.broadcast).toBeUndefined();
		expect(root.audio?.renditions.audio).toBeDefined();
		expect(root.audio?.renditions.audio?.broadcast).toBeUndefined();
	}
	const mounted = Path.from(`anon/${namespace}`);
	const root = toHang(catalog, mounted);
	for (const reference of [
		root.video?.renditions["1080p-video"]?.broadcast,
		root.audio?.renditions.audio?.broadcast,
	]) {
		if (!reference) throw new Error("missing broadcast reference");
		expect(Path.resolve(mounted, reference)).toBe(Path.from(namespace));
	}
});

test("a shorter namespace matching the catalog tail names a separate broadcast", () => {
	for (const namespace of ["composition", "anon"]) {
		const base = Path.from(`${namespace}/${namespace}`);
		const track: Msf.Track = { name: "video", packaging: "loc", role: "video", codec: "vp8", namespace };
		expect(toHang({ tracks: [track] }, base).video?.renditions.video?.broadcast).toBe(Path.normalizeRelative("."));
	}
});

test("reads the parent rendition moq-mux publishes", async () => {
	const parent = await Bun.file(new URL("../../../rs/moq-mux/fixtures/msf-parent.json", import.meta.url)).bytes();
	const base = Path.from("composition/composition");
	const renditions = toHang(Msf.decode(parent), base).video?.renditions;
	expect(Object.keys(renditions ?? {}).sort()).toEqual(["parent", "self"]);
	expect(renditions?.self?.broadcast).toBeUndefined();
	const reference = renditions?.parent?.broadcast;
	if (!reference) throw new Error("missing broadcast reference");
	expect(Path.resolve(base, reference)).toBe(Path.from("composition"));
});

test("MSF namespaces preserve self and root references and refuse unrepresentable names", () => {
	const track: Msf.Track = { name: "video", packaging: "loc", role: "video", codec: "vp8" };
	const base = Path.from("room/catalog");
	const self = toHang({ tracks: [{ ...track, namespace: base }] }, base).video?.renditions.video;
	expect(self).toBeDefined();
	expect(self?.broadcast).toBeUndefined();
	expect(toHang({ tracks: [{ ...track, namespace: "" }] }, base).video?.renditions.video?.broadcast).toBe(
		Path.normalizeRelative(".."),
	);
	for (const namespace of ["room/..", "room//left", "/room/left", "room/left/"]) {
		expect(() => toHang({ tracks: [{ ...track, namespace }] }, base)).toThrow("cannot be referenced");
	}
	expect(() => toHang({ tracks: [{ ...track, namespace: "room/left" }] })).toThrow(
		"requires the catalog broadcast path",
	);
	const last = toHang(
		{
			tracks: [
				{ ...track, namespace: "room/left" },
				{ ...track, namespace: "room/right" },
			],
		},
		base,
	);
	const broadcast = last.video?.renditions.video?.broadcast;
	expect(broadcast && Path.tryResolve(base, broadcast)).toBe(Path.from("room/right"));
});

test("a later MSF track with a name replaces the earlier one, whatever its role", () => {
	const video: Msf.Track = { name: "main", packaging: "loc", role: "video", codec: "vp8" };
	const audio: Msf.Track = { name: "main", packaging: "loc", role: "audio", codec: "opus", ...PARAMS };
	const root = toHang({ tracks: [video, { ...video, codec: "vp09.00.10.08" }, audio] });
	expect(root.video).toBeUndefined();
	expect(root.audio?.renditions.main?.codec).toBe("opus");
	expect(toHang({ tracks: [video, { ...video, codec: "vp09.00.10.08" }] }).video?.renditions.main?.codec).toBe(
		"vp09.00.10.08",
	);
});
