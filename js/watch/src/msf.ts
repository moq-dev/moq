import * as Catalog from "@moq/hang/catalog";
import { u53 } from "@moq/hang/catalog";
import * as Cmaf from "@moq/hang/cmaf";
import * as Msf from "@moq/msf";
import { Path } from "@moq/net";
import { base64ToBytes } from "./base64.ts";

/** Decode an MSF catalog together with its CMAF init segments. @internal */
export function decode(payload: Uint8Array, name: Path.Valid): Catalog.Root {
	return toHang(Msf.decode(payload), name);
}

const MAX_U32 = 0xffff_ffff;

// The codecs that make a track with an unrecognized role text.
const TEXT_CODECS = ["vtt", "ttml", "utf8", "transcript", "cea608"];

// `packaging` declares how the bytes are framed, not an optional capability, so every value maps to
// its own container and an unrecognized one to none. Reading LOC's property block as legacy's VarInt
// prefix is exactly what a permissive fallback caused.
function toContainer(track: Msf.Track): Catalog.Container | undefined {
	switch (track.packaging) {
		case "cmaf":
			// Unusable without its init segment, so a missing one is a publisher bug to surface.
			if (track.initData === undefined) throw new Error(`MSF cmaf track ${track.name} missing initData`);
			return { kind: "cmaf", init: track.initData };
		case "loc":
		case "legacy":
		case "raw":
		case "cts":
			return { kind: track.packaging };
		default:
			return undefined;
	}
}

// The init segment under CMAF, else the codec config itself.
function decodeInit(track: Msf.Track): Uint8Array | undefined {
	if (track.initData === undefined) return undefined;
	try {
		return base64ToBytes(track.initData);
	} catch (cause) {
		throw new Error(`MSF track ${track.name} has malformed initData`, { cause });
	}
}

// An unknown codec is kept for the player to skip, but a known one's string must parse.
function toCodec(
	track: Msf.Track,
	schema: typeof Catalog.VideoConfigSchema.shape.codec | typeof Catalog.AudioConfigSchema.shape.codec,
): string {
	if (track.codec === undefined) throw new Error(`MSF ${track.role} track ${track.name} missing codec`);
	if (!schema.safeParse(track.codec).success)
		throw new Error(`MSF ${track.role} track ${track.name} has malformed codec ${track.codec}`);
	return track.codec;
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

// A dimension, rate, or channel count hang reads as a whole number of at least one, in 32 bits.
function positive(field: string, value: number): ReturnType<typeof u53> {
	if (!(value > 0 && value <= MAX_U32)) throw new Error(`MSF ${field} must be positive and 32-bit: ${value}`);
	return u53(value);
}

// The decoder config of a CMAF video track's init segment, as moq-mux reads it: from the first sample
// entry of the declared codec, whatever track holds it. VP8 has none.
function cmafDescription(track: Msf.Track, codec: string, init: Uint8Array): string | undefined {
	const type = codec === "vp8" ? "vp08" : /^(avc1|avc3|hvc1|hev1|av01|vp09)\./.exec(codec)?.[1];
	const entry = Cmaf.decodeSampleEntries(init).find((entry) => entry.type === type);
	if (!entry) throw new Error(`MSF video track ${track.name} has no ${codec} in its init segment`);
	return entry.config && type !== "vp08" ? Catalog.Hex.fromBytes(entry.config) : undefined;
}

function toVideoConfig(track: Msf.Track): Catalog.VideoConfig | undefined {
	const container = toContainer(track);
	if (!container) return undefined;
	const codec = toCodec(track, Catalog.VideoConfigSchema.shape.codec);
	const init = decodeInit(track);
	let description: string | undefined;
	if (init)
		description = container.kind === "cmaf" ? cmafDescription(track, codec, init) : Catalog.Hex.fromBytes(init);
	return {
		codec,
		container,
		description,
		codedWidth: track.width !== undefined ? positive("width", track.width) : undefined,
		codedHeight: track.height !== undefined ? positive("height", track.height) : undefined,
		framerate: track.framerate !== undefined ? frameRate(track.framerate) : undefined,
		bitrate: track.bitrate !== undefined ? u53(track.bitrate) : undefined,
		jitter: track.jitter !== undefined ? jitterMillis(track.jitter) : undefined,
		delay: track.delay !== undefined ? delayMillis(track.delay) : undefined,
	};
}

type AudioParams = { sampleRate: number; numberOfChannels: number };

const OPUS_HEAD = new TextEncoder().encode("OpusHead");

// The output channels of an RFC 7845 OpusHead, held to the rules of moq-mux's `opus::Config`.
// Undefined for a malformed one, trailing bytes included.
function opusHeadChannels(head: Uint8Array): number | undefined {
	if (head.length < 19 || !OPUS_HEAD.every((byte, i) => head[i] === byte)) return undefined;
	// The upper four bits are the major version.
	if (head[8] > 15) return undefined;
	const channels = head[9];
	const family = head[18];
	if (family === 0) return head.length === 19 && (channels === 1 || channels === 2) ? channels : undefined;

	// Family 3 has a demixing matrix where the others have a mapping table.
	if (family === 3 || channels === 0 || head.length !== 21 + channels) return undefined;
	if (family === 1 && channels > 8) return undefined;
	// Ambisonics of first order and up.
	if (family === 2 && (channels < 4 || !Number.isInteger(Math.sqrt(channels)))) return undefined;
	const streams = head[19];
	const coupled = head[20];
	const decoded = streams + coupled;
	if (streams === 0 || coupled > streams || decoded > 255) return undefined;
	// 255 is silence.
	return head.subarray(21).every((index) => index === 255 || index < decoded) ? channels : undefined;
}

const FLAC_MARKER = new TextEncoder().encode("fLaC");

// What a FLAC header's STREAMINFO (RFC 9639 §8.2) decodes to, or undefined for a malformed one.
function flacParams(header: Uint8Array): AudioParams | undefined {
	// The marker, a metadata block header, and the 34-byte STREAMINFO. Later blocks are left unread.
	if (header.length < 42 || !FLAC_MARKER.every((byte, i) => header[i] === byte)) return undefined;
	if ((header[4] & 0x7f) !== 0) return undefined;
	return {
		sampleRate: (header[18] << 12) | (header[19] << 4) | (header[20] >> 4),
		numberOfChannels: ((header[20] >> 1) & 0x7) + 1,
	};
}

// What the codec config in `init` decodes to, as moq-mux derives it. Undefined for another codec or a
// config that doesn't parse.
function codecParams(codec: string, init: Uint8Array): AudioParams | undefined {
	if (codec.startsWith("mp4a.40.")) return Catalog.Aac.parseConfig(init);
	if (codec === "flac") return flacParams(init);
	if (codec !== "opus") return undefined;
	const numberOfChannels = opusHeadChannels(init);
	// Opus decodes at 48 kHz, whatever rate the OpusHead says the source had.
	return numberOfChannels ? { sampleRate: Catalog.Opus.DEFAULT_SAMPLE_RATE, numberOfChannels } : undefined;
}

// What the first AAC or Opus sample entry of an init segment decodes to, as moq-mux derives it.
function cmafParams(init: Uint8Array): AudioParams | undefined {
	const entry = Cmaf.decodeSampleEntries(init).find(({ type }) => type === "mp4a" || type === "Opus");
	if (!entry?.config) return undefined;
	if (entry.type === "mp4a") return Catalog.Aac.parseConfig(entry.config);
	return { sampleRate: Catalog.Opus.DEFAULT_SAMPLE_RATE, numberOfChannels: Catalog.Opus.channelCount(entry.config) };
}

function toAudioConfig(track: Msf.Track): Catalog.AudioConfig | undefined {
	const container = toContainer(track);
	if (!container) return undefined;
	const codec = toCodec(track, Catalog.AudioConfigSchema.shape.codec);
	const init = decodeInit(track);

	// Only a 32-bit decimal count (with an optional `+`, as Rust's u32 parse takes) is a channel
	// count; anything else is read from the codec config.
	let sampleRate = track.samplerate;
	let numberOfChannels = /^\+?\d+$/.test(track.channelConfig ?? "") ? Number(track.channelConfig) : undefined;
	if (numberOfChannels !== undefined && numberOfChannels > MAX_U32) numberOfChannels = undefined;
	// MSF leaves both optional, so read what's missing from the codec config. A guess would play at the
	// wrong speed: raw, cts, and legacy time each packet from the rate.
	if (sampleRate === undefined || numberOfChannels === undefined) {
		const derived = init && (container.kind === "cmaf" ? cmafParams(init) : codecParams(codec, init));
		if (!derived)
			throw new Error(
				`MSF audio track ${track.name} has no samplerate and channelConfig, nor initData giving them`,
			);
		sampleRate ??= derived.sampleRate;
		numberOfChannels ??= derived.numberOfChannels;
	}
	return {
		codec,
		container,
		description: init && container.kind !== "cmaf" ? Catalog.Hex.fromBytes(init) : undefined,
		lang: track.lang,
		sampleRate: positive("samplerate", sampleRate),
		numberOfChannels: positive("channelConfig", numberOfChannels),
		bitrate: track.bitrate !== undefined ? u53(track.bitrate) : undefined,
		// MSF cannot advertise decoder warmup, so derive Opus's seek pre-roll.
		warmup: codec === "opus" ? u53(Catalog.Opus.WARMUP) : undefined,
		jitter: track.jitter !== undefined ? jitterMillis(track.jitter) : undefined,
		delay: track.delay !== undefined ? delayMillis(track.delay) : undefined,
	};
}

// Whether a role is text: a caption or subtitle, or one MSF doesn't define whose codec is.
function isText({ role, codec }: Msf.Track): boolean {
	if (role === "caption" || role === "subtitle") return true;
	if (role === undefined || role === "audiodescription" || role === "signlanguage") return false;
	return codec !== undefined && TEXT_CODECS.includes(codec);
}

function toTextConfig(track: Msf.Track): Catalog.TextConfig {
	// Packaging hang cannot carry, such as `eventtimeline`, stays listed as an unknown container that
	// a player skips. It may name its payload with `eventType` rather than a codec.
	const container = toContainer(track) ?? { kind: "unknown", raw: { kind: track.packaging } };
	const format = track.codec ?? (container.kind === "unknown" ? track.packaging : undefined);
	if (format === undefined) throw new Error(`MSF text track ${track.name} missing codec`);
	// Checked here since hang carries the init segment as is.
	if (container.kind === "cmaf") decodeInit(track);
	return {
		format,
		role: track.role ?? "subtitle",
		lang: track.lang,
		label: track.label,
		container,
		jitter: track.jitter !== undefined ? jitterMillis(track.jitter) : undefined,
		delay: track.delay !== undefined ? delayMillis(track.delay) : undefined,
	};
}

// The join interval the audio and video tracks' `maxGroupDuration`s promise: the longest, once there
// is one and every one is positive.
function joinInterval(groups: (number | undefined)[]): ReturnType<typeof u53> | undefined {
	let longest = 0;
	for (const group of groups) {
		if (!group) return undefined;
		longest = Math.max(longest, group);
	}
	return longest > 0 ? u53(Math.ceil(longest)) : undefined;
}

// A publisher may repeat the full catalog namespace when the subscriber sees only its tail.
// A shorter namespace can name a parent broadcast, so resolve it from the connection root.
function namesCatalog(namespace: Path.Valid, base: Path.Valid): boolean {
	if (namespace === base) return true;
	const target = Path.parts(namespace);
	const catalog = Path.parts(base);
	const offset = target.length - catalog.length;
	return catalog.length > 0 && offset >= 0 && catalog.every((part, i) => part === target[offset + i]);
}

/**
 * Convert an MSF catalog to a hang catalog, as the player reads it and as `moq-mux` does.
 *
 * A track's `role` picks its kind: `video` and `audio` are renditions, and `caption`, `subtitle`,
 * or any other role with a text codec (`vtt`, `ttml`, `utf8`, `transcript`, `cea608`) is text, except `audiodescription`
 * and `signlanguage`. Any other track is dropped, as is audio or video whose packaging hang has no
 * container for, such as a timeline. Text with such packaging is kept under an unknown container,
 * which a player skips. A later track with a repeated name removes the earlier one, whatever its
 * namespace or role, even when the later track is itself dropped.
 *
 * An audio track's missing `samplerate` or `channelConfig` is read from its `initData`, and a CMAF
 * video track's decoder config from its init segment. `sync.interval` is the longest
 * `maxGroupDuration` of the audio and video tracks, once every one declares a positive one.
 *
 * @param msf - The MSF catalog.
 * @param base - The catalog's own broadcast path; required when a track names a `namespace`,
 * so a track in another broadcast can be referenced relative to it.
 * @throws If any track is malformed, refusing the whole catalog: a `namespace` that cannot be
 * referenced from the catalog, a missing or malformed codec, `initData` that is not padded base64, a
 * CMAF track without `initData` or whose init segment lacks its codec, audio whose sample rate or
 * channel count is neither declared nor in its `initData`, a numeric field that is negative or
 * fractional where hang takes a whole number (jitter and delay round up first), a dimension, sample
 * rate, or channel count that is not positive, or a negative frame rate.
 */
export function toHang(msf: Msf.Catalog, base?: Path.Valid): Catalog.Root {
	// Track names are untrusted keys; a null prototype keeps `__proto__` an ordinary rendition.
	const videoRenditions: Record<string, Catalog.VideoConfig> = Object.create(null);
	const audioRenditions: Record<string, Catalog.AudioConfig> = Object.create(null);
	const textRenditions: Record<string, Catalog.TextConfig> = Object.create(null);
	// Each listed audio and video track's `maxGroupDuration`, for the join interval.
	const groups = new Map<string, number | undefined>();

	for (const track of msf.tracks) {
		// A multiplex carries the other tracks rather than being one.
		if (track.packaging === "mpeg2ts") continue;
		// The track name is the rendition ID, so a later track with the name replaces the earlier
		// one, whatever namespace or role either has.
		delete videoRenditions[track.name];
		delete audioRenditions[track.name];
		delete textRenditions[track.name];
		groups.delete(track.name);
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
			if (!config) continue;
			videoRenditions[track.name] = { ...config, broadcast };
			groups.set(track.name, track.maxGroupDuration);
		} else if (track.role === "audio") {
			const config = toAudioConfig(track);
			if (!config) continue;
			audioRenditions[track.name] = { ...config, broadcast };
			groups.set(track.name, track.maxGroupDuration);
		} else if (isText(track)) {
			textRenditions[track.name] = { ...toTextConfig(track), broadcast };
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

	const interval = joinInterval([...groups.values()]);
	if (interval !== undefined) root.sync = { interval };

	return Catalog.checkRenditions(root);
}
