import * as Catalog from "@moq/hang/catalog";
import { u53 } from "@moq/hang/catalog";
import type * as Msf from "@moq/msf";
import { Path } from "@moq/net";
import { base64ToBytes } from "./base64.ts";

const DEFAULT_SAMPLE_RATE = 48000;
const DEFAULT_NUMBER_OF_CHANNELS = 2;

function bytesToHex(bytes: Uint8Array): string {
	let hex = "";
	for (let i = 0; i < bytes.length; i++) hex += bytes[i].toString(16).padStart(2, "0");
	return hex;
}

interface ContainerInfo {
	container: Catalog.Container;
	description?: string;
	// The decoded initData: the codec config itself, except under CMAF.
	init?: Uint8Array;
}

// `packaging` declares how the bytes are framed, not an optional capability, so every value maps to
// its own container and an unrecognized one drops the rendition. Reading LOC's property block as
// legacy's VarInt prefix is exactly what a permissive fallback caused.
function toContainer(track: Msf.Track): ContainerInfo | undefined {
	let initBytes: Uint8Array | undefined;
	try {
		initBytes = track.initData ? base64ToBytes(track.initData) : undefined;
	} catch {
		initBytes = undefined;
	}

	const description = initBytes ? bytesToHex(initBytes) : undefined;

	switch (track.packaging) {
		case "cmaf":
			// Unusable without its init segment, so a missing or malformed one drops the rendition rather
			// than falling back to a different framing. hang's CMAF path reads the codec metadata from
			// that segment, so there is no separate description to surface.
			if (!track.initData || !initBytes) return undefined;
			return { container: { kind: "cmaf", init: track.initData }, description: undefined };
		case "loc":
			return { container: { kind: "loc" }, description, init: initBytes };
		case "legacy":
			return { container: { kind: "legacy" }, description, init: initBytes };
		case "raw":
			return { container: { kind: "raw" }, description, init: initBytes };
		case "cts":
			return { container: { kind: "cts" }, description, init: initBytes };
		default:
			return undefined;
	}
}

// Hang stores delay as whole milliseconds rounded up, and zero means the rendition is not behind.
// MSF writes a fractional millisecond, which u53 rejects. A negative value goes to u53 unrounded, so
// it is rejected like a negative jitter rather than read as absent.
function delayMillis(value: number): ReturnType<typeof u53> | undefined {
	if (value === 0) return undefined;
	return u53(value < 0 ? value : Math.ceil(value));
}

// Hang stores jitter as whole milliseconds; round MSF's fractional value up. A negative value goes
// to u53 unrounded, so it is rejected even between -1 and 0, where rounding up would give -0.
function jitterMillis(value: number): ReturnType<typeof u53> {
	return u53(value < 0 ? value : Math.ceil(value));
}

// A frame rate may be fractional (29.97), and zero is no hint, as a Rust publisher can write it.
function frameRate(value: number): number | undefined {
	if (value === 0) return undefined;
	if (!(value > 0 && Number.isFinite(value))) throw new Error(`MSF framerate must be positive: ${value}`);
	return value;
}

// A dimension, rate, or channel count hang reads as a whole number of at least one.
function positive(field: string, value: number): ReturnType<typeof u53> {
	if (!(value > 0)) throw new Error(`MSF ${field} must be positive: ${value}`);
	return u53(value);
}

function toVideoConfig(track: Msf.Track): Catalog.VideoConfig | undefined {
	if (!track.codec) return undefined;

	const info = toContainer(track);
	if (!info) return undefined;
	const { container, description } = info;
	return {
		codec: track.codec,
		container,
		description,
		codedWidth: track.width != null ? positive("width", track.width) : undefined,
		codedHeight: track.height != null ? positive("height", track.height) : undefined,
		framerate: track.framerate != null ? frameRate(track.framerate) : undefined,
		bitrate: track.bitrate != null ? u53(track.bitrate) : undefined,
		jitter: track.jitter != null ? jitterMillis(track.jitter) : undefined,
		delay: track.delay != null ? delayMillis(track.delay) : undefined,
	};
}

// What an AAC AudioSpecificConfig or Opus OpusHead in `init` decodes to, as moq-mux derives it.
// Undefined for another codec or a config that doesn't parse.
function codecAudio(
	codec: string,
	init: Uint8Array | undefined,
): { sampleRate: number; numberOfChannels: number } | undefined {
	if (!init) return undefined;
	if (Catalog.Aac.objectType(codec) !== undefined) return Catalog.Aac.parseConfig(init);
	if (codec !== "opus") return undefined;
	try {
		// Opus decodes at 48 kHz, whatever rate the OpusHead says the source had.
		const numberOfChannels = Catalog.Opus.channelCount(init);
		return numberOfChannels > 0 ? { sampleRate: Catalog.Opus.DEFAULT_SAMPLE_RATE, numberOfChannels } : undefined;
	} catch {
		return undefined;
	}
}

function toAudioConfig(track: Msf.Track): Catalog.AudioConfig | undefined {
	if (!track.codec) return undefined;

	const info = toContainer(track);
	if (!info) return undefined;
	const { container, description, init } = info;

	// Only a decimal count (with an optional `+`, as Rust's u32 parse takes) is a channel count;
	// anything else is read from the codec config.
	const channels =
		track.channelConfig !== undefined && /^\+?\d+$/.test(track.channelConfig)
			? positive("channelConfig", Number(track.channelConfig))
			: undefined;
	// MSF leaves samplerate and channelConfig optional, so read what's missing from the codec config
	// before guessing: raw, cts, and legacy time each packet from the rate. A CMAF init stays unread
	// here, since its parser loads lazily and its fragments carry their own sample durations.
	const derived = track.samplerate == null || channels === undefined ? codecAudio(track.codec, init) : undefined;
	return {
		codec: track.codec,
		container,
		description,
		lang: track.lang,
		sampleRate: positive("samplerate", track.samplerate ?? derived?.sampleRate ?? DEFAULT_SAMPLE_RATE),
		numberOfChannels: positive(
			"channelConfig",
			channels ?? derived?.numberOfChannels ?? DEFAULT_NUMBER_OF_CHANNELS,
		),
		bitrate: track.bitrate != null ? u53(track.bitrate) : undefined,
		// MSF cannot advertise decoder warmup, so derive Opus's seek pre-roll.
		warmup: track.codec === "opus" ? u53(Catalog.Opus.WARMUP) : undefined,
		jitter: track.jitter != null ? jitterMillis(track.jitter) : undefined,
		delay: track.delay != null ? delayMillis(track.delay) : undefined,
	};
}

// MSF namespaces are absolute, but each side sees paths under its own connection root. Draft
// catalogs repeat the publisher's full namespace on every track, so a namespace matching the
// catalog's path on whole trailing segments is the catalog seen from a different root.
function namesCatalog(namespace: Path.Valid, base: Path.Valid): boolean {
	if (namespace === base) return true;
	const a = Path.parts(namespace);
	const b = Path.parts(base);
	if (a.length === 0 || b.length === 0) return false;
	const endsWith = (long: string[], short: string[]) =>
		short.length <= long.length && short.every((part, i) => part === long[long.length - short.length + i]);
	return endsWith(a, b) || endsWith(b, a);
}

/**
 * Convert an MSF catalog to a hang catalog, as the player reads it.
 *
 * A track's `role` picks its kind: `video` and `audio` are renditions, and `caption`, `subtitle`,
 * or any other role with a text codec (`vtt`, `ttml`, `utf8`, `transcript`, `cea608`) is text, except `audiodescription`
 * and `signlanguage`. A track without a role, an `audiodescription` track, and a timeline are
 * dropped, as is a track whose packaging is unusable. A later track with a repeated name removes
 * the earlier one, whatever its namespace or role, even when the later track is itself dropped.
 *
 * @param msf - The MSF catalog.
 * @param base - The catalog's own broadcast path; required when a track names a `namespace`,
 * so a track in another broadcast can be referenced relative to it.
 * @throws If a track's `namespace` cannot be referenced from the catalog, a text track has no codec,
 * a numeric field is negative or fractional where hang takes a whole number (jitter and delay
 * round up first), or a dimension, sample rate, or channel count is not positive, or a frame rate is negative.
 */
export function toHang(msf: Msf.Catalog, base?: Path.Valid): Catalog.Root {
	// Track names are untrusted keys; a null prototype keeps `__proto__` an ordinary rendition.
	const videoRenditions: Record<string, Catalog.VideoConfig> = Object.create(null);
	const audioRenditions: Record<string, Catalog.AudioConfig> = Object.create(null);
	const textRenditions: Record<string, Catalog.TextConfig> = Object.create(null);

	for (const track of msf.tracks) {
		// The track name is the rendition ID, so a later track with the name replaces the earlier
		// one, whatever namespace or role either has.
		delete videoRenditions[track.name];
		delete audioRenditions[track.name];
		delete textRenditions[track.name];
		let broadcast: Path.Relative | undefined;
		if (track.namespace !== undefined) {
			if (base === undefined)
				throw new Error(`MSF track ${track.name} namespace requires the catalog broadcast path`);
			let target: Path.Valid;
			try {
				target = Path.from(track.namespace);
			} catch {
				throw new Error(`MSF track ${track.name} namespace cannot be referenced from the catalog`);
			}
			if (!namesCatalog(target, base)) {
				const relative = Path.relative(target, base);
				if (relative === undefined)
					throw new Error(`MSF track ${track.name} namespace cannot be referenced from the catalog`);
				broadcast = relative;
			}
		}
		if (track.role === "video") {
			const config = toVideoConfig(track);
			if (config) videoRenditions[track.name] = { ...config, broadcast };
		} else if (track.role === "audio") {
			const config = toAudioConfig(track);
			if (config) audioRenditions[track.name] = { ...config, broadcast };
		} else if (
			track.role === "caption" ||
			track.role === "subtitle" ||
			(track.role &&
				track.role !== "audiodescription" &&
				track.role !== "signlanguage" &&
				["vtt", "ttml", "utf8", "transcript", "cea608"].includes(track.codec ?? ""))
		) {
			const info = toContainer(track);
			// A player selects usable renditions; an optional unsupported track cannot invalidate A/V.
			if (!info) continue;
			if (!track.codec) throw new Error(`MSF text track ${track.name} missing codec`);
			textRenditions[track.name] = {
				broadcast,
				format: track.codec,
				role: track.role,
				lang: track.lang,
				label: track.label,
				container: info.container,
				jitter: track.jitter != null ? jitterMillis(track.jitter) : undefined,
				delay: track.delay != null ? delayMillis(track.delay) : undefined,
			};
		}
	}

	const root: Catalog.Root = {};

	if (Object.keys(videoRenditions).length > 0) {
		root.video = { renditions: videoRenditions };
	}

	if (Object.keys(audioRenditions).length > 0) {
		root.audio = { renditions: audioRenditions };
	}

	if (Object.keys(textRenditions).length > 0) root.text = { renditions: textRenditions };

	return root;
}
